//! Identical cold machines must emit identical whole-state streams, even after rollback.
use super::{Result, ensure};
use fyrun_arm64::{Interpreter, StepOutcome, TranslationMode};
use fyrun_devices::pc::VirtualClock;
use fyrun_hypervisor::MockHypervisorVm;
use fyrun_machine_arm64::{
    Arm64Machine, Arm64MachineConfig,
    platform::{Arm64MachineBackends, RAM_BASE, machine::Arm64VcpuPlatform},
};
use fyrun_machine_x86::{Boot, Machine, PlatformOptions, Topology, X86GuestProfile};
use fyrun_types::{
    Gpa, GuestMemory, IoDirection, MmioAccess, VcpuExitReason as Exit, VcpuRunControl,
};
use serde::Serialize;
use std::{io::Cursor, sync::Arc};

const RAM: u64 = 256 << 10;
const MARK: [u8; 8] = *b"phase7vm";
struct FixedClock;
impl VirtualClock for FixedClock {
    fn now_ns(&self) -> u64 {
        0
    }
}

pub(super) fn q35() -> Result<Machine> {
    // An ECAM vendor read has an observable writeback and RIP advance on the mock.
    let read = Exit::Mmio(MmioAccess {
        gpa: Gpa(0xe000_0000),
        size: 4,
        direction: IoDirection::Read,
        data: 0,
        instruction_len: 3,
    });
    let hv = MockHypervisorVm::with_scripted_exits(vec![read, Exit::Halt, read, Exit::Halt]);
    let mut machine = Machine::with_platform(
        Topology::new(X86GuestProfile::LinuxGpu.blueprint(1)?, 1 << 20, None)?,
        Arc::new(hv),
        Boot::Manual,
        PlatformOptions {
            clock: Arc::new(FixedClock),
            ..Default::default()
        },
    )?;
    machine.set_rtc_epoch(0)?;
    Ok(machine)
}

pub(super) fn run_q35(machine: &mut Machine, rip: u64) -> Result<()> {
    machine.resume()?;
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while !machine.is_stopped() {
        ensure(std::time::Instant::now() < deadline, "Q35 vCPU timeout")?;
        std::thread::yield_now();
    }
    ensure(
        machine.join()? == VcpuRunControl::Stop,
        "unexpected Q35 exit",
    )?;
    let regs = machine.with_cpu(0, |c| c.get_x86_regs())?;
    ensure(
        regs.rip == rip && regs.rax == 0x29c0_8086,
        "Q35 host bridge read did not retire",
    )
}

pub(super) fn vmapple(backends: Arm64MachineBackends) -> Result<Arm64Machine> {
    let disk = || fyrun_storage::MemoryImageBackend::new(vec![0u8; 65536]);
    let mut config = Arm64MachineConfig::new(RAM_BASE, RAM);
    config.fdt_pa = RAM_BASE + 0x10000;
    Ok(Arm64Machine::new_with_backends(
        config,
        Arm64MachineBackends {
            nvme_disk: Some(Arc::new(disk()?)),
            virtio_blk_disk: Some(Arc::new(disk()?)),
            virtio_gpu_display: Some(fyrun_devices::virtio::GpuDisplayConfig {
                width: 64,
                height: 64,
                scanouts: 1,
            }),
            ..backends
        },
    )?)
}

pub(super) fn interpreter(m: &Arm64Machine) -> Result<Interpreter<Arm64VcpuPlatform>> {
    let mut cpu = Interpreter::new(
        m.config().exec_config,
        TranslationMode::Uncached,
        m.vcpu_platform(0)?,
        0,
    )?;
    cpu.replace_state(m.initial_cpu_state())?;
    Ok(cpu)
}

fn x86_cycle() -> Result<Vec<u8>> {
    let mut m = q35()?;
    run_q35(&mut m, 3)?;
    let regs = m.with_cpu(0, |c| c.get_x86_regs())?;
    let addr = Gpa(0x8000);
    m.memory().write_gpa(addr, &MARK)?;
    let mut saved = Cursor::new(Vec::new());
    m.save(&mut saved)?;
    let mut other = regs;
    other.rax = !regs.rax;
    m.with_cpu(0, |c| c.set_x86_regs(&other))?;
    m.memory().write_gpa(addr, &[0; 8])?;
    let mut ram = MARK;
    m.memory().read_gpa(addr, &mut ram)?;
    ensure(
        ram == [0; 8] && m.with_cpu(0, |c| c.get_x86_regs())? == other,
        "Q35 mutation failed",
    )?;
    saved.set_position(0);
    m.restore(&mut saved)?;
    m.memory().read_gpa(addr, &mut ram)?;
    ensure(
        ram == MARK && m.with_cpu(0, |c| c.get_x86_regs())? == regs,
        "Q35 restore drift",
    )?;
    let mut second = Cursor::new(Vec::new());
    m.save(&mut second)?;
    parity("Q35 restore", saved.get_ref(), second.get_ref())?;
    run_q35(&mut m, 6)?;
    m.close()?;
    Ok(saved.into_inner())
}

fn arm_cycle(full: Option<&std::path::Path>) -> Result<Vec<u8>> {
    use fyrun_machine_arm64::platform::snapshot::{load_snapshot, save_snapshot};

    let m = vmapple(Default::default())?;
    let mut cpu = interpreter(&m)?;
    let pc = cpu.state().pc;
    // ADD X2, X2, #1 before suspend and again after resume.
    m.memory()
        .write_gpa(Gpa(pc), &0x91000442u32.to_le_bytes().repeat(2))?;
    ensure(
        cpu.step()? == StepOutcome::Retired && cpu.state().x[2] == 1,
        "ARM64 ADD failed",
    )?;
    let regs = cpu.state().clone();
    let addr = Gpa(RAM_BASE + 0x8000);
    m.memory().write_gpa(addr, &MARK)?;
    let save = |state: &fyrun_arm64::CpuState| -> Result<Vec<u8>> {
        if let Some(path) = full {
            save_snapshot(&m, std::slice::from_ref(state), path)?;
            Ok(std::fs::read(path)?)
        } else {
            super::arm_state::save(&m, state)
        }
    };
    let saved = save(cpu.state())?;
    let mut other = regs.clone();
    other.x[2] = 99;
    cpu.replace_state(other)?;
    m.memory().write_gpa(addr, &[0; 8])?;
    let mut ram = MARK;
    m.memory().read_gpa(addr, &mut ram)?;
    ensure(
        ram == [0; 8] && cpu.state().x[2] == 99,
        "ARM64 mutation failed",
    )?;
    let restored = if let Some(path) = full {
        let mut cpus = load_snapshot(&m, path, &[(RAM_BASE, RAM as usize)])?;
        std::fs::remove_file(path)?;
        cpus.pop().ok_or("missing vCPU")?
    } else {
        super::arm_state::restore(&m, &saved)?
    };
    cpu.replace_state(restored)?;
    m.memory().read_gpa(addr, &mut ram)?;
    ensure(ram == MARK && *cpu.state() == regs, "ARM64 restore drift")?;
    parity("ARM64 restore", &saved, &save(cpu.state())?)?;
    if let Some(path) = full {
        std::fs::remove_file(path)?;
    }
    ensure(
        cpu.step()? == StepOutcome::Retired && cpu.state().x[2] == 2,
        "ARM64 resume failed",
    )?;
    m.reset()?;
    Ok(saved)
}

fn parity(label: &str, a: &[u8], b: &[u8]) -> Result<()> {
    if a != b {
        let offset = a.iter().zip(b).take_while(|(x, y)| x == y).count();
        return Err(format!(
            "{label}: VMState drift at {offset} ({} vs {} bytes)",
            a.len(),
            b.len()
        )
        .into());
    }
    Ok(())
}

#[derive(Default, Serialize)]
pub(super) struct Lifecycle {
    full_arm64_cycles: usize,
    full_arm64_bytes: usize,
    x86_cycles: usize,
    arm64_cycles: usize,
    x86_state_bytes: usize,
    arm64_state_bytes: usize,
}

pub(super) fn run(dir: &std::path::Path) -> Result<Lifecycle> {
    let mut report = Lifecycle::default();
    let path = dir.join("arm.snap");
    let full = arm_cycle(Some(&path))?;
    report.full_arm64_cycles += 1;
    report.full_arm64_bytes = full.len();
    let all_devices = std::env::var_os("REIMS_SOAK_FULL_ARM64").is_some_and(|s| s == "1");
    let mut first: Option<(Vec<u8>, Vec<u8>)> = None;
    for _ in 0..super::CYCLES {
        let x86 = x86_cycle()?;
        report.x86_cycles += 1;
        let arm = arm_cycle(None)?;
        if all_devices && report.arm64_cycles > 0 {
            parity("vmapple full cold start", &full, &arm_cycle(Some(&path))?)?;
            report.full_arm64_cycles += 1;
        }
        report.arm64_cycles += 1;
        if let Some((ref x, ref a)) = first {
            parity("Q35 cold start", x, &x86)?;
            parity("ARM64 cold start", a, &arm)?;
        } else {
            report.x86_state_bytes = x86.len();
            report.arm64_state_bytes = arm.len();
            first = Some((x86, arm));
        }
    }
    Ok(report)
}
