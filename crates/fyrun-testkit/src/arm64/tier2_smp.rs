//! Real PSCI startup, private exclusive slots and a shared LDADD ticket dispenser.
use super::payloads::A64Asm;
use fyrun_arm64::{CpuState, ExitReason};
use fyrun_machine_arm64::{
    Arm64Machine, Arm64MachineConfig, Arm64SmpRunner, SmpEngineKind,
    platform::{
        RAM_BASE,
        psci::{PSCI_AFFINITY_INFO, PSCI_CPU_OFF, PSCI_CPU_ON_64},
    },
};
use fyrun_types::{Gpa, GuestMemory, PauthPolicy, VmmError};
use serde::{Deserialize, Serialize};

const COUNTER: u64 = RAM_BASE + 0x1_0000;
const SUM: u64 = COUNTER + 64;
const HVC: u32 = 0xd400_0002;

#[derive(Clone, Copy, PartialEq, Eq, Debug, Serialize, Deserialize)]
pub enum SmpWorkload {
    LseAtomicsSmp,
    IndependentCompute,
}

fn entry(id: u16) -> u64 {
    RAM_BASE + (1 + u64::from(id)) * 0x1000
}
fn private(id: u16) -> u64 {
    COUNTER + 0x1000 * (u64::from(id) + 1)
}

fn program(kind: SmpWorkload, id: u16, cores: u16, n: u32) -> Vec<u8> {
    let mut a = A64Asm::new();
    if id == 0 {
        for target in 1..cores {
            a.load_u64(0, PSCI_CPU_ON_64);
            a.load_u64(1, target.into());
            a.load_u64(2, entry(target));
            a.load_u64(3, target.into());
            a.emit(HVC);
            a.subs_imm_x(31, 0, 0);
            a.b_cond(0, 5);
            a.emit_psci_system_off(); // no UART on startup failure
        }
    }
    a.load_u64(4, COUNTER);
    a.movz_x(5, 1, 0);
    a.load_u64(10, private(id));
    a.load_u64(12, private(id) + 64);
    a.load_u64(14, SUM);
    a.load_u64(15, n.into());
    let start = a.pc();
    match kind {
        SmpWorkload::LseAtomicsSmp => {
            a.emit(0xf825_0086); // ldadd x5,x6,[x4]
            a.add_x(16, 16, 6); // per-worker sum of tickets
            a.emit(0xc8a7_7d45); // cas x7,x5,[x10] (0 -> 1)
            a.emit(0xf83f_8148); // swp xzr,x8,[x10] (1 -> 0)
            a.add_x(17, 17, 8);
            a.emit(0xc85f_7d89); // ldxr x9,[x12]
            a.add_imm_x(9, 9, 1);
            a.emit(0xc80b_7d89); // stxr w11,x9,[x12]
        }
        SmpWorkload::IndependentCompute => {
            a.add_x(9, 9, 15);
            a.add_imm_x(17, 17, 1);
        }
    }
    a.subs_imm_x(15, 15, 1);
    a.b_cond(1, start as i32 - a.pc() as i32);
    if kind == SmpWorkload::LseAtomicsSmp {
        a.emit(0xf830_01df); // ldadd x16,xzr,[x14] publishes partial sum
        a.movz_x(6, 0, 0);
        a.movz_x(16, 0, 0);
    }
    if id != 0 {
        a.load_u64(0, PSCI_CPU_OFF);
        a.emit(HVC);
    } else {
        for target in 1..cores {
            a.load_u64(1, target.into());
            a.movz_x(2, 0, 0);
            let wait = a.pc();
            a.add_imm_x(18, 18, 1);
            a.load_u64(0, PSCI_AFFINITY_INFO);
            a.emit(HVC);
            a.subs_imm_x(31, 0, 1); // OFF
            a.b_cond(1, wait as i32 - a.pc() as i32);
        }
        a.load_u64(13, COUNTER + 128);
        a.str_x(18, 13);
        a.movz_x(18, 0, 0);
        a.emit_uart_init();
        a.emit_uart_str("DONE\n");
        a.emit_psci_system_off();
    }
    a.into_linux_image()[64..].to_vec()
}

#[derive(Debug, PartialEq, Eq)]
pub(super) struct SmpState {
    cpus: Vec<(CpuState, u64)>,
    uart: Vec<u8>,
    tickets: u64,
    sum: u64,
}

fn execute(
    kind: SmpWorkload,
    policy: PauthPolicy,
    cores: u16,
    n: u32,
    engine: SmpEngineKind,
) -> Result<SmpState, VmmError> {
    if !matches!(cores, 1 | 2 | 4)
        || !(1..=100_000_000).contains(&n)
        || !matches!(
            policy,
            PauthPolicy::FullQarma5 | PauthPolicy::ImpdefFast | PauthPolicy::NullCompat
        )
    {
        return Err(VmmError::InvalidConfig(
            "invalid E004 SMP configuration".into(),
        ));
    }
    let mut cfg = Arm64MachineConfig::new(RAM_BASE, 4 << 20).with_vcpus(cores);
    cfg.exec_config.pauth_policy = policy;
    cfg.exec_config.jit_code_cache_mib = 16;
    cfg.entry_pc = entry(0);
    let m = Arm64Machine::new(cfg)?;
    for id in 0..cores {
        m.memory()
            .write_gpa(Gpa(entry(id)), &program(kind, id, cores, n))?;
    }
    let n = u64::from(n);
    let runner = Arm64SmpRunner::new(&m, engine);
    let out = runner.run(m.initial_cpu_state(), n * 64 + 2_000_000)?;
    let read = |addr| -> Result<u64, VmmError> {
        let mut b = [0; 8];
        m.memory().read_gpa(Gpa(addr), &mut b)?;
        Ok(u64::from_le_bytes(b))
    };
    let mut state = SmpState {
        cpus: Vec::new(),
        uart: m.uart().tx_bytes()?,
        tickets: read(COUNTER)?,
        sum: read(SUM)?,
    };
    let atomic = kind == SmpWorkload::LseAtomicsSmp;
    let jobs = if atomic { n * u64::from(cores) } else { 0 };
    if out.vcpus.len() != usize::from(cores)
        || state.uart != b"DONE\n"
        || state.tickets != jobs
        || state.sum != jobs * jobs.saturating_sub(1) / 2
    {
        return Err(VmmError::Device(format!(
            "{kind:?}/{cores} incomplete SMP run {state:?} exits={out:?}"
        )));
    }
    for (idx, v) in out.vcpus.into_iter().enumerate() {
        let id = v.vcpu;
        let x = &v.state.x;
        let completed = if atomic {
            x[7] == 0
                && x[8] == 1
                && x[9] == n
                && x[11] == 0
                && read(private(id))? == 0
                && read(private(id) + 64)? == n
        } else {
            x[9] == n * (n + 1) / 2
        };
        if idx != usize::from(id)
            || !v.started
            || !completed
            || x[15] != 0
            || x[17] != n
            || (id == 0 && v.reason != ExitReason::SystemOff)
            || (id != 0
                && (m.psci().is_online(id)?
                    || !matches!(v.reason, ExitReason::CpuOff | ExitReason::SystemOff)))
        {
            return Err(VmmError::Device(format!("invalid {kind:?} worker {v:?}")));
        }
        // Only BSP affinity polls vary with scheduling. Each poll retires six instructions.
        let polls = if id == 0 { read(COUNTER + 128)? } else { 0 };
        let work = polls
            .checked_mul(6)
            .and_then(|p| v.retired.checked_sub(p))
            .filter(|r| *r >= n * 4)
            .ok_or_else(|| VmmError::Device("invalid SMP retirement accounting".into()))?;
        state.cpus.push((v.state, work));
    }
    Ok(state)
}

pub fn check_smp_parity(
    kind: SmpWorkload,
    policy: PauthPolicy,
    cores: u16,
    n: u32,
) -> Result<(), VmmError> {
    let reference = execute(kind, policy, cores, n, SmpEngineKind::Interpreter)?;
    let jit = execute(kind, policy, cores, n, SmpEngineKind::Jit)?;
    if reference != jit {
        return Err(VmmError::Device(format!(
            "SMP mismatch {reference:?} != {jit:?}"
        )));
    }
    Ok(())
}
