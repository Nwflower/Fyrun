use crate::common::Bus;
use vmm_arm64_exec::*;

fn vm(words: &[u32], s: CpuState) -> Interpreter<Bus> {
    let mut bus = Bus::new(4096);
    for (dest, word) in bus.ram.as_chunks_mut::<4>().0.iter_mut().zip(words) {
        dest.copy_from_slice(&word.to_le_bytes());
    }
    let mut vm =
        Interpreter::new(default_macos_config(), TranslationMode::Uncached, bus, 7).unwrap();
    vm.replace_state(s).unwrap();
    vm
}
fn run(words: &[u32], s: CpuState) -> CpuState {
    let mut m = vm(words, s);
    for word in words {
        assert_eq!(m.step().unwrap(), StepOutcome::Retired, "{word:#x}");
    }
    m.state().clone()
}

#[test]
fn sp_zr_and_word_zero_extension() {
    let mut s = CpuState {
        sp_el1: 0x800,
        ..Default::default()
    };
    s.x[0] = u64::MAX;
    let s = run(
        &[
            0x910043ff, // add sp, sp, #16
            0x910003e1, // mov x1, sp
            0x8b0103e2, // add x2, xzr, x1
            0xaa1f03ff, // mov xzr, xzr
            0x52800060, // mov w0, #3
            0x8b204be3, // add x3, sp, w0, uxtw #2
            0xf1000c1f, // cmp x0, #3
        ],
        s,
    );
    assert_eq!(s.sp_el1, 0x810);
    assert_eq!(&s.x[..4], &[3, 0x810, 0x810, 0x81c]);
    assert_eq!(s.pstate.nzcv, 6);
}

#[cfg(all(target_arch = "x86_64", any(windows, target_os = "linux")))]
fn check_native_word(word: u32, state: CpuState) -> CpuState {
    let jit = super::differential::plain(&[word], state, 1);
    assert_eq!(jit.stats().native_retired, 1);
    jit.state().clone()
}

#[cfg(all(target_arch = "x86_64", any(windows, target_os = "linux")))]
pub(super) fn integer_edges() -> impl Iterator<Item = CpuState> {
    [
        0,
        1,
        0x7fffffff,
        0x80000000,
        0xffffffff,
        1 << 63,
        (1 << 63) - 1,
        u64::MAX,
    ]
    .into_iter()
    .map(|input| {
        let mut s = CpuState {
            sp_el1: 0x800,
            ..Default::default()
        };
        s.x[0] = input;
        s.x[3] = u64::MAX;
        s
    })
}

#[test]
fn flags_overflow_borrow_and_carry() {
    #[cfg(all(target_arch = "x86_64", any(windows, target_os = "linux")))]
    for s in integer_edges() {
        for word in [
            0x31000401, 0xb1000401, 0xf1000401, 0x71000401, 0xea000001, 0x6a000001, 0xea200001,
        ] {
            check_native_word(word, s.clone());
        }
    }
    for (word, input, value, flags) in [
        (0x31000401, 0x7fffffff, 0x80000000, 9),
        (0xb1000401, u64::MAX, 0, 6),
        (0xf1000401, 0, u64::MAX, 8),
        (0x71000401, 0x80000000, 0x7fffffff, 3),
        (0xea000001, 1 << 63, 1 << 63, 8),
    ] {
        let mut s = CpuState::default();
        s.x[0] = input;
        let after = run(&[word], s);
        assert_eq!((after.x[1], after.pstate.nzcv), (value, flags));
    }
}

#[test]
fn every_condition_for_all_flag_combinations() {
    for flags in 0..16 {
        let [n, z, c, v] = [8, 4, 2, 1].map(|b| flags & b != 0);
        let expected = [
            z,
            !z,
            c,
            !c,
            n,
            !n,
            v,
            !v,
            c && !z,
            !c || z,
            n == v,
            n != v,
            !z && n == v,
            z || n != v,
            true,
            true,
        ];
        for (cond, taken) in expected.into_iter().enumerate() {
            let mut s = CpuState::default();
            s.pstate.nzcv = flags;
            let word = 0x54000040 | cond as u32;
            let expected = if taken { 8 } else { 4 };
            #[cfg(all(target_arch = "x86_64", any(windows, target_os = "linux")))]
            assert_eq!(check_native_word(word, s.clone()).pc, expected);
            assert_eq!(run(&[word], s).pc, expected);
        }
    }
}

#[test]
fn bitfield_extract_insert_signed_and_wrapping() {
    let mut s = CpuState::default();
    s.x[0] = 0x8000_0000_0000_00fb;
    s.x[3] = u64::MAX;
    let s = run(
        &[
            0xd3441c01, // ubfx x1, x0, #4, #4
            0x93401c02, // sxtb x2, w0
            0xb3781c03, // bfi x3, x0, #8, #8
            0xd37cec04, // lsl x4, x0, #4
            0x937ffc05, // asr x5, x0, #63
            0xd37ffc06, // lsr x6, x0, #63
        ],
        s,
    );
    assert_eq!(
        &s.x[1..7],
        &[15, (-5i64) as u64, !0x400, 0xfb0, u64::MAX, 1]
    );
}

#[test]
fn mov_wide_multiply_and_shifted_logic() {
    let s = run(
        &[
            0x92800000, 0x72800021, 0xd2800062, 0x9b027c43, 0x9b028c44, 0xaa2203e5, 0xca2203e6,
            0x8a420407,
        ],
        CpuState::default(),
    );
    assert_eq!(&s.x[..8], &[u64::MAX, 1, 3, 9, 0, !3, !3, 1]);
}

#[test]
fn neon_lane_arithmetic_logic_and_moves() {
    let mut s = CpuState::default();
    s.sys.cpacr_el1 = 3 << 20;
    s.x[0] = 0xffff_ffff;
    s.x[1] = 2;
    let s = run(
        &[
            0x4e040c00, 0x4e040c21, 0x4ea18402, 0x0e1c3c43, 0x6ea18444, 0x4e080c25, 0x4ee584a6,
            0x4e183cc7, 0x6e251cc8, 0x4ea51cc9, 0x4e251cca,
        ],
        s,
    );
    assert_eq!(s.x[3], 1);
    assert_eq!(s.v[4], u128::MAX);
    assert_eq!(s.x[7], 4);
    assert_eq!(s.v[8], 6 | (6 << 64));
    assert_eq!(s.v[9], s.v[8]);
    assert_eq!(s.v[10], 0);
}

#[test]
fn scalar_vector_and_pair_addressing() {
    let mut s = CpuState {
        sp_el1: 2048,
        ..Default::default()
    };
    s.sys.cpacr_el1 = 3 << 20;
    s.x[0] = 0x12345678abcdef99;
    s.x[1] = 11;
    // STP pre-index, byte/halfword/signed loads, then LDP post-index.
    let pair = [0xa9bf07e0, 0x394003e2, 0x794003e3, 0xb98003e4, 0xa8c11be5];
    let writeback = [0xf8010fe0, 0xf85f07e7]; // pre-increment, post-decrement
    #[cfg(all(target_arch = "x86_64", any(windows, target_os = "linux")))]
    {
        let mut native = s.clone();
        native.sys.cpacr_el1 = 0;
        native.sp_el1 = 6144;
        let words = [
            &[0xf94003ff][..],
            &pair,
            &[0x390003e2, 0x790003e3],
            &writeback,
        ]
        .concat();
        let jit = super::differential::plain(&words, native.clone(), 10);
        assert_eq!(jit.stats().fast_hits, 9);
        native.sp_el1 += 8;
        native.sys.sctlr_el1 = 8;
        let fault = super::differential::plain(&words, native, 1);
        assert_eq!(fault.state().sys.esr_el1 >> 26, 0x26);
    }
    s.v[0] = 0x1234567809876543_23456789abcdef01;
    let s = run(
        &[&pair[..], &[0x3d8007e0, 0x3dc007e1], &writeback].concat(),
        s,
    );
    assert_eq!(s.sp(), 2048);
    assert_eq!(s.x[2], 0x99);
    assert_eq!(s.x[3], 0xef99);
    assert_eq!(s.x[4], 0xffffffffabcdef99);
    assert_eq!(&s.x[5..8], &[s.x[0], 11, s.x[0]]);
    assert_eq!(s.v[1], s.v[0]);
}

#[test]
fn branch_link_return_adr_and_test_bits() {
    let mut s = CpuState::default();
    s.x[0] = 1 << 63;
    for word in [0x34000040, 0xb5000040, 0x36000040, 0xb7f80040] {
        assert_eq!(run(&[word], s.clone()).pc, 8);
        #[cfg(all(target_arch = "x86_64", any(windows, target_os = "linux")))]
        {
            let mut native = s.clone();
            native.x[30] = 16;
            assert_eq!(check_native_word(word, native).pc, 8);
        }
    }
    let mut m = vm(
        &[0x94000002, 0xd503207f, 0x10000041, 0x90000002, 0xd65f03c0],
        s,
    );
    assert_eq!(m.run(5).unwrap().reason, ExitReason::Wfi);
    assert_eq!(m.state().x[30], 4);
    assert_eq!((m.state().x[1], m.state().x[2]), (16, 0));
}

#[test]
fn undefined_is_delivered_and_unsupported_is_restartable() {
    for word in [0, 0xffff_ffff, 0x52c00000, 0x0bc00000, 0x12400000] {
        assert_eq!(decode(word), Err(DecodeFault::Undefined));
        let mut m = vm(&[word], CpuState::default());
        assert_eq!(m.step().unwrap(), StepOutcome::Exception);
        assert_eq!(m.state().sys.esr_el1, 1 << 25);
    }
    // SVE instruction (op0 = 0b0010) remains intentionally unimplemented as the restartable sentinel.
    let sve = 0x04a0_0000;
    assert_eq!(decode(sve), Err(DecodeFault::Unimplemented));
    let mut m = vm(&[sve], CpuState::default());
    assert_eq!(m.run(10).unwrap().reason, ExitReason::Unimplemented(sve));
    assert_eq!(m.state().pc, 0);
    assert_eq!(m.stats().retired, 0);
}

#[test]
fn injected_counter_svc_and_fp_access_trap() {
    let mut m = vm(&[0xd503201f, 0xd53be040, 0xd4000061], CpuState::default());
    assert_eq!(m.run(3).unwrap().retired, 2);
    assert_eq!(m.state().x[0], 7000001);
    assert_eq!(m.state().sys.elr_el1, 12);
    assert_eq!(m.state().sys.esr_el1, (0x15 << 26) | (1 << 25) | 3);
    let mut m = vm(&[0x4e040c00], CpuState::default());
    assert_eq!(m.step().unwrap(), StepOutcome::Exception);
    assert_eq!(m.state().sys.esr_el1 >> 26, 7);
}

#[test]
fn guest_abort_and_host_io_failure_are_distinct() {
    use vmm_contracts::{BusAccessResult, Gpa, VmmError};
    let mut s = CpuState::default();
    s.x[1] = 8192;
    let mut m = vm(&[0xf9400020], s);
    assert_eq!(m.step().unwrap(), StepOutcome::Exception);
    assert_eq!(m.state().sys.far_el1, 8192);
    assert_eq!(m.state().sys.esr_el1 & 63, 16);

    struct Failed;
    impl Platform for Failed {
        fn read(&mut self, _addr: Gpa, _data: &mut [u8]) -> Result<BusAccessResult, VmmError> {
            Err(VmmError::Device("bus offline".into()))
        }
        fn write(&mut self, _addr: Gpa, _data: &[u8]) -> Result<BusAccessResult, VmmError> {
            Ok(BusAccessResult::Fault)
        }
    }
    let mut m =
        Interpreter::new(default_macos_config(), TranslationMode::Uncached, Failed, 0).unwrap();
    assert_eq!(m.step(), Err(VmmError::Device("bus offline".into())));
    assert_eq!(m.stats(), ExecutionStats::default());
}

#[test]
fn el0_counter_trap_and_lower_el_svc_return() {
    let mut s = CpuState::default();
    s.pstate.el = 0;
    s.pstate.spsel = false;
    let mut m = vm(&[0xd53be040], s.clone());
    assert_eq!(m.step().unwrap(), StepOutcome::Exception);
    let iss = (3 << 20) | (2 << 17) | (3 << 14) | (14 << 10) | 1;
    assert_eq!(m.state().sys.esr_el1, (0x18 << 26) | (1 << 25) | iss);
    assert_eq!(m.state().pc, 0x400);
    s.sys.cntkctl_el1 = 2;
    let mut m = vm(&[0xd53be040, 0xd4000001], s.clone());
    m.platform_mut().ram[0x400..0x404].copy_from_slice(&0xd69f03e0u32.to_le_bytes());
    assert_eq!(m.run(3).unwrap().retired, 2);
    assert_eq!(m.state().x[0], 7000000);
    assert_eq!(m.state().pstate, s.pstate);
    assert_eq!(m.state().pc, 8);
}

#[test]
fn pstate_immediates_switch_stack_bank_and_mask_interrupts() {
    let s = CpuState {
        sp_el1: 128,
        sp_el0: 256,
        ..Default::default()
    };
    let s = run(
        &[
            0xd50040bf, // msr SPSel, #0
            0x910043ff, // add sp, sp, #16
            0xd50041bf, // msr SPSel, #1
            0xd5034fff, // msr DAIFClr, #15
            0xd50342df, // msr DAIFSet, #2
            0xd53b4220, // mrs x0, DAIF
        ],
        s,
    );
    assert_eq!((s.sp_el0, s.sp()), (272, 128));
    assert_eq!((s.x[0], s.pstate.daif), (128, 2));
}

#[test]
fn byte_halfword_and_signed_register_offsets() {
    let mut s = CpuState::default();
    s.x[0] = 0xface;
    s.x[1] = 512;
    s.x[2] = 0xffff_ffff;
    let s = run(
        &[
            0x381ff020, // sturb w0,[x1,#-1]
            0x3862c823, // ldrb w3,[x1,w2,sxtw]
            0x7822d820, // strh w0,[x1,w2,sxtw #1]
            0x785fe024, // ldurh w4,[x1,#-2]
        ],
        s,
    );
    assert_eq!((s.x[3], s.x[4]), (0xce, 0xface));
}

#[test]
fn el0_wfi_traps_at_wait_pc_unless_ntwi_allows_sleep() {
    let mut s = CpuState {
        pc: 4,
        pstate: Pstate {
            el: 0,
            spsel: false,
            nzcv: 9,
            daif: 5,
        },
        ..Default::default()
    };
    s.sys.vbar_el1 = 0x800;
    s.sys.sctlr_el1 = 1 << 18; // nTWE must not enable WFI.
    let code = [0xd503201f, 0xd503207f];
    let mut trapped = vm(&code, s.clone());
    assert_eq!(trapped.step().unwrap(), StepOutcome::Exception);
    let cpu = trapped.state();
    assert_eq!(cpu.sys.esr_el1, 0x07e0_0000);
    assert_eq!(cpu.sys.elr_el1, 4);
    assert_eq!(cpu.sys.spsr_el1, 0x9000_0140);
    assert_eq!((cpu.pstate.el, cpu.pstate.spsel, cpu.pc), (1, true, 0xc00));
    assert_eq!(
        (trapped.stats().retired, trapped.stats().exceptions),
        (0, 1)
    );

    s.sys.sctlr_el1 = 1 << 16;
    let mut allowed = vm(&code, s.clone());
    assert_eq!(allowed.step().unwrap(), StepOutcome::Exit(ExitReason::Wfi));
    s.pc += 4;
    assert_eq!(allowed.state(), &s);
    assert_eq!(
        (allowed.stats().retired, allowed.stats().exceptions),
        (1, 0)
    );
}
