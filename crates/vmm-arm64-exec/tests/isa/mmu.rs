use crate::common::Bus;
use vmm_arm64_exec::*;

const MODES: [TranslationMode; 2] = [TranslationMode::Uncached, TranslationMode::SoftTlb];
const CODE: usize = 0x20000;
const DATA: u64 = 0x40000;
const LEAVES: usize = 0xc000;
const ROOT: usize = 0x4000;
const UPPER: u64 = 0xffff_ff80_0000_0000;
const PAGE: u64 = 0x407;
const LDR: u32 = 0xf9400020; // ldr x0,[x1]
const STR: u32 = 0xf9000020;

fn put(bus: &mut Bus, off: usize, x: u64) {
    bus.ram[off..off + 8].copy_from_slice(&x.to_le_bytes());
}
fn code(bus: &mut Bus, off: usize, words: &[u32]) {
    for (dst, w) in bus.ram[off..].as_chunks_mut::<4>().0.iter_mut().zip(words) {
        dst.copy_from_slice(&w.to_le_bytes());
    }
}

fn setup(shift: u8, words: &[u32]) -> (Bus, CpuState) {
    let mut bus = Bus::new(0x60000);
    let mut state = CpuState::default();
    state.sys.sctlr_el1 = 1;
    state.sys.tcr_el1 =
        (2 << 32) | (2 << 30) | (25 << 16) | 25 | if shift == 14 { 2 << 14 } else { 0 };
    state.sys.ttbr0_el1 = (9 << 48) | ROOT as u64;
    state.sys.mair_el1 = 0xff00;
    state.sys.vbar_el1 = 0x800;
    state.x[1] = 1 << shift;
    put(&mut bus, ROOT, 0x8003);
    put(&mut bus, 0x8000, LEAVES as u64 | 3);
    put(&mut bus, LEAVES, CODE as u64 | PAGE | 128);
    put(&mut bus, LEAVES + 8, DATA | PAGE | (1 << 11));
    put(&mut bus, DATA as usize, 77);
    code(&mut bus, CODE, words);
    (bus, state)
}

fn start(mode: TranslationMode, bus: Bus, state: CpuState) -> Interpreter<Bus> {
    let mut vm = Interpreter::new(default_macos_config(), mode, bus, 0).unwrap();
    vm.replace_state(state).unwrap();
    vm
}

#[test]
fn separate_upper_root_and_independent_granules() {
    for mode in MODES {
        for upper in [12, 14] {
            let (mut bus, mut s) = setup(26 - upper, &[LDR]);
            s.sys.ttbr1_el1 = 0x10000;
            if upper == 14 {
                s.sys.tcr_el1 ^= 3 << 30;
            }
            put(&mut bus, 0x10000, 0x14003);
            put(&mut bus, 0x14000, 0x18003);
            put(&mut bus, 0x18008, 0x50000 | PAGE);
            put(&mut bus, 0x50000, 0xface);
            s.x[1] = UPPER + (1 << upper);
            let mut vm = start(mode, bus, s);
            assert_eq!(vm.step().unwrap(), StepOutcome::Retired);
            assert_eq!(vm.state().x[0], 0xface);
        }
    }
}

#[test]
fn level_two_blocks_and_level_one_4k_block() {
    for mode in MODES {
        for (shift, level) in [(12, 1), (12, 2), (14, 2)] {
            let (mut bus, mut s) = setup(shift, &[LDR]);
            let (slot, span) = if level == 1 {
                (ROOT + 8, 1 << 30)
            } else {
                (0x8008, 1 << (2 * shift - 3))
            };
            put(&mut bus, slot, PAGE & !2);
            s.x[1] = span + DATA;
            let mut vm = start(mode, bus, s);
            assert_eq!(vm.step().unwrap(), StepOutcome::Retired);
            assert_eq!(vm.state().x[0], 77);
        }
    }
}

fn fault(mode: TranslationMode, bus: Bus, s: CpuState, ec: u64, iss: u64, far: u64) {
    let mut vm = start(mode, bus, s.clone());
    assert_eq!(vm.step().unwrap(), StepOutcome::Exception);
    let cpu = vm.state();
    assert_eq!(cpu.sys.esr_el1, (ec << 26) | (1 << 25) | iss);
    assert_eq!(cpu.sys.far_el1, far);
    assert_eq!(cpu.sys.elr_el1, s.pc);
    assert_eq!(cpu.pstate.el, 1);
    assert_eq!(
        cpu.pc,
        match (s.pstate.el, s.pstate.spsel) {
            (0, _) => 0xc00,
            (_, true) => 0xa00,
            _ => 0x800,
        }
    );
    assert_eq!(vm.stats().retired, 0);
}

#[test]
fn data_abort_syndromes_and_table_restrictions() {
    for mode in MODES {
        for shift in [12, 14] {
            let addr = 1 << shift;
            for (ins, desc, table, iss) in [
                (LDR, 0, 0, 7),
                (LDR, PAGE & !1024, 0, 11),
                (STR, PAGE | 128, 0, 79),
                (STR, PAGE, 1 << 62, 79),
                (LDR, PAGE | 1 << 40, 0, 3),
            ] {
                let (mut bus, s) = setup(shift, &[ins]);
                put(&mut bus, LEAVES + 8, DATA | desc);
                put(&mut bus, ROOT, 0x8003 | table);
                fault(mode, bus, s, 0x25, iss, addr);
            }
            let (mut bus, mut s) = setup(shift, &[LDR]);
            put(&mut bus, LEAVES, CODE as u64 | PAGE | 192);
            put(&mut bus, LEAVES + 8, DATA | PAGE | 64);
            put(&mut bus, ROOT, 0x8003 | (1 << 61));
            s.pstate.el = 0;
            s.pstate.spsel = false;
            fault(mode, bus, s, 0x24, 15, addr);
        }
    }
}

#[test]
fn fetch_execute_never_and_vector_return() {
    for mode in MODES {
        for (user, leaf, table) in [
            (false, 1 << 53, 0),
            (true, 1 << 54, 0),
            (false, 0, 1 << 59),
            (true, 0, 1 << 60),
        ] {
            let (mut bus, mut s) = setup(14, &[LDR]);
            s.pstate.el = u8::from(!user);
            s.pstate.spsel = !user;
            put(&mut bus, ROOT, 0x8003 | table);
            put(&mut bus, LEAVES, CODE as u64 | PAGE | 192 | leaf);
            fault(mode, bus, s, if user { 0x20 } else { 0x21 }, 15, 0);
        }
        let (mut bus, mut s) = setup(12, &[LDR]);
        s.pstate.spsel = false;
        s.pstate.nzcv = 10;
        s.pstate.daif = 1;
        s.x[1] = 1 << 39;
        code(&mut bus, CODE + 0x800, &[0xd69f03e0]);
        let mut vm = start(mode, bus, s.clone());
        assert_eq!(vm.step().unwrap(), StepOutcome::Exception);
        assert_eq!(vm.state().sys.spsr_el1, 0xa0000044);
        assert_eq!(vm.state().pc, 0x800);
        assert_eq!(vm.step().unwrap(), StepOutcome::Retired);
        assert_eq!(vm.state().pc, s.pc);
        assert_eq!(vm.state().pstate, s.pstate);
    }
}

#[test]
fn address_alignment_epd_and_unsupported_granules() {
    for mode in MODES {
        let (bus, mut s) = setup(12, &[LDR]);
        s.x[1] = 1 << 39;
        fault(mode, bus, s, 0x25, 0, 1 << 39);
        for device in [false, true] {
            let (mut bus, mut s) = setup(12, &[LDR]);
            if device {
                put(&mut bus, LEAVES + 8, DATA | 0x403);
            } else {
                s.sys.sctlr_el1 |= 2;
            }
            s.x[1] += 1;
            fault(mode, bus, s, 0x25, 0x21, 4097);
        }
        for bits in [128, 1 << 14] {
            let (bus, mut s) = setup(12, &[LDR]);
            s.sys.tcr_el1 |= bits;
            fault(mode, bus, s, 0x21, 4, 0);
        }
        for bits in [1 << 23, 1 << 30] {
            let (bus, mut s) = setup(12, &[LDR]);
            s.sys.tcr_el1 |= bits;
            s.x[1] = UPPER;
            fault(mode, bus, s, 0x25, 4, UPPER);
        }
        let (bus, mut s) = setup(12, &[LDR]);
        s.pc = 2;
        fault(mode, bus, s, 0x22, 0, 2);
    }
}

#[test]
fn cross_page_normal_access_uses_both_translations() {
    for mode in MODES {
        let (mut bus, mut s) = setup(12, &[LDR, STR]);
        put(&mut bus, LEAVES + 16, 0x50000 | PAGE);
        put(&mut bus, 0x40ff8, 0x1234567800000000);
        put(&mut bus, 0x50000, 0xabcdef01);
        s.x[1] = 0x1ffc;
        let mut vm = start(mode, bus, s);
        assert_eq!(vm.step().unwrap(), StepOutcome::Retired);
        assert_eq!(vm.state().x[0], 0xabcdef0112345678);
        vm.platform_mut().ram[0x50000..0x50004].fill(0);
        assert_eq!(vm.step().unwrap(), StepOutcome::Retired);
        assert_eq!(
            &vm.platform().ram[0x50000..0x50004],
            &0xabcdef01u32.to_le_bytes()
        );
    }
}

#[test]
fn tlbi_targeting_evicts_stale_data_and_preserves_unrelated_entries() {
    for shift in [12, 14] {
        for (op, asid, va, evicts) in [
            (0xd508871f, 0, 0, true),
            (0xd508831f, 0, 0, true),
            (0xd5088722, 9, 1, true),
            (0xd5088322, 8, 1, false),
            (0xd5088722, 9, 2, false),
            (0xd5088362, 8, 1, true),
            (0xd5088742, 9, 0, true),
            (0xd5088342, 8, 0, false),
        ] {
            let (mut bus, mut s) = setup(shift, &[LDR, LDR, op, LDR, LDR]);
            put(&mut bus, 0x50000, 88);
            s.x[2] = (asid << 48) | (va << (shift - 12));
            let mut vm = start(TranslationMode::SoftTlb, bus, s);
            assert_eq!(vm.step().unwrap(), StepOutcome::Retired);
            put(vm.platform_mut(), LEAVES + 8, 0x50000 | PAGE | 2048);
            assert_eq!(vm.step().unwrap(), StepOutcome::Retired);
            assert_eq!(vm.state().x[0], 77);
            assert_eq!(vm.run(2).unwrap().retired, 2);
            assert_eq!(vm.state().x[0], if evicts { 88 } else { 77 });
            assert_eq!(vm.stats().tlb_invalidations > 0, evicts);
            vm.replace_state(vm.state().clone()).unwrap();
            assert_eq!(vm.step().unwrap(), StepOutcome::Retired);
            assert_eq!(vm.state().x[0], 88);
        }
    }
}

#[test]
fn cached_and_uncached_256_page_walk_with_cold_misses() {
    for shift in [12, 14] {
        let mut reference = None;
        for mode in MODES {
            // 256 loads, accumulate into X4, advance X1, reset X1, then repeat.
            let mut words = vec![];
            for _ in 0..256 {
                words.extend([LDR, 0x8b000084, 0x8b020021]);
            }
            words.extend([0xaa0203e1, 0x17fffcff]);
            let (mut bus, mut s) = setup(shift, &words);
            s.x[2] = 1 << shift;
            bus.ram.resize(0x40000 + (256 << shift), 0);
            for i in 0..256 {
                let base = 0x40000 + (i << shift);
                put(&mut bus, LEAVES + (i + 1) * 8, base as u64 | PAGE);
                put(&mut bus, base, i as u64 + 1);
            }
            let mut vm = start(mode, bus, s);
            let outcome = vm.run(words.len() as u64 * 128).unwrap();
            assert_eq!(vm.stats().exceptions, 0);
            assert_eq!(vm.state().x[4], 32896 * 128);
            if mode == TranslationMode::SoftTlb {
                let st = vm.stats();
                assert_eq!(st.data_refills, 256);
                assert_eq!(st.data_hits + st.data_refills, 256 * 128);
                let rate = st.data_hits as f64 / (256. * 128.);
                println!(
                    "{}K data hits={} refills={} rate={:.6}%",
                    1 << (shift - 10),
                    st.data_hits,
                    st.data_refills,
                    100. * rate
                );
                assert!(rate > 0.99);
                assert_eq!(reference, Some((vm.state().clone(), outcome)));
            } else {
                assert_eq!(vm.stats().walks, outcome.retired + 256 * 128);
                reference = Some((vm.state().clone(), outcome));
            }
        }
    }
}

#[test]
fn four_same_set_pages_survive_until_a_fifth_eviction() {
    // Two sets. The code page occupies an even set. Every data page is odd.
    let mut words = Vec::new();
    for rn in [1, 2, 3, 4, 1, 2, 3, 4, 5, 1] {
        words.push(0xf9400000 | (rn << 5));
    }
    let (mut bus, mut s) = setup(14, &words);
    for (reg, page) in s.x[1..=5].iter_mut().zip([1, 3, 5, 7, 9]) {
        *reg = (page as u64) << 14;
        put(&mut bus, LEAVES + page * 8, DATA | PAGE);
    }
    let cfg = Arm64ExecConfig {
        tlb_entries_per_vcpu: 8,
        ..default_macos_config()
    };
    let mut vm = Interpreter::new(cfg, TranslationMode::SoftTlb, bus, 0).unwrap();
    vm.replace_state(s).unwrap();
    assert_eq!(vm.run(8).unwrap().retired, 8);
    assert_eq!((vm.stats().data_refills, vm.stats().data_hits), (4, 4));
    assert_eq!(vm.run(2).unwrap().retired, 2);
    assert_eq!((vm.stats().data_refills, vm.stats().data_hits), (6, 4));
}

#[test]
fn asid_switch_reuses_global_code_but_not_private_data() {
    for mode in MODES {
        let (mut bus, mut s) = setup(12, &[LDR, 0xd5182002, LDR, 0xd5182003, LDR]);
        s.x[2] = (10 << 48) | 0x10000;
        s.x[3] = s.sys.ttbr0_el1;
        put(&mut bus, 0x10000, 0x14003);
        put(&mut bus, 0x14000, 0x18003);
        put(&mut bus, 0x18000, CODE as u64 | PAGE | 128);
        put(&mut bus, 0x18008, 0x50000 | PAGE | 2048);
        put(&mut bus, 0x50000, 91);
        let mut vm = start(mode, bus, s);
        assert_eq!(vm.run(1).unwrap().retired, 1);
        assert_eq!(vm.state().x[0], 77);
        assert_eq!(vm.run(2).unwrap().retired, 2);
        assert_eq!(vm.state().x[0], 91);
        assert_eq!(vm.run(2).unwrap().retired, 2);
        assert_eq!(vm.state().x[0], 77);
        if mode == TranslationMode::SoftTlb {
            assert_eq!(vm.stats().tlb_refills, 3);
            assert_eq!(vm.stats().data_hits, 1);
        }
    }
}

#[test]
fn level_zero_and_short_root_start_levels() {
    for mode in MODES {
        for shift in [12, 14] {
            for sz in [16, 39] {
                let (mut bus, mut s) = setup(shift, &[LDR]);
                s.sys.tcr_el1 = (s.sys.tcr_el1 & !63) | sz;
                if sz == 16 {
                    s.sys.ttbr0_el1 = 0x10000;
                    put(&mut bus, 0x10000, ROOT as u64 | 3);
                } else {
                    // 25 VA bits need a single L3 at 16K, or L2 and L3 at 4K.
                    s.sys.ttbr0_el1 = if shift == 14 { LEAVES as u64 } else { 0x8000 };
                }
                let mut vm = start(mode, bus, s);
                assert_eq!(vm.step().unwrap(), StepOutcome::Retired);
                assert_eq!(vm.state().x[0], 77);
            }
        }
    }
}

#[test]
fn cached_read_permission_does_not_grant_write_and_fault_suppresses_writeback() {
    for mode in MODES {
        let (mut bus, s) = setup(14, &[LDR, 0xf8008420]); // str x0,[x1],#8
        put(&mut bus, LEAVES + 8, DATA | PAGE | 128);
        let mut vm = start(mode, bus, s);
        assert_eq!(vm.step().unwrap(), StepOutcome::Retired);
        assert_eq!(vm.step().unwrap(), StepOutcome::Exception);
        assert_eq!(vm.state().sys.esr_el1 & 127, 79);
        assert_eq!(vm.state().sys.elr_el1, 4);
        assert_eq!(vm.state().x[1], 1 << 14);
        assert_eq!(
            vm.stats().data_hits,
            u64::from(mode == TranslationMode::SoftTlb)
        );
    }
}
