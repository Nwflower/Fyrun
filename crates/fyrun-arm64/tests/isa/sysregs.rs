//! Independent A64 opcodes, including both op0 spaces.
#![deny(unsafe_code)]
use crate::common::Bus;
use fyrun_arm64::*;

fn sys(read: bool, id: u32, rt: u32) -> u32 {
    0xd500_0000 | (u32::from(read) << 21) | (id << 5) | rt
}

fn vm(words: &[u32], user: bool, enables: u64) -> Interpreter<Bus> {
    let mut bus = Bus::new(0x9000);
    for (slot, word) in bus.ram.as_chunks_mut::<4>().0.iter_mut().zip(words) {
        slot.copy_from_slice(&word.to_le_bytes());
    }
    let mut cpu = CpuState::default();
    cpu.pstate.el = u8::from(!user);
    cpu.pstate.spsel = !user;
    cpu.sys.vbar_el1 = 0x8000;
    cpu.sys.far_el1 = 123;
    cpu.sys.cntkctl_el1 = enables;
    cpu.sp_el0 = 987;
    cpu.sp_el1 = 654;
    for (i, x) in cpu.x.iter_mut().enumerate() {
        *x = 0x4000 + 4 * i as u64;
    }
    let mut vm =
        Interpreter::new(default_macos_config(), TranslationMode::SoftTlb, bus, 1).unwrap();
    vm.replace_state(cpu).unwrap();
    vm
}

fn denied(read: bool, id: u32, rt: u32, enables: u64) {
    let word = sys(read, id, rt);
    let mut m = vm(&[0xd503201f, word], true, enables);
    let before = m.state().clone();
    assert_eq!(m.run(2).unwrap().retired, 1, "{word:x}");
    let s = m.state();
    let iss = ((id >> 14) << 20)
        | ((id & 7) << 17)
        | (((id >> 11) & 7) << 14)
        | (((id >> 7) & 15) << 10)
        | (rt << 5)
        | (((id >> 3) & 15) << 1)
        | u32::from(read);
    assert_eq!(s.sys.esr_el1, u64::from(0x6200_0000 | iss), "{word:x}");
    assert_eq!((s.pc, s.sys.elr_el1, s.sys.far_el1), (0x8400, 4, 123));
    assert_eq!(
        (s.pstate.el, s.pstate.spsel, s.sys.spsr_el1 & 31),
        (1, true, 0)
    );
    assert_eq!(s.x, before.x);
    assert_eq!(m.platform().clocks, 0);
}

#[test]
fn cycle_filter_masks_unavailable_exception_levels_and_reserved_bits() {
    let id = 0xdf7f;
    denied(false, id, 17, 3);
    denied(true, id, 31, 3);
    for profile in [Arm64CpuProfile::Default, Arm64CpuProfile::Vmapple] {
        for (input, expected) in [
            (0x4000, 0),
            (0x3fff_ffff, 0),
            (0x8000_0000, 0x8000_0000),
            (0x4000_0000, 0x4000_0000),
            (u64::MAX, 0xc000_0000),
        ] {
            let mut m =
                vm(&[sys(false, id, 0), sys(true, id, 1)], false, 0).with_cpu_profile(profile);
            let mut cpu = m.state().clone();
            cpu.x[0] = input;
            m.replace_state(cpu).unwrap();
            assert_eq!(m.run(2).unwrap().retired, 2);
            assert_eq!(m.state().x[1], expected);
        }
    }
}

#[test]
fn independent_debug_pairs() {
    let mut ids = Vec::new();
    for n in 0..6 {
        ids.extend([0x8004 + n * 8, 0x8005 + n * 8]);
        if n < 4 {
            ids.extend([0x8006 + n * 8, 0x8007 + n * 8]);
        }
    }
    let mut words = Vec::new();
    for (rt, &id) in ids.iter().enumerate() {
        words.push(sys(false, id, rt as u32));
        denied(false, id, 17, 3);
        denied(true, id, 31, 3);
    }
    for (rt, &id) in ids.iter().enumerate() {
        words.push(sys(true, id, 30 - rt as u32));
    }
    let mut m = vm(&words, false, 0);
    let original = m.state().x;
    assert_eq!(
        m.run(words.len() as u64).unwrap().retired,
        words.len() as u64
    );
    for (rt, &id) in ids.iter().enumerate() {
        assert_eq!(m.state().x[30 - rt], original[rt], "{id:x}");
    }
    let mut restored = m.state().clone();
    restored.pc = ids.len() as u64 * 4;
    m.replace_state(restored).unwrap();
    m.run(ids.len() as u64).unwrap();
    assert_eq!(&m.state().x[11..], &[0; 20]);
}

#[test]
fn enabled_debug_controls_require_valid_byte_selection() {
    for (id, valid, invalid) in [(0x802d, 0x1e7, 0x27), (0x801f, 0x1fff, 0xab)] {
        let write = sys(false, id, 1);
        let mut m = vm(&[write, sys(true, id, 2)], false, 0);
        let mut cpu = m.state().clone();
        cpu.x[1] = valid;
        m.replace_state(cpu.clone()).unwrap();
        assert_eq!(m.run(2).unwrap().retired, 2);
        assert_eq!(m.state().x[2], valid);
        cpu.x[1] = invalid;
        m.replace_state(cpu).unwrap();
        assert_eq!(m.run(1).unwrap().reason, ExitReason::Unimplemented(write));
    }
}

#[test]
fn unknown_kernel_registers_remain_diagnostic() {
    for id in [0xafff, 0xfffb, 0x8034, 0x8026] {
        for read in [true, false] {
            denied(read, id, 23, 3);
            let word = sys(read, id, 23);
            let mut m = vm(&[word], false, 0);
            assert_eq!(m.run(1).unwrap().reason, ExitReason::Unimplemented(word));
            assert_eq!(m.state().pc, 0);
        }
    }
    for id in [0xc080, 0xc100, 0xc600, 0x8012, 0x8032, 0x809c, 0x83f6] {
        denied(true, id, 3, 3);
        denied(false, id, 31, 3);
    }
}

#[test]
fn synchronized_counter_access_and_zero_register() {
    for (id, bit) in [(0xdf05, 1), (0xdf06, 2)] {
        for mask in 0..=3 {
            for user in [true, false] {
                if user && mask & bit == 0 {
                    denied(true, id, 31, mask);
                    denied(true, id, 1, mask);
                    continue;
                }
                let mut m = vm(&[sys(true, id, 31), sys(true, id, 2)], user, mask);
                assert_eq!(m.run(2).unwrap().retired, 2);
                assert_eq!(m.state().x[2], 1_000_001);
                assert_eq!(m.platform().clocks, 2);
                assert_eq!((m.state().sp_el0, m.state().sp_el1), (987, 654));
            }
        }
        denied(false, id, 31, 3);
        let mut m = vm(&[sys(false, id, 3)], false, 3);
        assert_eq!(m.step().unwrap(), StepOutcome::Exception);
        assert_eq!(m.platform().clocks, 0);
    }
}

#[test]
fn empty_debug_channel_and_no_software_events() {
    let mut words = vec![sys(false, 0xdce4, 0)];
    for id in [0x8032, 0x809c, 0x83c6, 0x83ce, 0x83f6, 0x9808, 0xdcf0] {
        words.extend([sys(false, id, 0), sys(true, id, 3)]);
    }
    let mut m = vm(&words, false, 0);
    assert_eq!(m.step().unwrap(), StepOutcome::Retired);
    for _ in 0..7 {
        assert_eq!(m.run(2).unwrap().retired, 2);
        assert_eq!(m.state().x[3], 0);
    }
    denied(false, 0xdce4, 2, 0);
    denied(false, 0x9808, 2, 0);
    assert_eq!(
        vm(&[sys(true, 0xdce4, 0)], false, 0).step().unwrap(),
        StepOutcome::Exception
    );
}

#[test]
fn range_and_outer_forms_evict_a_stale_non_global_mapping() {
    for (crm, ops) in [
        (1, &[0, 1, 2, 3, 5, 7][..]),
        (2, &[1, 3, 5, 7]),
        (5, &[1, 3, 5, 7]),
        (6, &[1, 3, 5, 7]),
    ] {
        for &op in ops {
            let rt = if op == 0 { 31 } else { 2 };
            let word = 0xd5088000 | (crm << 8) | (op << 5) | rt;
            let kind = match (crm, op) {
                (1, 1 | 5) => Invalidate::Va,
                (1, 2) => Invalidate::Asid,
                (1, 3 | 7) => Invalidate::AllAsidsVa,
                (2 | 5 | 6, 1 | 5) => Invalidate::VaRange,
                (2 | 5 | 6, 3 | 7) => Invalidate::AllAsidsVaRange,
                _ => Invalidate::All,
            };
            assert_eq!(
                decode(word),
                Ok(Instruction::Tlbi {
                    kind,
                    rt: rt as u8,
                    shareable: crm != 6
                })
            );
            let ldr = 0xf9400020;
            let mut m = vm(&[ldr, ldr, word, ldr], false, 0);
            let mut s = m.state().clone();
            s.sys.sctlr_el1 = 1;
            s.sys.tcr_el1 = 25;
            s.sys.ttbr0_el1 = 0x1000;
            s.sys.mair_el1 = 255;
            s.x[1] = 0x1000;
            s.x[2] = if crm == 1 { 1 } else { 1 << 46 };
            m.replace_state(s).unwrap();
            let ram = &mut m.platform_mut().ram;
            ram.copy_within(0..16, 0x4000);
            for (off, val) in [
                (0x1000, 0x2003u64),
                (0x2000, 0x3003),
                (0x3000, 0x4483),
                (0x3008, 0x5c03),
                (0x5000, 17),
                (0x6000, 99),
            ] {
                ram[off..off + 8].copy_from_slice(&val.to_le_bytes());
            }
            assert_eq!(m.step().unwrap(), StepOutcome::Retired);
            assert_eq!(m.state().x[0], 17);
            m.platform_mut().ram[0x3008..0x3010].copy_from_slice(&0x6c03u64.to_le_bytes());
            assert_eq!(m.step().unwrap(), StepOutcome::Retired);
            assert_eq!(m.state().x[0], 17);
            assert_eq!(m.run(2).unwrap().retired, 2);
            assert_eq!(m.state().x[0], 99, "{word:x}");
            assert!(m.stats().tlb_invalidations > 0);
        }
    }
    for word in [0xd5088100, 0xd508825f, 0xd508851f, 0xd50886df] {
        assert!(decode(word).is_err());
    }
}
