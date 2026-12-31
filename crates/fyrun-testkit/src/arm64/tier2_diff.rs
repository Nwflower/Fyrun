//! Pure, zero-coupling 33-case bit-exact differential oracle over ARM64 virt Images.
pub use super::tier2_images::Tier2Workload;
use super::{
    VIRT_PL011_UART_BASE, VIRT_RAM_BASE, mmu_payloads::IMAGE_PA, tier2_images::Image,
    tier2_live::Capture,
};
use fyrun_arm64::{
    CpuState, ExitReason, HvcOutcome, Interpreter, Platform, RunOutcome, TranslationMode,
    default_macos_config,
};
use fyrun_jit::{CntvctFastPath, JitPlatform, JitStats, LeasedRam, Ram, Tier1JitEngine};
use fyrun_machine_arm64::{
    GicV3,
    platform::{
        pl011::{Pl011, UART_SPI_INTID},
        psci::Psci,
    },
};
use fyrun_memory::{AlignedBacking, GuestMemoryManager};
use fyrun_types::{
    AddressRangeKind, BusAccessResult, Gpa, GuestMemory, MemoryLayout, MemoryProt, MmioHandler,
    PauthPolicy, VmmError,
};
use std::sync::Arc;

const RAM: usize = 128 << 20;

struct Virt {
    mem: LeasedRam,
    uart: Arc<Pl011>,
    psci: Arc<Psci>,
}

impl Virt {
    fn new(bytes: &[u8]) -> Result<Self, VmmError> {
        let memory = Arc::new(GuestMemoryManager::empty(MemoryLayout {
            low_ram_limit: VIRT_RAM_BASE + RAM as u64,
            ..MemoryLayout::linux_default()
        })?);
        memory.map_region_slice(
            Gpa(VIRT_RAM_BASE),
            Arc::new(AlignedBacking::allocate(RAM)?),
            0,
            RAM as u64,
            AddressRangeKind::Ram,
            MemoryProt::RWX,
            false,
        )?;
        memory.write_gpa(Gpa(IMAGE_PA), bytes)?;
        Ok(Self {
            mem: LeasedRam::new(&memory, Gpa(VIRT_RAM_BASE), RAM)?,
            uart: Pl011::new(GicV3::new(1, memory)?, UART_SPI_INTID),
            psci: Psci::new(1)?,
        })
    }
}

impl Platform for Virt {
    fn cntvct_fast_path(&self) -> CntvctFastPath {
        CntvctFastPath::Retired
    }
    fn read(&mut self, addr: Gpa, data: &mut [u8]) -> Result<BusAccessResult, VmmError> {
        if addr.0 == VIRT_PL011_UART_BASE {
            return Ok(self.uart.mmio_read(0, data));
        }
        self.mem.read(addr, data)
    }
    fn write(&mut self, addr: Gpa, data: &[u8]) -> Result<BusAccessResult, VmmError> {
        if addr.0 == VIRT_PL011_UART_BASE {
            return Ok(self.uart.mmio_write(0, data));
        }
        self.mem.write(addr, data)
    }
    fn is_ram_pa(&self, addr: Gpa, len: usize) -> bool {
        self.mem.is_ram_pa(addr, len)
    }
    fn read_ram_scalar(&mut self, addr: Gpa, data: &mut [u8]) -> Result<bool, VmmError> {
        self.mem.read_ram_scalar(addr, data)
    }
    fn write_ram_scalar(&mut self, addr: Gpa, data: &[u8]) -> Result<bool, VmmError> {
        self.mem.write_ram_scalar(addr, data)
    }
    fn hvc(&mut self, vcpu: u16, imm: u16, x: &mut [u64; 31]) -> Result<HvcOutcome, VmmError> {
        if imm != 0 {
            return Err(VmmError::Device("unexpected HVC".into()));
        }
        self.psci.handle(vcpu, x)
    }
    fn is_smp(&self) -> bool {
        false
    }
}

impl JitPlatform for Virt {
    fn ram(&self) -> Option<Ram<'_>> {
        self.mem.ram()
    }
}

#[derive(Debug, PartialEq, Eq)]
pub(super) struct Snapshot {
    pub cpu: CpuState,
    pub retired: u64,
    pub uart: Vec<u8>,
}

pub(super) struct Execution {
    pub state: Snapshot,
    pub stats: JitStats,
}

impl Image {
    fn validate(&self, s: &Snapshot, out: RunOutcome) -> Result<(), VmmError> {
        use Tier2Workload::*;
        let x = s.cpu.x[8];
        let expected = match self.kind {
            ColdExit | MmuTlbWalk4K | MmuTlbWalk16K | XnuMixedTrace => self.marker.clone(),
            _ => format!("{}{x:016x}\n", self.marker),
        };
        let valid = match self.kind {
            BranchIndirect => x == self.insns / 4 * 3,
            MemStrided4K | MemStrided16K => x == self.insns / 1540 * 256,
            PauthStress => x == IMAGE_PA,
            NeonAdvSimd => {
                let lanes = [128, 255, 1, 127, 127, 128].map(|b| u128::from_le_bytes([b; 16]));
                s.cpu.v[2..8] == lanes
                    && s.cpu.fpsr == 1 << 27
                    && x == ((-128i64 as u64) ^ (1 << 27))
            }
            _ => true,
        };
        if out.reason != ExitReason::SystemOff
            || out.steps != out.retired
            || out.retired < self.insns
            || s.uart != expected.as_bytes()
            || !valid
        {
            return Err(VmmError::Device(format!(
                "{:?}/{:?} {out:?} pc={:#x} uart={:?} expected={expected:?} state={:?}",
                self.kind,
                self.policy,
                s.cpu.pc,
                String::from_utf8_lossy(&s.uart),
                s.cpu
            )));
        }
        Ok(())
    }

    fn run(&self, jit: bool) -> Result<Execution, VmmError> {
        let (exec, out) = run_bytes(&self.bytes, self.policy, self.insns + 10000, jit)?;
        self.validate(&exec.state, out)?;
        Ok(exec)
    }

    fn compare(&self, l: &Snapshot, r: &Snapshot) -> Result<(), VmmError> {
        if l != r {
            return Err(VmmError::Device(format!(
                "{:?}/{:?} differential {l:?} != {r:?}",
                self.kind, self.policy
            )));
        }
        Ok(())
    }
}

pub(super) fn run_bytes(
    bytes: &[u8],
    policy: PauthPolicy,
    budget: u64,
    jit: bool,
) -> Result<(Execution, RunOutcome), VmmError> {
    let mut cfg = default_macos_config();
    cfg.pauth_policy = policy;
    cfg.jit_code_cache_mib = 16;
    let init = CpuState {
        pc: IMAGE_PA,
        ..CpuState::default()
    };
    let platform = Virt::new(bytes)?;
    let uart = platform.uart.clone();

    let (cpu, out, stats) = if jit {
        let mut vm = Tier1JitEngine::new(cfg, platform, 0)?;
        vm.replace_state(init)?;
        let out = vm.run(budget)?;
        let stats = vm.stats();
        if stats.native_retired == 0
            || stats.compiled_blocks == 0
            || stats.native_retired + stats.slow_steps != out.retired
        {
            return Err(VmmError::Device(format!(
                "invalid JIT counters {stats:?}, {out:?}"
            )));
        }
        (vm.state().clone(), out, stats)
    } else {
        let mut vm = Interpreter::new(cfg, TranslationMode::SoftTlb, platform, 0)?;
        vm.replace_state(init)?;
        let out = vm.run(budget)?;
        (vm.state().clone(), out, JitStats::default())
    };
    let state = Snapshot {
        cpu,
        retired: out.retired,
        uart: uart.tx_bytes()?,
    };
    Ok((Execution { state, stats }, out))
}

/// Return the shared retirement count only after exact architectural and UART parity.
pub fn check_tier2_parity(
    kind: Tier2Workload,
    policy: PauthPolicy,
    iterations: u32,
) -> Result<u64, VmmError> {
    let image = kind.image(policy, iterations)?;
    let first = image.run(false)?;
    let second = image.run(true)?;
    image.compare(&first.state, &second.state)?;
    Ok(first.state.retired)
}

/// Verify all 33 `(Tier2Workload::ALL x [FullQarma5, ImpdefFast, NullCompat])` images
/// across Reims Interpreter, Reims JIT, and external QEMU TCG UART output.
pub fn check_tier2_qemu_parity(iterations: u32) -> Result<usize, VmmError> {
    if iterations == 0 {
        return Err(VmmError::InvalidConfig(
            "invalid Tier2 iteration count".into(),
        ));
    }
    let mut capture = Capture::new("tier2-diff")?;
    let mut cases = 0;
    for policy in [
        PauthPolicy::FullQarma5,
        PauthPolicy::ImpdefFast,
        PauthPolicy::NullCompat,
    ] {
        for kind in Tier2Workload::ALL {
            let image = kind.image(policy, iterations)?;
            let reference = image.run(false)?;
            let jit = image.run(true)?;
            image.compare(&reference.state, &jit.state)?;
            let tag = format!("{kind:?}-{policy:?}");
            capture.tcg_bytes(&image.bytes, image.policy, &tag, &reference.state.uart)?;
            println!(
                "{tag} retired={} uart_bytes={}",
                reference.state.retired,
                reference.state.uart.len()
            );
            cases += 1;
        }
    }
    #[cfg(windows)]
    capture.check_teardown()?;
    Ok(cases)
}
