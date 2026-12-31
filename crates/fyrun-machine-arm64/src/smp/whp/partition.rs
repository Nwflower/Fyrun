//! One persistent WHP partition per run. The only user mappings are the
//! generated code, scalar context, and one disposable NX data alias.
#![allow(unsafe_code)]
use super::watch::Watch;
use crate::CpuState;
use fyrun_hypervisor::{HypervisorFactory, HypervisorVm, VcpuHandle};
use fyrun_hypervisor_whp::WhpFactory;
use fyrun_jit::hardware::RuntimeBlock;
use fyrun_memory::{GuestMemoryManager, RegionLease};
use fyrun_types::{
    ExitCompletion, Gpa, GuestArch, HostMapping, HostRegionKind, IoDirection, MemoryLayout,
    MemoryProt, VcpuExitHandler, VcpuExitReason, VcpuRunControl, VmConfig, VmmError, X86CoreRegs,
    X86SegmentReg, X86SpecialRegs, X86TableReg,
};
use std::sync::Arc;

pub(super) const CONTEXT: u32 = 0xc000;
pub(super) const APERTURE: u32 = 0x200000;
const USER: usize = 0xf000;
const PRIVATE: usize = 0x10000;
const RECORD: usize = 0xa000;
const MONITOR: usize = 0xe000;
const SHADOW: usize = 0x6000;

// This is guest code in an immutable COFF data section. OUT advances RIP
// once. The next host dispatch therefore starts at the jump back to entry.
// RSP0 is reset by every privilege transition. A #PF preserves all user GPRs.
core::arch::global_asm!(r#"
.section .rdata$fyrun_arm64_whp,"dr"
.globl fyrun_arm64_whp_monitor
fyrun_arm64_whp_monitor:
.Lwhp_enter:
    mov rsp, 0xc000
    mov qword ptr [{shadow}], 0
    invlpg [{window}]
    push 0x1b
    push 0xd000
    push 2
    push 0x23
    push {user}
    iretq
.org fyrun_arm64_whp_monitor + 0x80
    cmp word ptr [rsp+16], 0x23
    jne .Lwhp_fail
    push rax
    mov rax, cr2
    cmp rax, [{record}]
    jne .Lwhp_fail
    mov rax, [rsp+16]
    cmp rax, [{record}+16]
    jne .Lwhp_fail
    mov rax, [rsp+8]
    cmp rax, [{record}+24]
    jne .Lwhp_fail
    cmp qword ptr [{record}+32], 0
    jne .Lwhp_fail
    mov rax, [{record}+8]
    test rax, rax
    jz .Lwhp_fail
    mov [{shadow}], rax
    invlpg [{window}]
    inc qword ptr [{record}+32]
    pop rax
    add rsp, 8
    iretq
.Lwhp_fail:
    out 0xef, al
    ud2
.org fyrun_arm64_whp_monitor + 0x180
    mov al, 0x5a
    out 0xe9, al
    jmp .Lwhp_enter
.org fyrun_arm64_whp_monitor + 0x200
.text
"#,shadow=const SHADOW,window=const APERTURE,user=const USER,record=const RECORD);

unsafe extern "C" {
    static fyrun_arm64_whp_monitor: [u8; 512];
}

struct Completion;
impl VcpuExitHandler for Completion {
    fn on_exit(&self, _: u32, reason: VcpuExitReason) -> Result<ExitCompletion, VmmError> {
        if let VcpuExitReason::IoPort(io) = reason
            && io.direction == IoDirection::Write
            && io.size == 1
            && io.port == 0xe9
            && io.data == 0x5a
        {
            return Ok(ExitCompletion::Control(VcpuRunControl::Stop));
        }
        Err(VmmError::Device(format!(
            "ARM64 WHP unexpected exit {reason:?}"
        )))
    }
}

// Field order matters. Join the watchdog, drop the vCPU, then destroy
// the partition (which unmaps its regions) before releasing either pin.
pub(super) struct Partition {
    watch: Watch,
    cpu: VcpuHandle,
    _vm: Arc<dyn HypervisorVm>,
    scratch: RegionLease,
    guest: RegionLease,
}

impl Partition {
    pub fn new(guest: RegionLease) -> Result<Self, VmmError> {
        if guest.gpa().0 < PRIVATE as u64 || !guest.prot().read || !guest.prot().write {
            return Err(VmmError::InvalidConfig(
                "WHP requires disjoint readable/writable RAM".into(),
            ));
        }
        let memory = GuestMemoryManager::new_ram(MemoryLayout::linux_default(), PRIVATE as u64)?;
        let scratch = memory.acquire_lease(Gpa(0), PRIVATE)?;
        install(&scratch)?;
        let vm = WhpFactory.create_vm(VmConfig {
            arch: GuestArch::X86_64,
            vcpu_count: 1,
            enable_x2apic: false,
            intercept_msr_gp: false,
            cpuid_policy: Vec::new(),
        })?;
        for (region, prot) in [(&scratch, MemoryProt::RWX), (&guest, MemoryProt::RW)] {
            let map = HostMapping {
                host_ptr: region.host_va(),
                byte_len: region.len() as u64,
                backing: HostRegionKind::Anonymous,
                backing_offset: 0,
                prot,
                track_dirty: false,
            };
            // SAFETY: both mappings are held by leases until after partition
            // destruction, including all fallible steps before construction.
            unsafe { vm.map_region(region.gpa(), map) }?;
        }
        let mut cpu = vm.create_vcpu(0)?;
        let regs = long_mode(cpu.vcpu.get_x86_sregs()?);
        cpu.vcpu.set_x86_sregs(&regs)?;
        cpu.vcpu.set_x86_regs(&X86CoreRegs {
            rip: MONITOR as u64,
            rsp: 0xc000,
            rflags: 2,
            ..Default::default()
        })?;
        let watch = Watch::new(cpu.canceller.clone())?;
        Ok(Self {
            watch,
            cpu,
            _vm: vm,
            scratch,
            guest,
        })
    }

    pub fn execute(
        &mut self,
        block: &RuntimeBlock,
        pa: Option<u64>,
        cpu: &mut CpuState,
    ) -> Result<(), VmmError> {
        if block.code.len() > 4096 || block.access.is_some() != pa.is_some() {
            return Err(VmmError::InvalidConfig(
                "WHP block/translation mismatch".into(),
            ));
        }
        let mut record = [0u8; 40];
        if let (Some(access), Some(addr)) = (&block.access, pa) {
            if addr & 4095 != access.va & 4095
                || addr & 7 != 0
                || addr.wrapping_sub(self.guest.gpa().0) >= self.guest.len() as u64
            {
                return Err(VmmError::InvalidConfig("WHP invalid data mapping".into()));
            }
            let write = u64::from(access.site.write) << 1;
            let fields = [
                APERTURE as u64 + (addr & 4095),
                (addr & !4095) | (1 << 63) | 5 | write,
                (USER + access.site.offset) as u64,
                4 | write,
            ];
            for (dest, word) in record.as_chunks_mut::<8>().0.iter_mut().zip(fields) {
                dest.copy_from_slice(&word.to_le_bytes());
            }
        }
        self.scratch.write(RECORD, &record)?;
        self.scratch.write(USER, &block.code)?;
        let mut context = [0u8; 512];
        super::encode(cpu, &mut context);
        self.scratch.write(CONTEXT as usize, &context)?;
        self.watch.enter();
        let result = self.cpu.vcpu.run(&Completion);
        self.watch.leave();
        if result? != VcpuRunControl::Stop {
            return Err(VmmError::Device("WHP incomplete dispatch".into()));
        }
        let mut count = [0; 8];
        self.scratch.read(RECORD + 32, &mut count)?;
        if u64::from_le_bytes(count) != u64::from(pa.is_some()) {
            return Err(VmmError::Device(
                "WHP missing or repeated shadow refill".into(),
            ));
        }
        self.scratch.read(CONTEXT as usize, &mut context)?;
        super::decode_context(cpu, &context);
        Ok(())
    }
}

fn install(ram: &RegionLease) -> Result<(), VmmError> {
    let put = |addr, value: u64| ram.write(addr, &value.to_le_bytes());
    put(0x1000, 0x2007)?;
    put(0x2000, 0x4007)?;
    put(0x4000, 0x5007)?;
    put(0x4008, SHADOW as u64 | 7)?;
    for addr in (4096..PRIVATE).step_by(4096) {
        let nx = 1u64 << 63;
        let flags = match addr {
            MONITOR => 1,
            USER => 5,
            0xc000 => nx | 7,
            _ => nx | 3,
        };
        put(0x5000 + addr / 512, addr as u64 | flags)?;
    }
    put(0x7008, 0x00af_9b00_0000_ffff)?;
    put(0x7010, 0x00cf_9300_0000_ffff)?;
    put(0x7018, 0x00cf_f300_0000_ffff)?;
    put(0x7020, 0x00af_fb00_0000_ffff)?;
    put(0x7028, 0x0000_8b00_9000_0067)?;
    put(0x9004, 0xc000)?;
    ram.write(0x9066, &104u16.to_le_bytes())?;
    put(0x8000 + 14 * 16, 0x8e00_0008_0000 | (MONITOR + 0x80) as u64)?;
    put(0x8800, 0xee00_0008_0000 | (MONITOR + 0x180) as u64)?;
    // SAFETY: global_asm emits exactly 512 immutable bytes at this symbol.
    ram.write(MONITOR, unsafe { &fyrun_arm64_whp_monitor })
}
fn long_mode(base: X86SpecialRegs) -> X86SpecialRegs {
    let segment = |selector, attributes, base, limit| X86SegmentReg {
        base,
        limit,
        selector,
        attributes,
    };
    let table = |base, limit| X86TableReg { base, limit };
    let data = segment(0x10, 0xc093, 0, u32::MAX);
    X86SpecialRegs {
        cs: segment(8, 0xa09b, 0, u32::MAX),
        ss: data,
        ds: data,
        es: data,
        fs: data,
        gs: data,
        tr: segment(0x28, 0x8b, 0x9000, 103),
        gdtr: table(0x7000, 0x37),
        idtr: table(0x8000, 0xfff),
        cr0: 0x8005_0033,
        cr3: 0x1000,
        cr4: 0x620,
        efer: 0xd00,
        ..base
    }
}
