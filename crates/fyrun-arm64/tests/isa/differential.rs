#![cfg(all(target_arch = "x86_64", any(windows, target_os = "linux")))]

use crate::common::{Bus, LeaseBus};
use fyrun_arm64::*;
use fyrun_jit::*;

fn code(bus: &mut Bus, index: usize, words: &[u32]) {
    for (slot, w) in bus.ram[index..]
        .as_chunks_mut::<4>()
        .0
        .iter_mut()
        .zip(words)
    {
        slot.copy_from_slice(&w.to_le_bytes());
    }
}

fn compare(bus: Bus, state: CpuState, budget: u64, arena: usize) -> Tier1JitEngine<LeaseBus> {
    let config = default_macos_config();
    let jbus = LeaseBus::from_bus(&bus);
    let mut vm = Interpreter::new(config, TranslationMode::SoftTlb, bus, 0).unwrap();
    let mut jit = Tier1JitEngine::with_arena(config, jbus, 0, arena).unwrap();
    vm.replace_state(state.clone()).unwrap();
    jit.replace_state(state).unwrap();
    let a = vm.run(budget).unwrap();
    let b = jit.run(budget).unwrap();
    assert_eq!(a, b);
    assert_eq!(vm.state(), jit.state());
    assert_eq!(vm.platform().uart, jit.platform().uart);
    assert!(vm.platform().ram == jit.platform().to_bytes());
    jit
}

pub(super) fn plain(words: &[u32], state: CpuState, budget: u64) -> Tier1JitEngine<LeaseBus> {
    let mut bus = Bus::new(8192);
    code(&mut bus, 0, words);
    compare(bus, state, budget, 65536)
}

#[test]
fn chained_budget() {
    for budget in [0, 1, 2, 3, 4, 5, 100001] {
        let jit = plain(
            &[0x91000400, 0x14000001, 0x17fffffe],
            CpuState::default(),
            budget,
        );
        assert_eq!(jit.stats().native_retired, budget);
        if budget == 100001 {
            assert!(jit.stats().chained_transitions > 0);
        }
    }
}

#[test]
fn native_flags_bitfields_sp_zr_and_shifts() {
    for s in super::decoder::integer_edges() {
        let words = [
            0x910043ff, 0x910003e1, 0x8b0103e2, 0xaa1f03ff, 0x8b204be3, 0xd3441c04, 0x93401c05,
            0xb3781c03, 0xd37cec06, 0x937ffc07, 0xd37ffc08, 0x13001c09, 0x33181c0a, 0x53041c0b,
            0x9280000c, 0x7280002d, 0xd280006e, 0x9b027c4f, 0x9b028c50, 0xaa2203f1, 0xca2203f2,
            0x8a420413, 0x8ae20414, 0xca820415, 0xaa020416, 0x9b020c17, 0x0b22c418,
        ];
        let n = words.len() as u64;
        assert_eq!(plain(&words, s, n).stats().native_retired, n);
    }
}

#[test]
fn branches_and_pc_relative_operands() {
    let mut s = CpuState::default();
    s.x[0] = 1 << 63;
    s.x[30] = 16;
    for word in [0xd63f03c0, 0xd61f03c0] {
        assert_eq!(plain(&[word], s.clone(), 1).stats().native_retired, 1);
    }
    let jit = plain(
        &[0x94000002, 0xd503207f, 0x10000041, 0xb0000002, 0xd65f03c0],
        s,
        5,
    );
    assert_eq!(jit.stats().native_retired, 4);
    assert_eq!(jit.state().x[2], 4096);
}

#[test]
fn conditional_select_extension_and_strict_exit() {
    for wide in [false, true] {
        for (op, other) in [
            (0, 3),
            (0x400, 4),
            (0x40000000, !3u64),
            (0x40000400, 3u64.wrapping_neg()),
        ] {
            let w = 0x1a820020 | op | ((wide as u32) << 31);
            for eq in [false, true] {
                let mut state = CpuState::default();
                state.pstate.nzcv = if eq { 4 } else { 0 };
                state.x[1] = 0x123456789;
                state.x[2] = 3;
                let mut jit = plain(&[w], state.clone(), 1);
                let expected = if eq { state.x[1] } else { other };
                assert_eq!(jit.state().pc, 4);
                assert_eq!(jit.stats().native_retired, 1);
                assert_eq!(
                    jit.state().x[0],
                    if wide {
                        expected
                    } else {
                        expected & 0xffffffff
                    }
                );
                jit.enable_conditional_select();
            }
        }
    }
}

#[test]
fn wfi_exception_pauth_and_eret() {
    for ntwi in [0, 1] {
        let mut s = CpuState::default();
        s.pstate.el = 0;
        s.pstate.spsel = false;
        s.sys.sctlr_el1 = ntwi << 16;
        let jit = plain(&[0xd503207f], s, 1);
        assert_eq!(jit.state().pc, if ntwi == 0 { 0x400 } else { 4 });
    }
    let mut bus = Bus::new(8192);
    code(
        &mut bus,
        0,
        &[0xd4000001, 0xd503233f, 0xd50323bf, 0xd503207f],
    );
    code(&mut bus, 0x200, &[0xd69f03e0]);
    assert_eq!(
        compare(bus, CpuState::default(), 5, 4096)
            .stats()
            .slow_steps,
        3
    );
}

#[test]
fn eviction_relinks_and_self_modifying_stores() {
    let mut bus = Bus::new(8192);
    let mut words = vec![0x91000400; 768];
    words.push(0x17fffd00);
    code(&mut bus, 0, &words);
    let jit = compare(bus, CpuState::default(), 4200, 4096);
    assert!(jit.stats().arena_resets > 4);
    // Read the code page into the TLB, then overwrite a compiled successor.
    let mut s = CpuState::default();
    s.x[1] = 12;
    s.x[0] = 0x91000442;
    let jit = plain(&[0xb9400023, 0xb9000020, 0xd503201f, 0xd503201f], s, 4);
    assert_eq!(jit.state().x[2], 1);
}

#[test]
fn core_lease_ram_is_live() {
    use fyrun_memory::GuestMemoryManager;
    use fyrun_types::{Gpa, GuestMemory, MemoryLayout};
    let mgr = GuestMemoryManager::new_ram(MemoryLayout::linux_default(), 8192).unwrap();
    let words = [0xf9400020u32, 0x91000400, 0xf9000020];
    mgr.write_gpa(
        Gpa(0),
        &words
            .into_iter()
            .flat_map(u32::to_le_bytes)
            .collect::<Vec<_>>(),
    )
    .unwrap();
    let ram = LeasedRam::new(&mgr, Gpa(0), 8192).unwrap();
    let mut jit = Tier1JitEngine::with_arena(default_macos_config(), ram, 0, 4096).unwrap();
    let mut s = CpuState::default();
    s.x[1] = 4096;
    jit.replace_state(s).unwrap();
    assert_eq!(jit.run(3).unwrap().retired, 3);
    assert_eq!(jit.stats().fast_hits, 1);
    let mut bytes = [0; 8];
    mgr.read_gpa(Gpa(4096), &mut bytes).unwrap();
    assert_eq!(u64::from_le_bytes(bytes), 1);
}

const DATA: usize = 0x40000;
const PAGE: u64 = 0x407;
const LDR: u32 = 0xf9400020;
const STR: u32 = 0xf9000020;
fn put(bus: &mut Bus, off: usize, n: u64) {
    bus.ram[off..off + 8].copy_from_slice(&n.to_le_bytes());
}
fn mapped(shift: u8, words: &[u32]) -> (Bus, CpuState) {
    let mut bus = Bus::new(0x60000);
    let mut s = CpuState::default();
    s.sys.sctlr_el1 = 1;
    s.sys.tcr_el1 = (2 << 32) | (2 << 30) | (25 << 16) | 25 | if shift == 14 { 2 << 14 } else { 0 };
    s.sys.ttbr0_el1 = (9 << 48) | 0x4000;
    s.sys.mair_el1 = 0xff00;
    s.x[1] = 1 << shift;
    put(&mut bus, 0x4000, 0x8003);
    put(&mut bus, 0x8000, 0xc003);
    put(&mut bus, 0xc000, 0x20000 | PAGE | 128);
    put(&mut bus, 0xc008, DATA as u64 | PAGE);
    put(&mut bus, DATA, 77);
    code(&mut bus, 0x20000, words);
    (bus, s)
}

#[test]
fn inline_tlb_hit_miss_and_invalidation() {
    for shift in [12, 14] {
        for (flush, changed) in [
            (0xd508871f, true), // TLBI VMALLE1
            (0xd5182002, true), // TTBR0 ASID switch
            (0xd5182043, true),
            (0xd5182043, false), // TCR
            (0xd518a204, true),
            (0xd518a204, false), // MAIR
            (0xd5181005, true),
            (0xd5181005, false), // SCTLR.WXN
        ] {
            let (bus, mut s) = mapped(shift, &[LDR, STR, flush, LDR, STR]);
            s.x[2] = s.sys.ttbr0_el1 ^ (1 << 48);
            let toggle = u64::from(changed);
            s.x[3] = s.sys.tcr_el1 ^ (toggle << 37);
            s.x[4] = s.sys.mair_el1 ^ toggle;
            s.x[5] = s.sys.sctlr_el1 ^ (toggle << 19);
            let stats = compare(bus, s, 5, 16384).stats();
            let expected = if changed { (2, 2) } else { (3, 1) };
            assert_eq!((stats.fast_hits, stats.fast_misses), expected);
        }
    }
    // One 16 KiB tag covers all four 4 KiB host pages.
    let (bus, s) = mapped(14, &[LDR, 0xf9580020]);
    assert_eq!(compare(bus, s, 2, 4096).stats().fast_hits, 1);
}

#[test]
fn device_mmio_and_read_only_permissions() {
    for shift in [12, 14] {
        let (mut bus, s) = mapped(shift, &[LDR, LDR, STR]);
        put(&mut bus, 0xc008, DATA as u64 | 0x403);
        assert_eq!(compare(bus, s, 3, 4096).stats().fast_hits, 0);
        let (mut bus, mut s) = mapped(shift, &[0xb9000020, 0xb9000020]);
        put(&mut bus, 0xc008, 0x09000403);
        s.x[0] = 65;
        let jit = compare(bus, s, 2, 4096);
        assert_eq!(jit.platform().uart, b"AA");
        assert_eq!(jit.stats().fast_hits, 0);
        let (mut bus, s) = mapped(shift, &[LDR, LDR, STR]);
        put(&mut bus, 0xc008, DATA as u64 | PAGE | 128);
        let jit = compare(bus, s, 3, 4096);
        assert_eq!(jit.stats().fast_hits, 1);
        assert_eq!(jit.state().sys.esr_el1 & 0xff, 79);
    }
}

#[test]
fn cross_page_load_store_and_second_page_abort() {
    for shift in [12, 14] {
        for second in [false, true] {
            let (mut bus, mut s) = mapped(shift, &[0xf9400023, 0xaa0203e1, STR, LDR]);
            let end = DATA + (1 << shift);
            s.x[0] = 0xabcdef7890123456;
            s.x[2] = (2 << shift) - 4;
            if second {
                put(&mut bus, 0xc010, 0x50000 | PAGE);
            }
            let jit = compare(bus, s, if second { 4 } else { 3 }, 4096);
            assert_eq!(jit.stats().fast_hits, 0);
            if second {
                assert_eq!(jit.state().x[0], 0xabcdef7890123456);
                assert_eq!(
                    jit.platform().to_bytes()[end - 4..end],
                    [0x56, 0x34, 0x12, 0x90]
                );
            } else {
                assert_eq!(jit.state().sys.far_el1, 2 << shift);
                assert_eq!(jit.platform().to_bytes()[end - 4..end], [0; 4]);
            }
        }
        let (bus, mut s) = mapped(shift, &[LDR, 0xaa0203e1, LDR]);
        s.sys.sctlr_el1 |= 2;
        s.x[2] = s.x[1] + 1;
        assert_eq!(compare(bus, s, 3, 4096).state().sys.esr_el1 & 63, 0x21);
    }
}

#[test]
fn upper_root_tagged_addresses_and_nonidentity_alias() {
    for shift in [12, 14] {
        let (mut bus, mut s) = mapped(26 - shift, &[LDR, STR, LDR]);
        s.sys.ttbr1_el1 = 0x10000;
        s.sys.tcr_el1 |= 1 << 38;
        if shift == 14 {
            s.sys.tcr_el1 ^= 3 << 30;
        }
        put(&mut bus, 0x10000, 0x14003);
        put(&mut bus, 0x14000, 0x18003);
        put(&mut bus, 0x18008, DATA as u64 | PAGE);
        s.x[1] = 0xabffff8000000000 + (1 << shift);
        let jit = compare(bus, s, 3, 4096);
        assert_eq!(jit.state().x[0], 77);
        assert_eq!(jit.stats().fast_hits, 2);
    }
}

#[test]
fn fetch_faults_do_not_retire_or_cross_a_page() {
    for shift in [12, 14] {
        let (mut bus, mut s) = mapped(shift, &[]);
        s.pc = (1 << shift) - 4;
        code(&mut bus, 0x20000 + s.pc as usize, &[0x91000400]);
        put(&mut bus, 0xc008, DATA as u64 | PAGE | (1 << 53));
        let jit = compare(bus, s, 2, 4096);
        assert_eq!(jit.stats().native_retired, 1);
        assert_eq!(jit.state().sys.elr_el1, 1 << shift);
        assert_eq!(jit.state().sys.esr_el1 >> 26, 0x21);
    }
}

#[test]
fn tlbi_observes_guest_rewritten_descriptor() {
    for shift in [12, 14] {
        // The guest writes page 1's descriptor through a mapping of its L3 table.
        let (mut bus, mut s) = mapped(shift, &[LDR, 0xf9000043, LDR, 0xd508871f, LDR, LDR]);
        put(&mut bus, 0xc010, 0xc000 | PAGE);
        put(&mut bus, 0x50000, 99);
        s.x[2] = (2 << shift) + 8;
        s.x[3] = 0x50000 | PAGE;
        let jit = compare(bus, s, 6, 16384);
        assert_eq!(jit.state().x[0], 99);
        assert_eq!(jit.stats().fast_hits, 2);
    }
}

#[test]
fn encoder_extended_registers_labels_and_bounds() {
    use emit_x64::{Alu, Cc, Encoder, Reg::*};
    let mut e = Encoder::default();
    e.push(R12);
    e.alu(Alu::Adc, R8, R9, true);
    e.alu(Alu::Sbb, Ax, Dx, false);
    e.mul(R11, true);
    e.call(R9);
    e.load(Ax, R12, 8, 2, true);
    e.pop(R12);
    // Here the encoder output itself is the contract, independent of JIT register allocation.
    assert_eq!(
        e.bytes,
        [
            0x41, 0x54, 0x4d, 0x11, 0xc8, 0x19, 0xd0, 0x49, 0xf7, 0xe3, 0x41, 0xff, 0xd1, 0x49,
            0x0f, 0xbf, 0x44, 0x24, 8, 0x41, 0x5c
        ]
    );
    let start = e.label();
    let at = e.jump(Some(Cc::Equal));
    assert!(e.patch(at, usize::MAX).is_err());
    e.patch(at, start).unwrap();
    let end = e.label();
    let offset = i32::from_le_bytes(e.bytes[end - 4..].try_into().unwrap());
    assert_eq!(end.checked_add_signed(offset as isize), Some(start));
}
