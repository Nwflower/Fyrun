//! Deterministic regression tests for ARM64 AdvSIMD / scalar FP instructions
//! uncovered while booting restored macOS 27.2.1 (26B131) via Ambrosia 0.1.5 + ReimsGraphics.
//! Runs cleanly with zero dependency on IPSW, DLL, or restored disk images.

use crate::common::{Bus, LeaseBus};
use vmm_arm64_exec::jit::Tier1JitEngine;
use vmm_arm64_exec::{
    CpuState, DecodeFault, ExitReason, Interpreter, TranslationMode, decode, default_macos_config,
};

fn step_pair(word: u32, init: impl FnOnce(&mut CpuState)) -> (ExitReason, u64, CpuState) {
    let mut bus = Bus::new(16384);
    bus.ram[..4].copy_from_slice(&word.to_le_bytes());
    let cfg = default_macos_config();
    let (Ok(mut jit), Ok(mut interp)) = (
        Tier1JitEngine::with_arena(cfg, LeaseBus::from_bus(&bus), 0, 1 << 20),
        Interpreter::new(cfg, TranslationMode::Uncached, bus, 0),
    ) else {
        panic!("engine init failed {word:#010x}");
    };
    let mut state = interp.state().clone();
    state.pc = 0;
    state.pstate.el = 0;
    state.pstate.spsel = false;
    state.sys.cpacr_el1 = 3 << 20;
    state.sys.vbar_el1 = 0x1000;
    init(&mut state);
    assert!(interp.replace_state(state.clone()).is_ok());
    assert!(jit.replace_state(state).is_ok());
    let (Ok(vm_exit), Ok(jit_exit)) = (interp.run(1), jit.run(1)) else {
        panic!("run failed {word:#010x}");
    };
    assert_eq!(vm_exit, jit_exit, "JIT exit {word:#010x}");
    assert_eq!(interp.state(), jit.state(), "JIT parity {word:#010x}");
    (vm_exit.reason, vm_exit.retired, interp.state().clone())
}

fn run_one(word: u32, init: impl FnOnce(&mut CpuState)) -> CpuState {
    let (reason, retired, st) = step_pair(word, init);
    assert_eq!((reason, retired), (ExitReason::Budget, 1), "{word:#010x}");
    st
}

fn run_v1(word: u32, fpcr: u32, v1: u128) -> CpuState {
    run_one(word, |s| {
        s.fpcr = fpcr;
        s.v[1] = v1;
    })
}

fn run_v12(word: u32, fpcr: u32, v1: u128, v2: u128) -> CpuState {
    run_one(word, |s| {
        s.fpcr = fpcr;
        s.v[1] = v1;
        s.v[2] = v2;
    })
}

fn assert_undef(word: u32) {
    assert_eq!(decode(word), Err(DecodeFault::Undefined), "{word:#010x}");
    let (_, ret, st) = step_pair(word, |_| {});
    assert_eq!((ret, st.sys.esr_el1, st.pc), (0, 0x0200_0000, 0x1400));
}

fn pack_f32(v: &[f32]) -> u128 {
    v.iter()
        .enumerate()
        .fold(0, |a, (i, x)| a | (u128::from(x.to_bits()) << (32 * i)))
}
fn unpack_f32(v: u128, i: usize) -> f32 {
    f32::from_bits((v >> (32 * i)) as u32)
}
fn pack_f64(v: &[f64]) -> u128 {
    v.iter()
        .enumerate()
        .fold(0, |a, (i, x)| a | (u128::from(x.to_bits()) << (64 * i)))
}
fn unpack_f64(v: u128, i: usize) -> f64 {
    f64::from_bits((v >> (64 * i)) as u64)
}

#[test]
fn j28_live_blocker_1_fmul_by_element_and_siblings() {
    // 0x0f809020 = fmul v0.2s, v1.2s, v0.s[0] (26B131 plutil)
    let st = run_one(0x0f80_9020, |s| {
        s.v[1] = pack_f32(&[3.0, -4.5, 99.0, 99.0]);
        s.v[0] = pack_f32(&[2.5, 10.0, 0.0, 0.0]);
    });
    assert_eq!(
        (
            unpack_f32(st.v[0], 0),
            unpack_f32(st.v[0], 1),
            st.v[0] >> 64
        ),
        (7.5, -11.25, 0)
    );
    let st = run_one(0x4fa2_9820, |s| {
        s.v[1] = pack_f32(&[1.0, 2.0, -3.0, 4.0]);
        s.v[2] = pack_f32(&[0.0, 0.0, 0.0, 0.5]);
    });
    assert_eq!(
        [0, 1, 2, 3].map(|i| unpack_f32(st.v[0], i)),
        [0.5, 1.0, -1.5, 2.0]
    );
    let st = run_v12(
        0x5fc2_9820,
        0,
        pack_f64(&[6.0, 99.0]),
        pack_f64(&[1.0, -0.25]),
    );
    assert_eq!((unpack_f64(st.v[0], 0), st.v[0] >> 64), (-1.5, 0));
    for (insn, v0, want) in [
        (0x0fa2_1020u32, [1.0, 2.0], [16.0, 22.0]), // fmla v0.2s, v1.2s, v2.s[1]
        (0x0fa2_5020, [10.0, 20.0], [-5.0, 0.0]),   // fmls v0.2s, v1.2s, v2.s[1]
    ] {
        let st = run_one(insn, |s| {
            s.v[0] = pack_f32(&v0);
            s.v[1] = pack_f32(&[3.0, 4.0]);
            s.v[2] = pack_f32(&[0.0, 5.0]);
        });
        assert_eq!([unpack_f32(st.v[0], 0), unpack_f32(st.v[0], 1)], want);
    }
    let st = run_v12(
        0x2fa2_9020,
        0,
        pack_f32(&[0.0, -0.0]),
        pack_f32(&[1.0, f32::INFINITY]),
    );
    assert_eq!(
        (unpack_f32(st.v[0], 0), unpack_f32(st.v[0], 1), st.fpsr & 1),
        (2.0, -2.0, 0)
    );
}

#[test]
fn j28_live_blocker_2_addhn_and_saturating_mul_family() {
    // 0x0e7e40e7 = addhn v7.4h, v7.4s, v30.4s (26B131 corecrypto FIPS POST)
    let st = run_one(0x0e7e_40e7, |s| {
        for (i, (&a, &b)) in [0x0001_8000u32, 0x0002_ffff, 0xffff_0000, 0x8000_0000]
            .iter()
            .zip(&[0x0001_8000u32, 0x0001_0001, 0x0002_0000, 0x8000_0000])
            .enumerate()
        {
            s.v[7] |= u128::from(a) << (32 * i);
            s.v[30] |= u128::from(b) << (32 * i);
        }
    });
    assert_eq!(
        (
            [0, 1, 2, 3].map(|i| ((st.v[7] >> (16 * i)) & 0xffff) as u16),
            st.v[7] >> 64
        ),
        ([3, 4, 1, 0], 0)
    );
    let st = run_one(0x6e62_4020, |s| {
        s.v[0] = 0xdead_beef_cafe_babe;
        s.v[1] = 0x0001_8000;
    });
    assert_eq!(
        (st.v[0] as u64, ((st.v[0] >> 64) & 0xffff) as u16),
        (0xdead_beef_cafe_babe, 2)
    );
    let st = run_one(0x4f72_d020, |s| {
        s.v[1] = 0x8000u128 | (0x4000u128 << 16);
        s.v[2] = 0x8000u128 << 48;
    });
    assert_eq!((st.v[0] as u16, (st.v[0] >> 16) as u16), (0x7fff, 0xc000));
    assert_ne!(st.fpsr & (1 << 27), 0);
    let st = run_one(0x6e42_8420, |s| {
        s.v[0] = 100;
        s.v[1] = 0x4000;
        s.v[2] = 0x4000;
    });
    assert_eq!(st.v[0] as u16, 100 + 0x2000);
}

#[test]
fn j28_live_blocker_3_scalar_fixed_point_fcvtzu_and_fp16_helpers() {
    // 0x1e19c008 = fcvtzu w8, s0, #16 (26B131 userspace), fcvtzs, scvtf, fmov .d[1], fjcvtzs, fcvt, frint32z
    let st = run_one(0x1e19_c008, |s| s.v[0] = pack_f32(&[1.5]));
    assert_eq!(st.x[8], 0x0001_8000);
    let st = run_one(0x9e58_8008, |s| s.v[0] = pack_f64(&[-2.25]));
    assert_eq!(st.x[8] as i64, -(2i64 << 32) - (1i64 << 30));
    let st = run_one(0x1e02_c100, |s| s.x[8] = (-0x0002_8000i32) as u32 as u64);
    assert_eq!(unpack_f32(st.v[0], 0), -2.5);
    let hi = 0x1122_3344_5566_7788u128;
    assert_eq!(
        run_v1(0x9eae_0020, 0, (hi << 64) | 0x99aa_bbcc).x[0],
        hi as u64
    );
    let st = run_one(0x9eaf_0020, |s| {
        s.v[0] = 0xaaaa_bbbb_cccc_dddd;
        s.x[1] = 0x1234_5678_9abc_def0;
    });
    assert_eq!(
        st.v[0],
        (0x1234_5678_9abc_def0u128 << 64) | 0xaaaa_bbbb_cccc_dddd
    );
    let st = run_v1(0x1e7e_0020, 0, pack_f64(&[-42.0]));
    assert_eq!((st.x[0] as u32, st.pstate.nzcv), ((-42i32) as u32, 4));
    assert_eq!(run_v1(0x1e23_c020, 0, pack_f32(&[1.5])).v[0] as u16, 0x3e00);
    assert_eq!(unpack_f32(run_v1(0x1ee2_4020, 0, 0x3e00).v[0], 0), 1.5);
    let st = run_v1(0x1e28_4020, 0, pack_f32(&[1e20]));
    assert_eq!((unpack_f32(st.v[0], 0), st.fpsr & 1), (-2147483648.0, 1));
}

#[test]
fn j28_advsimd_pairwise_recip_rounding_and_int_ext_ops() {
    let st = run_v12(
        0x2e22_d420,
        0,
        pack_f32(&[1.5, 2.5]),
        pack_f32(&[-4.0, 10.0]),
    );
    assert_eq!([unpack_f32(st.v[0], 0), unpack_f32(st.v[0], 1)], [4.0, 6.0]);
    let st = run_v1(0x6e30_f820, 0, pack_f32(&[-5.0, 3.25, 1.0, -0.5]));
    assert_eq!(unpack_f32(st.v[0], 0), 3.25);
    let st = run_v1(0x5ea1_d820, 0, pack_f32(&[4.0]));
    assert_eq!((st.v[0] as u32, st.fpsr), (0x3e7f_8000, 0));
    let st = run_v12(0x5e22_fc20, 0, pack_f32(&[4.0]), pack_f32(&[0.25]));
    assert_eq!(unpack_f32(st.v[0], 0), 1.0);
    let st = run_v1(
        0x4ea0_b820,
        0,
        u128::from((-123i32) as u32) | (45u128 << 32),
    );
    assert_eq!((st.v[0] as u32, (st.v[0] >> 32) as u32), (123, 45));
    assert_eq!(run_v1(0x6ea0_4820, 0, 0x0010_0000).v[0] as u32, 11);
    assert_eq!(run_v1(0x6e60_5820, 0, 0x81).v[0] as u8, 0x81);
    let st = run_one(0x0e02_1020, |s| {
        s.v[0] = 0x7766_5544_3322_1100;
        s.v[1] = 0x0f0e_0d0c_0b0a_0908_0706_0504_0302_0100;
        s.v[2] = 0x0000_0000_0000_ff05;
    });
    assert_eq!(st.v[0] as u16, 0x1105);
}

#[test]
fn j28_live_blocker_4_fabd_and_frecpx() {
    // 0x7ee8d421 = fabd d1, d1, d8 (PID 103+), vector fabd, frecpx
    let st = run_one(0x7ee8_d421, |s| {
        s.v[1] = pack_f64(&[2.5, 99.0]);
        s.v[8] = pack_f64(&[7.75, 0.0]);
    });
    assert_eq!((unpack_f64(st.v[1], 0), st.v[1] >> 64), (5.25, 0));
    let st = run_v12(
        0x6ea2_d420,
        0,
        pack_f32(&[1.0, -3.5, 0.0, -0.0]),
        pack_f32(&[4.0, 2.5, -0.0, 0.0]),
    );
    assert_eq!(
        [0, 1, 2, 3].map(|i| unpack_f32(st.v[0], i)),
        [3.0, 6.0, 0.0, 0.0]
    );
    assert_eq!((st.v[0] >> 96) as u32 & 0x8000_0000, 0);
    let st = run_v1(0x5ee1_f820, 0, pack_f64(&[1.0]));
    assert_eq!(unpack_f64(st.v[0], 0), 2.0);
    let st = run_v1(0x5ee1_f820, 0, pack_f64(&[-0.0]));
    assert_eq!(st.v[0] as u64, 0xffe0_0000_0000_0000);
}

#[test]
fn j28_r2_b1_sqdmlal_sqdmlsl_intermediate_sat_and_qc() {
    const QC: u32 = 1 << 27;
    // B1: (-32768 * -32768) * 2 = 2^31 saturates to i32::MAX (QC=1) before acc add/sub.
    for (insn, acc, v2_shift, expect) in [
        (0x0e62_9020u32, (-1i32) as u32, 0u32, 2147483646u32), // sqdmlal v0.4s
        (0x0e62_b020, 1u32, 0, (-2147483646i32) as u32),       // sqdmlsl v0.4s
        (0x5e62_9020, (-1i32) as u32, 0, 2147483646u32),       // sqdmlal s0 (scalar)
        (0x5e62_b020, 1u32, 0, (-2147483646i32) as u32),       // sqdmlsl s0 (scalar)
        (0x0f72_3020, (-1i32) as u32, 48, 2147483646u32),      // sqdmlal v0.4s, v2.h[3]
        (0x5f72_7020, 1u32, 48, (-2147483646i32) as u32),      // sqdmlsl s0, v2.h[3]
        (0x0e62_d020, 0, 0, i32::MAX as u32),                  // sqdmull v0.4s
    ] {
        let st = run_one(insn, |s| {
            s.v[0] = u128::from(acc);
            s.v[1] = 0x8000;
            s.v[2] = 0x8000u128 << v2_shift;
        });
        assert_eq!((st.v[0] as u32, st.fpsr & QC), (expect, QC), "{insn:#010x}");
    }
}

#[test]
fn j28_r2_b2_frecpe_frsqrte_arch_tables() {
    for (insn, fpcr, v1, want, fpsr) in [
        (
            0x7ee1_d820u32,
            0u32,
            pack_f64(&[1.0]),
            0x3fef_f000_0000_0000u64,
            0u32,
        ),
        (0x7ee1_d820, 0, pack_f64(&[2.0]), 0x3fe6_9000_0000_0000, 0),
        (
            0x7ee1_d820,
            0,
            pack_f64(&[-0.0]),
            f64::NEG_INFINITY.to_bits(),
            2,
        ),
        (0x7ee1_d820, 0, pack_f64(&[-1.0]), 0x7ff8_0000_0000_0000, 1),
        (0x5ea1_d820, 0, 0x7f00_0000, 0x003f_e000, 0),
        (0x5ea1_d820, 1 << 24, 0x7f00_0000, 0, 8),
        (
            0x5ea1_d820,
            0,
            0x0010_0000,
            u64::from(f32::INFINITY.to_bits()),
            4 | 16,
        ),
        (0x5ef9_d820, 0, 0x4400, 0x33fc, 0),
        (0x7ef9_d820, 0, 0x3c00, 0x3bfc, 0),
    ] {
        let st = run_v1(insn, fpcr, v1);
        assert_eq!((st.v[0] as u64, st.fpsr), (want, fpsr), "{insn:#010x}");
    }
}

#[test]
fn j28_r2_b3_fjcvtzs_flags_and_fz() {
    const IOC: u32 = 1;
    const IXC: u32 = 16;
    const IDC: u32 = 128;
    for (fpcr, bits, want_x0, want_fpsr, want_nzcv) in [
        (0u32, 2147483648.0f64.to_bits(), 0x8000_0000u64, IOC, 0u8),
        (0, 4294967296.0f64.to_bits(), 0, IOC, 0),
        (0, (-2147483649.0f64).to_bits(), 0x7fff_ffff, IOC, 0),
        (1 << 24, 1u64, 0, IDC, 0),
        (0, (-0.0f64).to_bits(), 0, 0, 0),
        (0, 0.0f64.to_bits(), 0, 0, 4),
        (0, (-2147483648.0f64).to_bits(), 0x8000_0000, 0, 4),
        (0, 42.5f64.to_bits(), 42, IXC, 0),
    ] {
        let st = run_v1(0x1e7e_0020, fpcr, u128::from(bits));
        assert_eq!(
            (st.x[0], st.fpsr, st.pstate.nzcv),
            (want_x0, want_fpsr, want_nzcv)
        );
    }
}

#[test]
fn j28_r2_b4_fp16_indexed_and_fixed_point() {
    let st = run_v12(0x4f32_9820, 0, 0x3e00 | (0x4200 << 16), 0x4000 << 112);
    assert_eq!((st.v[0] as u16, (st.v[0] >> 16) as u16), (0x4200, 0x4600));
    assert_eq!(run_v12(0x5f12_9820, 0, 0x4200, 0x3800 << 80).v[0], 0x3e00);
    let st = run_one(0x5f22_5020, |s| {
        s.v[0] = 0x4900;
        s.v[1] = 0x4200;
        s.v[2] = 0x4000 << 32;
    });
    assert_eq!(st.v[0], 0x4400);
    assert_eq!(run_v1(0x1ed9_fc20, 0, 0x3e00).x[0], 3);
    let st = run_v1(0x1ed9_fc20, 0, 0x7c00);
    assert_eq!((st.x[0], st.fpsr), (u64::from(u32::MAX), 1));
    assert_eq!(
        run_one(0x1ec2_f820, |s| s.x[1] = (-6i32) as u32 as u64).v[0],
        0xbe00
    );
}

#[test]
fn j28_r2_b5_b6_reserved_traps_and_fp16_fz_ahp() {
    // B5 + R2-02: Reserved scalar shifts & scalar narrow encodings must raise Undefined (ESR=0x02000000)
    for word in [
        0x5f3f_1420u32,
        0x5f3f_3420,
        0x5f1f_0420,
        0x5ea2_5420,
        0x5e22_4420,
        0x3e61_6820,
        0x5e61_6820,
        0x4f72_9820,
        0x5f3f_5420,
        0x5f1f_5420,
        0x5f0f_5420,
        0x5f3f_8420,
        0x5f3f_8c20,
        0x5f3f_4420,
        0x5e61_7820,
        0x7ea1_6820,
        0x5ea1_6820,
    ] {
        assert_undef(word);
    }
    // B6: FCVT S<-H, FCVTL .4s<-.4h, FCVTN .4h<-.4s ignore FPCR.FZ for FP16; AHP supports exp=31
    for insn in [0x1ee2_4020u32, 0x0e21_7820] {
        let st = run_v1(insn, 1 << 24, 0x0001);
        assert_eq!((st.v[0] as u32, st.fpsr), (0x3380_0000, 0));
    }
    let st = run_v1(0x0e21_6820, 1 << 24, 0x3380_0000);
    assert_eq!((st.v[0] as u16, st.fpsr), (0x0001, 0));
    const AHP: u32 = 1 << 26;
    let st = run_v1(0x1ee2_4020, AHP, 0x7fff);
    assert_eq!((unpack_f32(st.v[0], 0), st.fpsr), (131008.0, 0));
    let st = run_v1(0x1e23_c020, AHP, pack_f32(&[131072.0]));
    assert_eq!((st.v[0] as u16, st.fpsr), (0x7fff, 1));
    let st = run_v1(0x1e23_c020, AHP, pack_f32(&[f32::NAN]));
    assert_eq!((st.v[0] as u16, st.fpsr), (0x0000, 1));
}

#[test]
fn j28_r3_sqshrun_fz16_ahp_neg_nan_and_nan_sign() {
    // R2-01: All 336/336 SQSHRUN/SQRSHRUN encodings decode + execute signed->unsigned saturation & QC
    let mut decoded = 0u32;
    for (sc, q) in [(0u32, 0u32), (0, 1), (1, 1)] {
        for opc in [0x10u32, 0x11] {
            for imm7 in 8u32..64 {
                let w = 0x2f00_0420 | (q << 30) | (sc << 28) | (imm7 << 16) | (opc << 11);
                assert!(decode(w).is_ok(), "SQSHRUN/SQRSHRUN {w:#010x} failed");
                decoded += 1;
            }
        }
    }
    assert_eq!(decoded, 336);
    const QC: u32 = 1 << 27;
    for (insn, v1, shift, mask, want, qc) in [
        (
            0x7f3f_8420u32,
            (-10i64) as u64 as u128,
            0u32,
            u32::MAX as u128,
            0u128,
            QC,
        ),
        (0x7f3f_8c20, 11, 0, u32::MAX as u128, 6, 0),
        (
            0x2f3f_8420,
            0x0000_0003_0000_0000,
            0,
            u32::MAX as u128,
            u32::MAX as u128,
            QC,
        ),
        (0x2f08_8420, 0xff00, 0, 0xff, 0, QC),
        (0x6f08_8c20, 0x7f80, 64, 0xff, 128, 0),
    ] {
        let st = run_v1(insn, 0, v1);
        assert_eq!(
            ((st.v[0] >> shift) & mask, st.fpsr & QC),
            (want, qc),
            "{insn:#010x}"
        );
    }
    let st = run_one(0x6f3f_8c20, |s| {
        s.v[0] = 0x1122_3344_5566_7788;
        s.v[1] = 7;
    });
    assert_eq!(
        (st.v[0] as u64, (st.v[0] >> 64) as u32),
        (0x1122_3344_5566_7788, 4)
    );
    // R2-03: FPCR.FZ16 (0x00080000) flushes F16 denormals WITHOUT setting FPSR.IDC
    for (insn, v1, v2, want_fpsr) in [
        (0x5ef9_d820u32, 0x0001u128, 0u128, 0x02u32),
        (0x7ef9_d820, 0x8001, 0, 0x02),
        (0x1ed9_fc20, 0x0001, 0, 0x00),
        (0x4f32_9820, 0x0001, 0x3c00u128 << (16 * 7), 0x00),
    ] {
        assert_eq!(run_v12(insn, 0x0008_0000, v1, v2).fpsr, want_fpsr);
    }
    // R2-04: FPCR.AHP negative NaN preserves source sign before DN=1 canonicalization
    for (insn, fpcr, src) in [
        (0x1e23_c020u32, 0x0400_0000u32, 0xffc1_2345u128),
        (0x1e63_c020, 0x0600_0000, 0xfff0_0000_0000_0001),
        (0x0e21_6820, 0x0400_0000, 0xffc1_2345),
    ] {
        let st = run_v1(insn, fpcr, src);
        assert_eq!((st.v[0] as u16, st.fpsr), (0x8000, 1));
    }
    // R2-05: FRECPS/FRSQRTS negate op1 before NaN propagation; FABD clears NaN sign
    for (insn, op1, want) in [
        (0x5e22_fc20u32, 0x7fc1_2345u32, 0xffc1_2345u32),
        (0x5ea2_fc20, 0x7fc1_2345, 0xffc1_2345),
        (0x7ea2_d420, 0xffc1_2345, 0x7fc1_2345),
    ] {
        assert_eq!(
            run_v12(insn, 0, u128::from(op1), pack_f32(&[1.0])).v[0] as u32,
            want
        );
    }
}
