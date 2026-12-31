#![cfg(all(target_arch = "x86_64", any(windows, target_os = "linux")))]
//! Deterministic regressions for JIT invalidation and concurrent guest memory updates.

use crate::common::*;
use crate::common::{Bus, LeaseBus};
use fyrun_arm64::atomic::ExclusiveMonitor;
use fyrun_arm64::*;
use fyrun_jit::*;
use fyrun_machine_arm64::platform::machine::Arm64VcpuPlatform;
use fyrun_types::{BusAccessResult, Gpa, GuestMemory, VmmError};
use std::sync::{
    Arc,
    atomic::{AtomicBool, AtomicU64, Ordering},
};

const ADD1: u32 = 0x9100_0400;
const ADD7: u32 = 0x9100_1c00;
const ADD9: u32 = 0x9100_2400;
const ADD10: u32 = 0x9100_2800;
const IC_X1: u32 = 0xd50b_7521;
const DSB: u32 = 0xd503_3b9f;
const ISB: u32 = 0xd503_3fdf;
const BLR9: u32 = 0xd63f_0120;
const BLR10: u32 = 0xd63f_0140;
const RET: u32 = 0xd65f_03c0;
const TLBI: u32 = 0xd508_871f;
const LDR6: u32 = 0xf940_0086;
const LDR7: u32 = 0xf940_0107;
const LDR11: u32 = 0xf940_018b;
const KBASE: u64 = 0xffff_ff80_0000_0000;

fn put_words(b: &mut Bus, at: usize, words: &[u32]) {
    for (i, w) in words.iter().enumerate() {
        b.ram[at + 4 * i..at + 4 * i + 4].copy_from_slice(&w.to_le_bytes());
    }
}
fn put_u64(b: &mut Bus, at: usize, val: u64) {
    b.ram[at..at + 8].copy_from_slice(&val.to_le_bytes());
}
fn pte(b: &mut Bus, l3: usize, va: usize, desc: u64) {
    put_u64(b, l3 + 8 * (va >> 14), desc);
}
fn cpu(pc: u64) -> CpuState {
    CpuState {
        pc,
        ..Default::default()
    }
}

fn mapped_16k(ram_size: usize) -> (Bus, CpuState) {
    let mut b = Bus::new(ram_size);
    let mut s = cpu(0x20000);
    s.sys.sctlr_el1 = 1;
    s.sys.tcr_el1 = (2 << 32) | (1 << 30) | (25 << 16) | (2 << 14) | 25;
    s.sys.ttbr0_el1 = (1 << 48) | 0x4000;
    s.sys.mair_el1 = 0xff00;
    put_u64(&mut b, 0x4000, 0x8003);
    put_u64(&mut b, 0x8000, 0xc003);
    pte(&mut b, 0xc000, 0x20000, 0x20407);
    (b, s)
}

fn make_pair(b: Bus, s: &CpuState) -> (LeaseBus, Tier1JitEngine<LeaseBus>, Interpreter<Bus>) {
    let cfg = default_macos_config();
    let lease = LeaseBus::from_bus(&b);
    let mut jit = Tier1JitEngine::with_arena(cfg, lease.clone(), 0, 1 << 20).unwrap();
    let mut vm = Interpreter::new(cfg, TranslationMode::SoftTlb, b, 0).unwrap();
    jit.replace_state(s.clone()).unwrap();
    vm.replace_state(s.clone()).unwrap();
    (lease, jit, vm)
}

fn run_pair(b: &Bus, s: &CpuState, budgets: &[u64]) -> Tier1JitEngine<LeaseBus> {
    let (_, mut jit, mut vm) = make_pair(b.clone(), s);
    for &n in budgets {
        assert_eq!(vm.run(n).unwrap(), jit.run(n).unwrap());
        assert_eq!(vm.state(), jit.state());
    }
    assert_eq!(vm.platform().ram, jit.platform().to_bytes());
    jit
}

struct HookBus {
    bus: LeaseBus,
    hub: Option<Arc<TlbiBroadcast>>,
    monitor: Arc<ExclusiveMonitor>,
    smp: Arc<AtomicBool>,
    writes: Arc<AtomicU64>,
    ic_on_fetch: Option<(u64, u64, AtomicBool)>,
}

impl Platform for HookBus {
    fn read(&mut self, pa: Gpa, data: &mut [u8]) -> Result<BusAccessResult, VmmError> {
        if let Some((fpa, target, fired)) = &self.ic_on_fetch
            && pa.0 == *fpa
            && !fired.swap(true, Ordering::AcqRel)
            && let Some(hub) = &self.hub
        {
            hub.broadcast_ic(Some(*target));
        }
        self.bus.read(pa, data)
    }
    fn write(&mut self, pa: Gpa, data: &[u8]) -> Result<BusAccessResult, VmmError> {
        self.writes.fetch_add(1, Ordering::Relaxed);
        self.bus.write(pa, data)
    }
    fn is_ram_pa(&self, pa: Gpa, len: usize) -> bool {
        self.bus.is_ram_pa(pa, len)
    }
    fn is_smp(&self) -> bool {
        self.smp.load(Ordering::Acquire)
    }
    fn exclusive_monitor(&self) -> Option<&Arc<ExclusiveMonitor>> {
        Some(&self.monitor)
    }
    fn tlbi_sync(&self) -> Option<&Arc<TlbiBroadcast>> {
        self.hub.as_ref()
    }
}

impl JitPlatform for HookBus {
    fn ram(&self) -> Option<Ram<'_>> {
        self.bus.ram()
    }
}

/// Test 1: 256-line `IC IVAU` on an uncompiled 16 KiB page causes 0 flushes & 0 extra invalidations.
#[test]
fn ic_ivau_256_lines_uncompiled_page_skips_all_flushes() {
    let (mut b, mut s) = mapped_16k(0x60000);
    pte(&mut b, 0xc000, 0x24000, 0x34407);
    pte(&mut b, 0xc000, 0x28000, 0x38407);
    put_u64(&mut b, 0x34000, 0x1234_5678_9abc_def0);
    put_words(
        &mut b,
        0x20000,
        &[LDR6, LDR6, IC_X1, 0x9101_0021, 0xf100_0442],
    );
    put_words(&mut b, 0x20014, &[0x54ff_ffa1, DSB, ISB, LDR6]);
    (s.x[1], s.x[2], s.x[4]) = (0x28000, 256, 0x24000);
    let jit = run_pair(&b, &s, &[2, 256 * 4 + 3]);
    let st = jit.stats();
    assert_eq!(
        (jit.state().x[6], jit.state().pc),
        (0x1234_5678_9abc_def0, 0x20024)
    );
    assert_eq!((st.cache_flushes, st.fast_invalidations), (0, 1));
    assert!(st.fast_hits >= 2 && st.compiled_blocks <= 6);
}

/// Test 2: 256-line `IC IVAU` on a compiled 16 KiB page evicts once on line 0; lines 1..255 are no-ops.
#[test]
fn ic_ivau_256_lines_compiled_16k_page_evicts_granule_once() {
    let (mut b, mut s) = mapped_16k(0x60000);
    pte(&mut b, 0xc000, 0x24000, 0x34407);
    pte(&mut b, 0xc000, 0x28000, 0x38407);
    put_words(&mut b, 0x34000, &[ADD1, RET]);
    put_words(&mut b, 0x38000, &[ADD10, RET]);
    put_words(
        &mut b,
        0x20000,
        &[BLR9, BLR10, IC_X1, 0x9101_0021, 0xf100_0442],
    );
    put_words(&mut b, 0x20014, &[0x54ff_ffa1, DSB, ISB, BLR10, BLR9]);
    (s.x[1], s.x[2], s.x[9], s.x[10]) = (0x24000, 256, 0x24000, 0x28000);
    let (mut lease, mut jit, mut vm) = make_pair(b, &s);
    assert_eq!(vm.run(6).unwrap(), jit.run(6).unwrap());
    assert_eq!((jit.state().x[0], jit.stats().cache_flushes), (11, 0));
    let patch = ADD7.to_le_bytes();
    vm.platform_mut().ram[0x34000..0x34004].copy_from_slice(&patch);
    lease.write(Gpa(0x34000), &patch).unwrap();
    assert_eq!(vm.run(1026).unwrap(), jit.run(1026).unwrap());
    assert_eq!(jit.stats().cache_flushes, 1);
    let c0 = jit.stats().compiled_blocks;
    assert_eq!(vm.run(3).unwrap(), jit.run(3).unwrap());
    assert_eq!(
        (jit.state().x[0], jit.stats().compiled_blocks),
        (21, c0 + 1)
    );
    assert_eq!(vm.run(3).unwrap(), jit.run(3).unwrap());
    assert_eq!((jit.state(), jit.state().x[0]), (vm.state(), 28));
    assert_eq!(
        (jit.stats().compiled_blocks, jit.stats().cache_flushes),
        (c0 + 3, 1)
    );
}

/// Test 3: SMP remote `IC IVAU` skips uncompiled pages, evicts compiled granule, handles ring wrap.
#[test]
fn smp_remote_ic_ivau_skips_uncompiled_evicts_compiled_and_handles_overflow() {
    let m = build_machine(TEST_RAM_MIB, 2);
    let (other, drv, uncomp) = (
        RAM_BASE + 0x1_0000,
        RAM_BASE + 0x2_0000,
        RAM_BASE + 0x4_0000,
    );
    write_words(m.memory(), ENTRY_PA, &[ADD1, RET]);
    write_words(m.memory(), other, &[ADD10, RET]);
    write_words(m.memory(), drv, &[BLR9, BLR10, 0x17ff_fffe]);
    write_words(
        m.memory(),
        SCRATCH_PA,
        &[IC_X1, 0x9101_0021, 0xf100_0442, 0x54ff_ffa1, DSB, ISB],
    );
    write_words(
        m.memory(),
        SCRATCH_PA + 24,
        &[0xb900_0085, DSB, 0xd50b_7524, DSB, ISB],
    );
    write_words(
        m.memory(),
        SCRATCH_PA + 44,
        &[0xb900_00c7, DSB, 0xd50b_7526, DSB, ISB],
    );
    let cfg = m.config().exec_config;
    let mk_vm = |id, st| {
        let p = m.vcpu_platform(id).unwrap();
        let mut vm: Interpreter<Arm64VcpuPlatform> =
            Interpreter::new(cfg, TranslationMode::SoftTlb, p, id).unwrap();
        vm.replace_state(st).unwrap();
        vm
    };
    let mut s0 = cpu(drv);
    (s0.x[9], s0.x[10]) = (ENTRY_PA, other);
    let mut jit = Tier1JitEngine::with_arena(cfg, m.vcpu_platform(0).unwrap(), 0, 1 << 20).unwrap();
    jit.replace_state(s0.clone()).unwrap();
    let mut vm0 = mk_vm(0, s0);
    let mut s1 = cpu(SCRATCH_PA);
    (s1.x[1], s1.x[2], s1.x[4]) = (uncomp, 64, ENTRY_PA);
    (s1.x[5], s1.x[6], s1.x[7]) = (ADD7.into(), other, ADD9.into());
    let mut writer = mk_vm(1, s1);
    assert_eq!(vm0.run(7).unwrap(), jit.run(7).unwrap());
    assert_eq!((jit.state().x[0], jit.stats().cache_flushes), (11, 0));
    let inv0 = jit.stats().fast_invalidations;
    assert_eq!(writer.run(258).unwrap().retired, 258);
    assert_eq!(m.tlbi_broadcast_hub().ic_epoch(), 64);
    assert_eq!(vm0.run(7).unwrap(), jit.run(7).unwrap());
    let st = jit.stats();
    assert_eq!(
        (
            jit.state().x[0],
            st.cache_flushes,
            st.fast_invalidations - inv0
        ),
        (22, 0, 0)
    );
    assert_eq!(writer.run(5).unwrap().retired, 5);
    assert_eq!(vm0.run(7).unwrap(), jit.run(7).unwrap());
    assert_eq!((jit.state(), jit.state().x[0]), (vm0.state(), 39));
    assert_eq!(jit.stats().cache_flushes, 1);
    assert_eq!(writer.run(5).unwrap().retired, 5);
    for _ in 0..300 {
        m.tlbi_broadcast_hub().broadcast_tlbi(Invalidate::All, 0);
    }
    assert_eq!(vm0.run(7).unwrap(), jit.run(7).unwrap());
    assert_eq!((jit.state(), jit.state().x[0]), (vm0.state(), 55));
    assert_eq!(jit.stats().cache_flushes, 2);
}

/// Test 4: Persistent banks survive `SVC`/`ERETAA`/`PAN`/`TTBR0` while enforcing PAN=1, ASID, TLBI.
#[test]
fn persistent_banks_survive_svc_eret_pan_ttbr0_while_enforcing_isolation_and_tlbi() {
    let mut b = Bus::new(0x90000);
    for (l1, l2, l3, cd, dd) in [
        (0x10000, 0x14000, 0x18000, 0x20407, 0x24407),
        (0x30000, 0x34000, 0x38000, 0x40cc7, 0x44c47),
        (0x50000, 0x54000, 0x58000, 0x40cc7, 0x48c47),
    ] {
        put_u64(&mut b, l1, l2 as u64 | 3);
        put_u64(&mut b, l2, l3 as u64 | 3);
        pte(&mut b, l3, 0x20000, cd);
        pte(&mut b, l3, 0x24000, dd);
    }
    pte(&mut b, 0x18000, 0x28000, 0x28407);
    pte(&mut b, 0x18000, 0x2c000, 0x18407);
    put_u64(&mut b, 0x24000, 0x55aa);
    put_u64(&mut b, 0x44000, 0x1111);
    put_u64(&mut b, 0x48000, 0x2222);
    put_words(&mut b, 0x20800, &[0xd500_409f, LDR11, 0xd500_419f, LDR11]);
    put_words(&mut b, 0x20200, &[0x1400_0000]);
    put_words(
        &mut b,
        0x40000,
        &[LDR6, 0x8b06_0000, 0xd400_0001, 0x17ff_fffd],
    );
    put_words(&mut b, 0x28000, &[ADD1, RET]);
    put_words(
        &mut b,
        0x20400,
        &[LDR7, 0x8b07_0000, BLR9, 0xd500_409f, LDR11, 0x8b0b_0000],
    );
    put_words(
        &mut b,
        0x20418,
        &[0xd500_419f, 0xaa03_03ef, 0xaa0e_03e3, 0xaa0f_03ee],
    );
    put_words(&mut b, 0x20428, &[0xd518_2003, 0xd518_4025, 0xd69f_0bff]);
    let mut s = cpu(0x20000);
    (s.pstate.el, s.pstate.spsel) = (0, false);
    s.sys.sctlr_el1 = 1;
    s.sys.tcr_el1 = (2 << 32) | (1 << 30) | (25 << 16) | (2 << 14) | 25;
    (s.sys.ttbr0_el1, s.sys.ttbr1_el1, s.sys.mair_el1) = ((1 << 48) | 0x30000, 0x10000, 0xff00);
    s.sys.vbar_el1 = KBASE + 0x20000;
    (s.x[3], s.x[4], s.x[5], s.x[8]) = (s.sys.ttbr0_el1, 0x24000, 0x20000, KBASE + 0x24000);
    (s.x[9], s.x[12], s.x[14]) = (KBASE + 0x28000, 0x24000, (2 << 48) | 0x50000);
    let jit = run_pair(&b, &s, &[18 * 64]);
    let st = jit.stats();
    let per_pair = 0x1111 + 0x55aa + 1 + 0x1111 + 0x2222 + 0x55aa + 1 + 0x2222;
    assert_eq!(jit.state().x[0], 32 * per_pair);
    assert_eq!((st.cache_flushes, st.fast_invalidations), (0, 1));
    assert_eq!(st.fast_hits, 186);
    assert!(st.chained_transitions > 0);
    let mut pan_s = s.clone();
    (pan_s.pstate.el, pan_s.pstate.spsel, pan_s.pan, pan_s.pc) = (1, true, true, KBASE + 0x20800);
    let jp = run_pair(&b, &pan_s, &[4]);
    assert_eq!(
        (jp.state().sys.esr_el1 >> 26, jp.state().sys.far_el1),
        (0x25, 0x24000)
    );
    assert_eq!(jp.stats().fast_invalidations, 1);
    put_u64(&mut b, 0x28000, 0xdead_beef);
    put_words(&mut b, 0x20900, &[LDR7, 0xf900_0022, TLBI, LDR7]);
    let mut ts = cpu(KBASE + 0x20900);
    (ts.pan, ts.sys) = (true, s.sys);
    (ts.x[1], ts.x[2], ts.x[8]) = (
        KBASE + 0x2c000 + 8 * (0x24000 >> 14),
        0x28407,
        KBASE + 0x24000,
    );
    let jt = run_pair(&b, &ts, &[4]);
    assert_eq!(
        (jt.state().x[7], jt.stats().cache_flushes),
        (0xdead_beef, 0)
    );
}

/// Test 5: Intra-16 KiB direct chaining, `IBTC_LEN = 1024` (128 targets), and sub-page 3 SMC eviction.
#[test]
fn intra_16k_direct_chaining_ibtc_1024_and_subpage3_smc_eviction() {
    let (mut b, mut s) = mapped_16k(0x14_0000);
    pte(&mut b, 0xc000, 0x20000, 0x30407);
    pte(&mut b, 0xc000, 0x24000, 0x34407);
    put_words(&mut b, 0x30000, &[0x1400_0c00]);
    put_words(&mut b, 0x33000, &[ADD1, 0xf100_0442, 0x54fe_7fc1, RET]);
    put_words(&mut b, 0x34000, &[BLR9, IC_X1, DSB, ISB, BLR9]);
    (s.pc, s.x[1], s.x[2], s.x[9]) = (0x24000, 0x23000, 16, 0x20000);
    let (mut lease, mut jit, mut vm) = make_pair(b, &s);
    assert_eq!(vm.run(66).unwrap(), jit.run(66).unwrap());
    assert!(jit.state().x[0] == 16 && jit.stats().chained_transitions > 0);
    let patch = ADD9.to_le_bytes();
    vm.platform_mut().ram[0x33000..0x33004].copy_from_slice(&patch);
    lease.write(Gpa(0x33000), &patch).unwrap();
    assert_eq!(vm.run(8).unwrap(), jit.run(8).unwrap());
    assert_eq!((jit.state(), jit.state().x[0]), (vm.state(), 25));
    assert_eq!(jit.stats().cache_flushes, 1);
    let mut b2 = Bus::new(0x10_0000);
    for i in 0..128usize {
        put_words(&mut b2, 0x40000 + i * 0x1000, &[ADD1, RET]);
    }
    put_words(&mut b2, 0, &[BLR9, 0x9140_0529, 0xf100_0442, 0x54ff_ffa1]);
    put_words(
        &mut b2,
        16,
        &[0xaa03_03e9, 0xaa04_03e2, 0xf100_04a5, 0x54ff_ff21],
    );
    let mut si = CpuState::default();
    (si.x[9], si.x[3], si.x[2], si.x[4], si.x[5]) = (0x40000, 0x40000, 128, 128, 3);
    let j = run_pair(&b2, &si, &[3 * (128 * 6 + 4)]);
    assert_eq!((j.state().x[0], j.stats().cache_flushes), (384, 0));
    assert!(j.stats().chained_transitions > 0);
}

/// Test 6: Active `ExclusiveMonitor` eagerly grants `EXCLUSIVE` on normal `LDR` refill.
#[test]
fn eager_exclusive_refill_and_monitor_coherence() {
    let (m_vm, m_jit) = (
        build_machine(TEST_RAM_MIB, 1),
        build_machine(TEST_RAM_MIB, 1),
    );
    for m in [&m_vm, &m_jit] {
        write_words(
            m.memory(),
            ENTRY_PA,
            &[LDR6, 0xc85f_7c86, 0xc807_7c85, 0xc85f_7c86],
        );
        write_words(
            m.memory(),
            ENTRY_PA + 16,
            &[0xf900_0085, 0xc807_7c85, 0xc85f_7c86],
        );
        write_words(m.memory(), ENTRY_PA + 28, &[0xd503_3f5f, 0xc807_7c85]);
        m.memory()
            .write_gpa(Gpa(DATA_PA), &0x100u64.to_le_bytes())
            .unwrap();
    }
    let mut s = cpu(ENTRY_PA);
    (s.x[4], s.x[5]) = (DATA_PA, 0x200);
    let cfg = m_vm.config().exec_config;
    let mut vm = Interpreter::new(cfg, TranslationMode::SoftTlb, m_vm, 0).unwrap();
    let mut jit = Tier1JitEngine::with_arena(cfg, m_jit, 0, 1 << 20).unwrap();
    vm.replace_state(s.clone()).unwrap();
    jit.replace_state(s).unwrap();
    assert_eq!(vm.run(1).unwrap(), jit.run(1).unwrap());
    let slow0 = jit.stats().slow_steps;
    assert_eq!(vm.run(2).unwrap(), jit.run(2).unwrap());
    assert_eq!(
        (jit.stats().slow_steps, jit.state().x[6], jit.state().x[7]),
        (slow0, 0x100, 0)
    );
    assert_eq!(vm.run(6).unwrap(), jit.run(6).unwrap());
    assert_eq!(
        (jit.state(), jit.state().x[6], jit.state().x[7]),
        (vm.state(), 0x200, 1)
    );
    assert!(jit.stats().fast_hits >= 5 && jit.stats().cache_flushes == 0);
}

/// Test 7 (R1-01): Concurrent remote `IcPa` during local `TLBI VMALLE1` must not mask FastTlb flush.
#[test]
fn r1_01_concurrent_remote_ic_pa_does_not_mask_local_tlbi() {
    let (mut b, mut s) = mapped_16k(0x60000);
    pte(&mut b, 0xc000, 0x24000, 0x34407);
    pte(&mut b, 0xc000, 0x28000, 0x0c407);
    put_u64(&mut b, 0x34000, 0x1111);
    put_u64(&mut b, 0x3c000, 0x9999);
    put_words(&mut b, 0x20000, &[LDR6, 0xf900_0022, TLBI, LDR6]);
    (s.x[1], s.x[2], s.x[4]) = (0x28000 + 8 * (0x24000 >> 14), 0x3c407, 0x24000);
    let hub = TlbiBroadcast::shared();
    let plat = HookBus {
        bus: LeaseBus::from_bus(&b),
        hub: Some(hub.clone()),
        monitor: ExclusiveMonitor::shared(2),
        smp: Arc::new(AtomicBool::new(true)),
        writes: Arc::new(AtomicU64::new(0)),
        ic_on_fetch: Some((0x20008, 0x20000, AtomicBool::new(false))),
    };
    let mut jit = Tier1JitEngine::with_arena(default_macos_config(), plat, 0, 1 << 20).unwrap();
    jit.replace_state(s).unwrap();
    assert_eq!(jit.run(4).unwrap().retired, 4);
    assert_eq!(
        (hub.ic_epoch(), jit.state().x[6], jit.stats().cache_flushes),
        (1, 0x9999, 1)
    );
}

/// Test 8 (R1-02): Immediate `UP -> SMP` flip after `budget = 1` on first dispatch or arena reset.
#[test]
fn r1_02_up_to_smp_flip_after_first_dispatch_and_arena_reset() {
    let run_case = |pre: usize, arena: usize| -> bool {
        let mut b = Bus::new(0x90000);
        put_words(&mut b, 0x80000, &[0xf900_0022, 0xd61f_0120]); // STR X2,[X1]; BR X9
        for i in 0..pre {
            let tgt = if i + 1 == pre {
                0x80000
            } else {
                (i + 1) * 0x1000
            };
            let off = ((tgt as i64 - (i * 0x1000) as i64) >> 2) as u32 & 0x03ff_ffff;
            put_words(&mut b, i * 0x1000, &[ADD1, 0x1400_0000 | (off - 1)]);
        }
        let smp = Arc::new(AtomicBool::new(false));
        let writes = Arc::new(AtomicU64::new(0));
        let plat = HookBus {
            bus: LeaseBus::from_bus(&b),
            hub: None,
            monitor: ExclusiveMonitor::shared(2),
            smp: smp.clone(),
            writes: writes.clone(),
            ic_on_fetch: None,
        };
        let mut jit = Tier1JitEngine::with_arena(default_macos_config(), plat, 0, arena).unwrap();
        let mut s = cpu(if pre == 0 { 0x80000 } else { 0 });
        (s.x[1], s.x[2], s.x[9]) = (0x84000, 0x55aa, 0x80000);
        jit.replace_state(s).unwrap();
        if pre != 0 {
            let n = (pre * 2) as u64;
            assert_eq!(jit.run(n).unwrap().retired, n);
        }
        let resets0 = jit.stats().arena_resets;
        assert_eq!((jit.state().pc, jit.run(1).unwrap().retired), (0x80000, 1));
        assert_eq!(jit.state().pc, 0x80004);
        if pre != 0 && jit.stats().arena_resets != resets0 + 1 {
            return false;
        }
        let (st, w0) = (jit.stats(), writes.load(Ordering::Relaxed));
        smp.store(true, Ordering::Release);
        assert_eq!(jit.run(4).unwrap().retired, 4);
        let st1 = jit.stats();
        assert_eq!(st1.fast_hits, st.fast_hits);
        assert_eq!(st1.chained_transitions, st.chained_transitions);
        assert!(writes.load(Ordering::Relaxed) >= w0 + 2);
        true
    };
    assert!(run_case(0, 65536));
    assert!((1..=127).any(|n| run_case(n, 4096)));
}
