#![cfg(all(target_arch = "x86_64", any(windows, target_os = "linux")))]

use crate::common::{Bus, LeaseBus};
use crate::common::{TEST_RAM_MIB, build_machine, write_words};
use fyrun_arm64::*;
use fyrun_jit::*;
use fyrun_machine_arm64::{Arm64SmpRunner, SmpEngineKind};
use fyrun_types::{BusAccessResult, Gpa, GuestMemory, HostSimdCap, VmmError};
use std::cell::Cell;

const FRQ: u32 = 0xdf00;
const PCT: u32 = 0xdf01;
const VCT: u32 = 0xdf02;
const TP: u32 = 0xde82;
const RO: u32 = 0xde83;
const TP1: u32 = 0xc684;
const DMB: u32 = 0xd503_3bbf;
const DSB: u32 = 0xd503_3f9f;
const ISB: u32 = 0xd503_3fdf;
const SUBS: u32 = 0xf100_0400; // SUBS X0, X0, #1

fn mrs(id: u32, rt: u32) -> u32 {
    0xd520_0000 | (id << 5) | rt
}

fn msr(id: u32, rt: u32) -> u32 {
    0xd500_0000 | (id << 5) | rt
}

#[derive(Clone)]
struct TestRam {
    mem: LeaseBus,
    smp: bool,
    inline: Cell<bool>,
}

impl TestRam {
    fn new(words: &[u32], smp: bool) -> Self {
        let mut bus = Bus::new(0x4000);
        for (dst, word) in bus.ram.as_chunks_mut::<4>().0.iter_mut().zip(words) {
            dst.copy_from_slice(&word.to_le_bytes());
        }
        Self {
            mem: LeaseBus::from_bus(&bus),
            smp,
            inline: Cell::new(true),
        }
    }
}

impl Platform for TestRam {
    fn read(&mut self, pa: Gpa, buf: &mut [u8]) -> Result<BusAccessResult, VmmError> {
        self.mem.read(pa, buf)
    }

    fn write(&mut self, pa: Gpa, buf: &[u8]) -> Result<BusAccessResult, VmmError> {
        self.mem.write(pa, buf)
    }

    fn is_smp(&self) -> bool {
        self.smp
    }

    fn cntvct_fast_path(&self) -> CntvctFastPath {
        if self.inline.get() {
            CntvctFastPath::Retired
        } else {
            CntvctFastPath::Slow
        }
    }
}

impl JitPlatform for TestRam {
    fn ram(&self) -> Option<Ram<'_>> {
        self.mem.ram()
    }
}

fn parity(words: &[u32], cpu: CpuState, smp: bool, budgets: &[u64]) -> Tier1JitEngine<TestRam> {
    let ram = TestRam::new(words, smp);
    let cfg = default_macos_config();
    let mut vm = Interpreter::new(cfg, TranslationMode::SoftTlb, ram.clone(), 0).unwrap();
    let mut jit = Tier1JitEngine::with_arena(cfg, ram, 0, 65536).unwrap();
    vm.replace_state(cpu.clone()).unwrap();
    jit.replace_state(cpu).unwrap();
    for &steps in budgets {
        assert_eq!(
            jit.run(steps).unwrap(),
            vm.run(steps).unwrap(),
            "{words:x?}"
        );
        assert_eq!(jit.state(), vm.state(), "{words:x?}");
    }
    jit
}

fn user(enables: u64) -> CpuState {
    let mut cpu = CpuState::default();
    cpu.pstate.el = 0;
    cpu.pstate.spsel = false;
    cpu.sys.cntkctl_el1 = enables;
    cpu.sys.vbar_el1 = 0x2000;
    cpu.sys.tpidrro_el0 = 0x5555;
    cpu.x[0] = 1;
    cpu
}

#[test]
fn registers_commit_across_entries_and_xzr_never_aliases_sp() {
    let mut cpu = CpuState::default();
    cpu.x[0] = 0xabcd_1234_5678_9012;
    cpu.sp_el1 = 0x8000;
    for id in [TP, RO, TP1, FRQ] {
        let words = [msr(id, 0), mrs(id, 1), mrs(id, 31), msr(id, 31), mrs(id, 2)];
        let jit = parity(&words, cpu.clone(), false, &[1, 4]);
        assert_eq!(jit.state().x[1], cpu.x[0]);
        assert_eq!(jit.state().x[2], 0);
        assert_eq!(jit.stats().slow_steps, 0);
    }
    for enables in 1..=3 {
        let id = if enables == 1 { PCT } else { VCT };
        let words = [
            msr(TP, 0),
            mrs(TP, 1),
            mrs(RO, 2),
            mrs(FRQ, 3),
            mrs(id, 4),
            mrs(id, 31),
        ];
        let jit = parity(&words, user(enables), false, &[6]);
        assert_eq!(jit.state().x[4], 4);
        assert_eq!(jit.stats().slow_steps, 0);
    }
}

#[test]
fn denied_access_replays_exact_syndrome_and_fault_pc() {
    for (enables, word) in [
        (1, mrs(VCT, 1)),
        (2, mrs(PCT, 2)),
        (0, mrs(FRQ, 31)),
        (0, mrs(VCT, 31)),
        (0, mrs(PCT, 31)),
        (3, msr(FRQ, 0)),
        (3, msr(RO, 0)),
        (3, mrs(TP1, 4)),
        (3, msr(TP1, 31)),
        (3, msr(VCT, 0)),
        (3, msr(PCT, 31)),
        (3, mrs(0xdf19, 3)),
    ] {
        let jit = parity(&[SUBS, msr(TP, 0), word], user(enables), false, &[3]);
        assert_eq!(jit.stats().slow_steps, 1);
        assert_eq!(jit.stats().native_retired, 2);
        assert_eq!(jit.state().sys.elr_el1, 8);
        assert_eq!(jit.state().pc, 0x2400);
    }
    for id in [VCT, PCT] {
        let jit = parity(&[msr(id, 31)], CpuState::default(), false, &[1]);
        assert_eq!(jit.stats().native_retired, 0);
        assert_eq!(jit.stats().slow_steps, 1);
    }
}

#[test]
fn barriers_and_sysregs_preserve_live_flags() {
    for smp in [false, true] {
        for word in [DMB, DSB, ISB, mrs(TP, 2), mrs(VCT, 2), msr(TP, 31)] {
            for initial in [1, 2] {
                let mut cpu = CpuState::default();
                cpu.x[0] = initial;
                let jit = parity(&[SUBS, word, 0x5400_0040], cpu, smp, &[3]); // B.EQ +8
                assert_eq!(jit.state().pc, if initial == 1 { 16 } else { 12 });
                assert_eq!(jit.stats().slow_steps, 0);
            }
        }
        let jit = parity(&[DMB, DSB, ISB], CpuState::default(), smp, &[3]);
        assert_eq!(jit.stats().slow_steps, 0);
    }
}

#[test]
fn mixed_loop_counts_before_mrs_across_prefix_chain_and_budget() {
    const N: u64 = 40_960;
    let words = [
        0x9100_0442, // ADD X2, X2, #1
        0xd53b_e041, // MRS X1, CNTVCT_EL0
        mrs(PCT, 3),
        DMB,
        DSB,
        ISB,
        SUBS,
        0x54ff_ff21, // B.NE -28
    ];
    let mut cpu = CpuState::default();
    cpu.x[0] = N;
    let mut baseline = Tier1JitEngine::with_arena(
        default_macos_config(),
        TestRam::new(&words, false),
        0,
        65536,
    )
    .unwrap();
    baseline.platform().inline.set(false);
    baseline.replace_state(cpu.clone()).unwrap();
    baseline.run(N * 8).unwrap();
    let jit = parity(&words, cpu, false, &[1, 3, N * 8 - 4]);
    assert_eq!(jit.state(), baseline.state());
    assert_eq!(jit.state().x[1], N * 8 - 7);
    assert_eq!(jit.state().x[3], N * 8 - 6);
    let stats = jit.stats();
    assert_eq!(baseline.stats().slow_steps, N * 2);
    assert_eq!(stats.slow_steps, 0);
    assert!(stats.chained_transitions > 0);
}

#[test]
fn clock_mode_change_invalidates_linked_code_and_custom_clock_keeps_side_effects() {
    let words = [mrs(VCT, 1), mrs(PCT, 31), 0x17ff_fffe]; // B -8
    let mut jit = parity(&words, CpuState::default(), false, &[6]);
    jit.platform().inline.set(false);
    jit.run(6).unwrap();
    assert_eq!(jit.stats().slow_steps, 4);
    jit.platform().inline.set(true);
    jit.run(6).unwrap();
    assert_eq!(jit.stats().slow_steps, 4);
    assert_eq!(jit.state().x[1], 15);

    let ram = TestRam::new(&words, false);
    let mut custom = Tier1JitEngine::with_arena(default_macos_config(), ram.mem, 1, 65536).unwrap();
    custom.run(6).unwrap();
    assert_eq!(custom.platform().clocks, 4);
    assert_eq!(custom.state().x[1], 1_000_003);
    assert_eq!(custom.stats().slow_steps, 4);
}

#[test]
fn timer_reads_stay_in_one_entry_and_use_device_frequency() {
    let machine = build_machine(TEST_RAM_MIB, 1);
    let mut cpu = machine.initial_cpu_state();
    cpu.x[0] = 1;
    cpu.sys.cntfrq_el0 = 17;
    cpu.sys.cpacr_el1 = 3 << 20;
    cpu.v[1] = 7;
    let mut words = vec![0x4ea1_8420]; // ADD V0.4S,V1.4S,V1.4S
    for r in 8..16 {
        words.push(0x9100_0400 | (r << 5) | r); // ADD Xr, Xr, #1
    }
    words.extend([
        SUBS,
        mrs(VCT, 1),
        mrs(PCT, 2),
        mrs(FRQ, 3),
        mrs(0xdf19, 4),
        mrs(VCT, 31),
        0x5400_0040,
    ]);
    write_words(machine.memory(), cpu.pc, &words);
    machine.advance_time(987654).unwrap();
    let cfg = default_macos_config();
    let mut vm = Interpreter::new(
        cfg,
        TranslationMode::SoftTlb,
        machine.vcpu_platform(0).unwrap(),
        0,
    )
    .unwrap();
    let mut jit =
        Tier1JitEngine::with_arena(cfg, machine.vcpu_platform(0).unwrap(), 0, 65536).unwrap();
    vm.replace_state(cpu.clone()).unwrap();
    jit.replace_state(cpu.clone()).unwrap();
    let n = words.len() as u64;
    vm.run(n).unwrap();
    assert_eq!(jit.run_one_block_checking_xmm(n).unwrap(), (n, true));
    assert_eq!(jit.state(), vm.state());
    assert_eq!(jit.state().x[1], 987654);
    assert_eq!(jit.state().x[3], machine.timer().freq().unwrap());
    assert_eq!(jit.stats().slow_steps, 0);

    let run = Arm64SmpRunner::new(&machine, SmpEngineKind::Jit)
        .with_realtime(true)
        .run(cpu, n)
        .unwrap();
    let x = run.vcpus[0].state.x;
    assert_eq!(run.vcpus[0].retired, n);
    assert!(x[2] >= x[1] && x[1] > 987654);
}

#[test]
fn timer_error_commits_only_the_prefix_even_for_xzr() {
    let machine = build_machine(TEST_RAM_MIB, 1);
    let mut cpu = machine.initial_cpu_state();
    cpu.x[0] = 1;
    let words = [SUBS, msr(TP, 0), mrs(PCT, 31), mrs(VCT, 1)];
    write_words(machine.memory(), cpu.pc, &words);
    // The timer rejects index 1 on a single-vCPU device.
    let mut jit = Tier1JitEngine::with_arena(
        default_macos_config(),
        machine.vcpu_platform(0).unwrap(),
        1,
        65536,
    )
    .unwrap();
    jit.replace_state(cpu.clone()).unwrap();
    let err = jit.run(4).unwrap_err();
    assert!(matches!(err, VmmError::InvalidConfig(ref msg) if msg.contains("timer vCPU")));
    assert_eq!(jit.state().pc, cpu.pc + 8);
    assert_eq!(jit.state().pstate.nzcv, 6);
    assert_eq!(jit.stats().native_retired, 2);
    assert_eq!(jit.stats().slow_steps, 0);
}

#[test]
fn timer_frequency_writes_retain_device_side_effects() {
    let machine = build_machine(TEST_RAM_MIB, 1);
    let mut cpu = machine.initial_cpu_state();
    cpu.x[0] = 1_000_000;
    let words = [msr(FRQ, 0), mrs(FRQ, 1), msr(FRQ, 31), mrs(FRQ, 2)];
    write_words(machine.memory(), cpu.pc, &words);
    let mut jit = Tier1JitEngine::with_arena(
        default_macos_config(),
        machine.vcpu_platform(0).unwrap(),
        0,
        65536,
    )
    .unwrap();
    jit.replace_state(cpu.clone()).unwrap();
    jit.run(4).unwrap();
    assert_eq!(jit.state().sys.cntfrq_el0, cpu.sys.cntfrq_el0);
    assert_eq!(jit.state().x[1..3], [cpu.x[0]; 2]);
    assert_eq!(machine.timer().freq().unwrap(), cpu.x[0]);
    assert_eq!(jit.stats().slow_steps, 2);
}

const DC_ZVA_X1: u32 = 0xd50b_7421;
const LDRB_W8_X1: u32 = 0x3940_0028;

fn put_words(ram: &mut [u8], off: usize, code: &[u32]) {
    for (dst, w) in ram[off..].as_chunks_mut::<4>().0.iter_mut().zip(code) {
        dst.copy_from_slice(&w.to_le_bytes());
    }
}

fn diff_bus(bus: Bus, cpu: CpuState, cap: HostSimdCap, budget: u64) -> Tier1JitEngine<LeaseBus> {
    let cfg = default_macos_config();
    let mut vm = Interpreter::new(cfg, TranslationMode::SoftTlb, bus.clone(), 0).unwrap();
    let mut jit = Tier1JitEngine::with_arena(cfg, LeaseBus::from_bus(&bus), 0, 65536).unwrap();
    jit.set_host_simd_cap(cap);
    vm.replace_state(cpu.clone()).unwrap();
    jit.replace_state(cpu).unwrap();
    assert_eq!(jit.run(budget).unwrap(), vm.run(budget).unwrap());
    assert_eq!(jit.state(), vm.state());
    assert_eq!(jit.platform().to_bytes(), vm.platform().ram);
    jit
}

fn dc_zva_mmu_bus(shift: u8, code: &[u32], fl: u64) -> (Bus, CpuState) {
    let mut bus = Bus::new(0x30000);
    put_words(&mut bus.ram, 0x10000, code);
    bus.ram[0x14000..0x28000].fill(0xa5);
    bus.ram[0..0x100].fill(0x5a);
    let mut pte = |off: usize, val: u64| bus.ram[off..off + 8].copy_from_slice(&val.to_le_bytes());
    pte(0x4000, 0x8003);
    pte(0x8000, 0xc003);
    pte(0xc000, fl);
    let attrs = [0x4c7, fl, 0x403, 0x487, 0x447, 0x483, 0x407];
    for (k, a) in attrs.into_iter().enumerate() {
        let va = (k + 4) << 14;
        pte(0xc000 + (va >> shift) * 8, va as u64 | a);
    }
    let mut cpu = CpuState::default();
    (cpu.pc, cpu.sp_el1, cpu.sp_el0) = (0x10000, 0x123, 0x123);
    cpu.sys.sctlr_el1 = 1 | 2 | 8 | 16; // M|A|SA|SA0
    cpu.sys.tcr_el1 = (2 << 32) | (2 << 30) | (25 << 16) | 25 | ((shift == 14) as u64 * (2 << 14));
    (cpu.sys.ttbr0_el1, cpu.sys.mair_el1, cpu.sys.vbar_el1) = ((9 << 48) | 0x4000, 0xff00, 0x28000);
    (bus, cpu)
}

#[test]
fn dc_zva_native_mmu_off_on_4k_16k_xzr_simd_and_flags() {
    let loop_w = [DC_ZVA_X1, 0x9101_0021, 0xf100_0442, 0x54ff_ffa1];
    let mmu_w = [LDRB_W8_X1, 0x3940_0068, SUBS, DC_ZVA_X1];
    let mmu_t = [0xd50b_743f, 0x5400_0040, 0xd280_0027, 0xd280_0047];
    for cap in [HostSimdCap::Sse2, HostSimdCap::Auto] {
        // MMU OFF + tight 4-insn self-loop: 1 cold page miss, then 100% native hits.
        let mut bus = Bus::new(0x4000);
        put_words(&mut bus.ram, 0x1000, &loop_w);
        bus.ram[0x2000..0x3000].fill(0xa5);
        let mut cpu = CpuState::default();
        (cpu.pc, cpu.x[1], cpu.x[2]) = (0x1000, 0x2040 + 17, 16);
        let jit = diff_bus(bus, cpu, cap, 64);
        let st = jit.stats();
        assert_eq!((st.slow_steps, st.native_retired), (1, 63));
        let m = jit.platform().to_bytes();
        assert!(m[0x2000..0x2040] == [0xa5; 64] && m[0x2440..0x2480] == [0xa5; 64]);
        assert!(m[0x2040..0x2440].iter().all(|&b| b == 0));

        // MMU ON (4K & 16K): unaligned DC ZVA, XZR, live flags, and XMM6..15 ABI probe.
        for shift in [12u8, 14] {
            let (mut bus, mut cpu) = dc_zva_mmu_bus(shift, &mmu_w, 0x407);
            put_words(&mut bus.ram, 0x10010, &mmu_t);
            (cpu.x[0], cpu.x[1]) = (1, 0x14080 + 17);
            let mut jit = diff_bus(bus, cpu.clone(), cap, 7);
            assert_eq!((jit.stats().slow_steps, jit.stats().native_retired), (2, 5));
            assert_eq!(jit.state().x[7], 2);
            let m = jit.platform().to_bytes();
            assert!(m[0x14040..0x14080] == [0xa5; 64] && m[0x14080..0x140c0] == [0; 64]);
            assert!(m[0x140c0..0x14100] == [0xa5; 64] && m[0..64] == [0; 64]);
            assert_eq!(m[64..128], [0x5a; 64]);
            jit.replace_state(cpu).unwrap();
            jit.run(2).unwrap();
            assert_eq!(jit.run_one_block_checking_xmm(4).unwrap(), (4, true));
        }
    }
}

#[test]
fn dc_zva_el0_dze_faults_mmio_smc_and_exclusive_monitor() {
    let auto = HostSimdCap::Auto;
    // 1. EL0 DZE=1 (native) -> SVC -> EL1 clears DZE=0 & bumps X1 -> ERET to same PC (traps!).
    let (mut bus, mut el0) = dc_zva_mmu_bus(12, &[LDRB_W8_X1, DC_ZVA_X1, 0xd400_0001], 0x447);
    let vec = [0xd518_1006, 0x9101_0021, 0xd518_4027, 0xd69f_03e0];
    put_words(&mut bus.ram, 0x28400, &vec);
    (el0.pstate.el, el0.pstate.spsel) = (0, false);
    (el0.x[1], el0.x[6], el0.x[7]) = (0x14000 + 19, el0.sys.sctlr_el1, 0x10004);
    el0.sys.sctlr_el1 |= 1 << 14;
    let jit = diff_bus(bus, el0, auto, 8);
    let (r, s) = (jit.stats().native_retired, jit.state());
    assert_eq!((r, s.pc, s.sys.elr_el1), (2, 0x28400, 0x10004));
    let m = jit.platform().to_bytes();
    assert!(m[0x14000..0x14040] == [0; 64] && m[0x14040..0x14080] == [0xa5; 64]);
    // 2. RO, PAN=1, Device (RW 2x + RO 0x483 DC ZVA & unaligned STR), and SMC fault/bail cleanly.
    let f = [(0x1c000, 0, 0x4f, 2), (0x20000, 1, 0x4f, 1)];
    let d = [(0x18000, 0, 0x61, 4), (0x24000, 0, 0x61, 2)];
    for (va, pan, iss, n) in f.into_iter().chain(d) {
        let (mut bus, mut cpu) = dc_zva_mmu_bus(12, &[LDRB_W8_X1, DC_ZVA_X1], 0x407);
        put_words(&mut bus.ram, 0x28200, &[0xd69f_03e0]); // ERET replays DC ZVA
        (cpu.pc, cpu.x[1], cpu.pan) = (0x10000 + 4 * pan, va, pan != 0);
        let jit = diff_bus(bus, cpu, auto, n);
        let (st, s, o) = (jit.stats(), jit.state(), va as usize);
        let (e, r) = (s.sys.esr_el1, u64::from(n == 4));
        assert_eq!((st.slow_steps, st.native_retired), (n - r, r));
        assert_eq!((s.pc, s.sys.elr_el1), (0x28200, 0x10004));
        assert_eq!((e >> 26, e & 0x17f), (0x25, iss));
        assert_eq!(jit.platform().to_bytes()[o..o + 64], [0xa5; 64]);
    }
    let (bus, mut ro_dev) = dc_zva_mmu_bus(12, &[0xf900_0020], 0x407); // unaligned STR X0,[X1]
    (ro_dev.x[1], ro_dev.sys.sctlr_el1) = (0x24001, ro_dev.sys.sctlr_el1 & !2); // SCTLR.A=0
    let jit = diff_bus(bus, ro_dev, auto, 1);
    let e = jit.state().sys.esr_el1;
    assert_eq!((jit.state().pc, e >> 26, e & 0x17f), (0x28200, 0x25, 0x61));
    assert_eq!(jit.platform().to_bytes()[0x24000..0x24040], [0xa5; 64]);
    let mut smc = Bus::new(0x4000);
    put_words(&mut smc.ram, 0x1000, &[0xd280_0027, 0x1400_03ff]);
    put_words(&mut smc.ram, 0x2000, &[DC_ZVA_X1, 0x17ff_fbff]);
    let mut cpu = CpuState::default();
    (cpu.pc, cpu.x[1], cpu.sys.vbar_el1) = (0x1000, 0x1000, 0x3000);
    let jit = diff_bus(smc, cpu, auto, 5);
    assert_eq!((jit.state().pc, jit.state().sys.elr_el1), (0x3200, 0x1000));
    // 3. Exclusive reservation on same vs different 64B line (UP and SMP).
    let ex = [LDRB_W8_X1, 0xc85f_7c23, 0xd50b_7422, 0xc804_7c25];
    let mut seed = [0xa5u8; 128];
    seed[8..16].copy_from_slice(&0x1122_3344_5566_7788u64.to_le_bytes());
    for (smp, same) in [(false, true), (false, false), (true, true), (true, false)] {
        let mv = build_machine(TEST_RAM_MIB, 1 + u16::from(smp));
        let mj = build_machine(TEST_RAM_MIB, 1 + u16::from(smp));
        let mut cpu = mv.initial_cpu_state();
        let base = cpu.pc + 0x2000;
        for mem in [mv.memory(), mj.memory()] {
            write_words(mem, cpu.pc, &ex);
            mem.write_gpa(Gpa(base), &seed).unwrap();
        }
        (cpu.x[1], cpu.x[2], cpu.x[5]) = (base + 8, base + if same { 24 } else { 81 }, 0xdead);
        let cfg = mv.config().exec_config;
        let pv = mv.vcpu_platform(0).unwrap();
        let pj = mj.vcpu_platform(0).unwrap();
        let mut vm = Interpreter::new(cfg, TranslationMode::SoftTlb, pv, 0).unwrap();
        let mut jit = Tier1JitEngine::with_arena(cfg, pj, 0, 65536).unwrap();
        vm.replace_state(cpu.clone()).unwrap();
        jit.replace_state(cpu).unwrap();
        assert_eq!(vm.run(4).unwrap(), jit.run(4).unwrap());
        assert!(vm.state() == jit.state() && jit.state().x[4] == u64::from(same));
        let (mut rv, mut rj) = ([0u8; 128], [0u8; 128]);
        mv.memory().read_gpa(Gpa(base), &mut rv).unwrap();
        mj.memory().read_gpa(Gpa(base), &mut rj).unwrap();
        assert!(rv == rj && (!smp || same || jit.stats().slow_steps == 1));
    }
}
