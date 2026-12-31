//! ARMv8.2-A `FEAT_FP16` AdvSIMD decoder, execution helpers, and shared `FPToFixed` inf/NaN guard.
use super::fp_ext::{fp_add, fp_fma, fp_mul, fp_sub, pack_lanes};
use super::fp_ext_decode::{FpCmpCond, FpExtOp};
use super::softfloat::{DZC, Finite, Format, IOC};
use crate::DecodeFault;
use crate::decode::{ones, sign};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Fp16Op {
    Add,
    Sub,
    Mul,
    Div,
    Fma { sub: bool },
    Abs,
    Neg,
    Sqrt,
    FromInt { unsigned: bool, scalar: bool },
    FmovImm(u8),
}

fn sat_inf_int(neg: bool, int_bits: u8, unsigned: bool) -> u64 {
    match (unsigned, neg) {
        (true, true) => 0,
        (true, false) => ones(int_bits),
        (false, true) => 1u64 << (int_bits - 1),
        (false, false) => (1u64 << (int_bits - 1)) - 1,
    }
}

/// Bit-exact `FPToFixed` (fbits = 0) for F16/F32/F64, guarding FP16 `+/-Inf` (`top == 16 <= 63`).
pub(crate) fn fp_to_int(
    f: Format,
    x: u64,
    int_bits: u8,
    unsigned: bool,
    mode: u8,
    flags: &mut u32,
) -> u64 {
    if f.nan(x) {
        *flags |= IOC;
        0
    } else if (x & !f.sign) == f.inf {
        *flags |= IOC;
        sat_inf_int((x & f.sign) != 0, int_bits, unsigned)
    } else {
        f.unpack(x).integer(int_bits, unsigned, mode, flags) & ones(int_bits)
    }
}

/// Bit-exact `FPToFixed` (fbits >= 1, RZ) for F16/F32/F64.
pub(super) fn fp_to_fixed(
    f: Format,
    x: u64,
    int_bits: u8,
    unsigned: bool,
    fbits: u8,
    flags: &mut u32,
) -> u64 {
    if f.nan(x) || (x & !f.sign) == f.inf {
        return fp_to_int(f, x, int_bits, unsigned, 3, flags);
    }
    if (x & !f.sign) == 0 {
        return 0;
    }
    let mut uval = f.unpack(x);
    uval.exp += i32::from(fbits);
    uval.integer(int_bits, unsigned, 3, flags) & ones(int_bits)
}

fn expand_fp16_imm(imm: u8) -> u64 {
    let s = u64::from(imm >> 7) << 15;
    let exp = (if imm & 64 == 0 { 16u64 } else { 12u64 }) + u64::from((imm >> 4) & 3);
    s | (exp << 10) | (u64::from(imm & 15) << 6)
}

fn fp_div(f: Format, x: u64, y: u64, flags: &mut u32) -> u64 {
    if let Some(n) = f.propagate(&[x, y], flags) {
        return n;
    }
    let (ax, ay, s) = (x & !f.sign, y & !f.sign, (x ^ y) & f.sign);
    match (ax == 0, ay == 0, ax == f.inf, ay == f.inf) {
        (true, true, _, _) | (_, _, true, true) => f.invalid(flags),
        (_, _, true, _) => s | f.inf,
        (_, true, _, _) => {
            *flags |= DZC;
            s | f.inf
        }
        (true, _, _, _) | (_, _, _, true) => s,
        _ => f.pack(f.unpack(x).div(f.unpack(y)), flags),
    }
}

fn ext(min: bool, number: bool, pairwise: bool, across: bool, scalar: bool) -> FpExtOp {
    FpExtOp::Extremum {
        min,
        number,
        pairwise,
        across,
        scalar,
    }
}

fn cmp(cond: FpCmpCond, abs: bool, zero: bool, scalar: bool) -> FpExtOp {
    FpExtOp::Compare {
        cond,
        abs,
        zero,
        scalar,
    }
}

fn decode_three_same_fp16(w: u32) -> Result<Option<FpExtOp>, DecodeFault> {
    use FpCmpCond::*;
    use FpExtOp::*;
    let scalar = match (w & 0x9f60_c400, w & 0xdf60_c400, w & 0xff60_c400) {
        (0x0e40_0400, _, _) => false,
        (_, 0x5e40_0400, _) => true,
        (_, _, 0x3e40_0400) => return Err(DecodeFault::Undefined),
        _ => return Ok(None),
    };
    let (u, a, opc) = (w & (1 << 29) != 0, w & (1 << 23) != 0, (w >> 11) & 7);
    let op = match (scalar, u, a, opc) {
        (false, false, _, 0) => ext(a, true, false, false, false),
        (false, false, _, 1) => Fp16(Fp16Op::Fma { sub: a }),
        (false, false, false, 2) => Fp16(Fp16Op::Add),
        (false, false, true, 2) => Fp16(Fp16Op::Sub),
        (_, false, false, 3) => MulX { scalar },
        (_, false, false, 4) => cmp(Eq, false, false, scalar),
        (false, false, _, 6) => ext(a, false, false, false, false),
        (_, false, _, 7) => RecipStep { sqrt: a, scalar },
        (false, true, _, 0) => ext(a, true, true, false, false),
        (false, true, false, 2) => Addp { scalar: false },
        (_, true, true, 2) => Abd { scalar },
        (false, true, false, 3) => Fp16(Fp16Op::Mul),
        (_, true, _, 4) => cmp(if a { Gt } else { Ge }, false, false, scalar),
        (_, true, _, 5) => cmp(if a { Gt } else { Ge }, true, false, scalar),
        (false, true, _, 6) => ext(a, false, true, false, false),
        (false, true, false, 7) => Fp16(Fp16Op::Div),
        _ => return Err(DecodeFault::Undefined),
    };
    Ok(Some(op))
}

fn decode_two_reg_misc_fp16(w: u32) -> Result<Option<FpExtOp>, DecodeFault> {
    use FpCmpCond::*;
    use FpExtOp::*;
    if w & 0x8f7e_0c00 != 0x0e78_0800 {
        return Ok(None);
    }
    let scalar = w & (1 << 28) != 0;
    if scalar && w & (1 << 30) == 0 {
        return Err(DecodeFault::Undefined);
    }
    let (u, a, opc) = (w & (1 << 29) != 0, w & (1 << 23) != 0, (w >> 12) & 0x1f);
    let cvt = |mode| CvtInt {
        unsigned: u,
        mode,
        scalar,
    };
    let op = match (scalar, u, a, opc) {
        (_, false, true, 0b01100) => cmp(Gt, false, true, scalar),
        (_, true, true, 0b01100) => cmp(Ge, false, true, scalar),
        (_, false, true, 0b01101) => cmp(Eq, false, true, scalar),
        (_, true, true, 0b01101) => cmp(Le, false, true, scalar),
        (_, false, true, 0b01110) => cmp(Lt, false, true, scalar),
        (false, false, true, 0b01111) => Fp16(Fp16Op::Abs),
        (false, true, true, 0b01111) => Fp16(Fp16Op::Neg),
        (false, false, false, 0b11000) => Round { mode: 0 },
        (false, false, true, 0b11000) => Round { mode: 1 },
        (false, false, false, 0b11001) => Round { mode: 2 },
        (false, false, true, 0b11001) => Round { mode: 3 },
        (false, true, false, 0b11000) => Round { mode: 4 },
        (false, true, false, 0b11001) => Round { mode: 6 },
        (false, true, true, 0b11001) => Round { mode: 7 },
        (_, _, _, 0b11010) => cvt(u8::from(a)),
        (_, _, _, 0b11011) => cvt(2 + u8::from(a)),
        (_, _, false, 0b11100) => cvt(4),
        (_, _, false, 0b11101) => Fp16(Fp16Op::FromInt {
            unsigned: u,
            scalar,
        }),
        (_, _, true, 0b11101) => RecipEst { sqrt: u, scalar },
        (true, false, true, 0b11111) => RecipExp,
        (false, true, true, 0b11111) => Fp16(Fp16Op::Sqrt),
        _ => return Err(DecodeFault::Undefined),
    };
    Ok(Some(op))
}

pub(super) fn decode_fp16_ext(w: u32) -> Result<Option<(FpExtOp, u8, u8)>, DecodeFault> {
    use FpExtOp::*;
    let rm = (w >> 16) as u8 & 31;
    if w & 0xbff8_fc00 == 0x0f00_fc00 {
        let imm8 = ((((w >> 16) & 7) << 5) | ((w >> 5) & 31)) as u8;
        return Ok(Some((Fp16(Fp16Op::FmovImm(imm8)), 16, 0)));
    }
    if let Some(op) = decode_three_same_fp16(w)? {
        return Ok(Some((op, 16, rm)));
    }
    if let Some(op) = decode_two_reg_misc_fp16(w)? {
        return Ok(Some((op, 16, rm)));
    }
    let op = match w & 0xbfff_fc00 {
        0x0e30_f800 => Some(ext(false, false, false, true, false)),
        0x0eb0_f800 => Some(ext(true, false, false, true, false)),
        0x0e30_c800 => Some(ext(false, true, false, true, false)),
        0x0eb0_c800 => Some(ext(true, true, false, true, false)),
        _ => match w & 0xffff_fc00 {
            0x5e30_d800 => Some(Addp { scalar: true }),
            0x5e30_f800 => Some(ext(false, false, true, false, true)),
            0x5eb0_f800 => Some(ext(true, false, true, false, true)),
            0x5e30_c800 => Some(ext(false, true, true, false, true)),
            0x5eb0_c800 => Some(ext(true, true, true, false, true)),
            _ => None,
        },
    };
    Ok(op.map(|o| (o, 16, 0)))
}

pub(super) fn exec_fp16_op(
    (d, a, b): (u128, u128, u128),
    f: Format,
    q: bool,
    op: Fp16Op,
    flags: &mut u32,
) -> u128 {
    use Fp16Op::*;
    let count = if q { 8 } else { 4 };
    let lane = |reg: u128, i: u8| ((reg >> (16 * i)) as u64) & 0xffff;
    let fl = |reg: u128, i: u8, fl: &mut u32| f.flush(lane(reg, i), fl);
    match op {
        Add => pack_lanes(count, 16, |i| {
            fp_add(f, fl(a, i, flags), fl(b, i, flags), flags)
        }),
        Sub => pack_lanes(count, 16, |i| {
            fp_sub(f, fl(a, i, flags), fl(b, i, flags), flags)
        }),
        Mul => pack_lanes(count, 16, |i| {
            fp_mul(f, fl(a, i, flags), fl(b, i, flags), false, flags)
        }),
        Div => pack_lanes(count, 16, |i| {
            fp_div(f, fl(a, i, flags), fl(b, i, flags), flags)
        }),
        Fma { sub } => pack_lanes(count, 16, |i| {
            let x = fl(a, i, flags) ^ if sub { f.sign } else { 0 };
            fp_fma(f, x, fl(b, i, flags), fl(d, i, flags), flags)
        }),
        Abs => pack_lanes(count, 16, |i| lane(a, i) & !f.sign),
        Neg => pack_lanes(count, 16, |i| lane(a, i) ^ f.sign),
        Sqrt => pack_lanes(count, 16, |i| {
            let x = fl(a, i, flags);
            if let Some(n) = f.propagate(&[x], flags) {
                n
            } else if (x & !f.sign) == 0 || x == f.inf {
                x
            } else if (x & f.sign) != 0 {
                f.invalid(flags)
            } else {
                f.pack(f.unpack(x).sqrt(), flags)
            }
        }),
        FromInt { unsigned, scalar } => pack_lanes(if scalar { 1 } else { count }, 16, |i| {
            let raw = lane(a, i);
            let iv = if unsigned {
                i128::from(raw)
            } else {
                i128::from(sign(raw, 16) as i64)
            };
            f.pack(
                Finite {
                    neg: iv < 0,
                    mag: iv.unsigned_abs(),
                    exp: 0,
                },
                flags,
            )
        }),
        FmovImm(imm) => pack_lanes(count, 16, |_| expand_fp16_imm(imm)),
    }
}

#[cfg(test)]
mod tests {
    use crate::{CpuState, DecodeFault, Instruction, IsaExt, decode};

    fn exec_one(word: u32, init: impl FnOnce(&mut CpuState)) -> CpuState {
        let mut cpu = CpuState::default();
        init(&mut cpu);
        match decode(word).unwrap_or_else(|e| panic!("decode {word:#010x}: {e:?}")) {
            Instruction::Float(i) => cpu.float(i),
            Instruction::MemExt(crate::MemExt::IsaExt(IsaExt::FloatCondCompare {
                cmp,
                cond,
                nzcv,
            })) => cpu.float_cond_compare(cmp, cond, nzcv),
            Instruction::MemExt(crate::MemExt::IsaExt(IsaExt::VectorExt { op, rd, rn, rm })) => {
                cpu.vector_ext(op, rd, rn, rm);
            }
            other => panic!("unexpected insn for {word:#010x}: {other:?}"),
        }
        cpu
    }

    fn run_v(word: u32, v0: u128, v1: u128, v2: u128) -> CpuState {
        exec_one(word, |c| (c.v[0], c.v[1], c.v[2]) = (v0, v1, v2))
    }

    fn h4(a: [u16; 4]) -> u128 {
        a.into_iter()
            .enumerate()
            .fold(0, |acc, (i, v)| acc | (u128::from(v) << (16 * i)))
    }

    #[test]
    fn feat_fp16_pfr0_live_blocker_and_reserved_undef() {
        let pfr0 = CpuState::default()
            .system_state
            .identification(0xc020, 0, false)
            .expect("ID_AA64PFR0_EL1");
        assert_eq!(pfr0, (1 << 24) | (1 << 20) | (1 << 16) | 0x11);
        let st = exec_one(0x1eee_1000, |c| c.v[0] = u128::MAX);
        assert_eq!((st.v[0], st.fpsr), (0x3c00, 0));
        // B2: Reserved ftype=10 scalar FP & Q=0 scalar FP16 must raise Undefined (not Unimplemented).
        for (bad, ok) in [
            (0x1eae_1000u32, 0x1ee6_0020u32),
            (0x1ea2_2820, 0x9ee6_0020),
            (0x1ea2_2020, 0x1ee7_0020),
            (0x1ea2_0420, 0x9ee7_0020),
            (0x1ea2_0c20, 0x1ee2_4020),
            (0x1ea0_4020, 0x1ee2_c020),
            (0x1ea2_0020, 0x1e23_c020),
            (0x1ea2_fc20, 0x1e63_c020),
            (0x1f82_0c20, 0x9eae_0020),
            (0x1ef9_d800, 0x1e7e_0020),
            (0x3ef9_d800, 0x1ec2_f820),
            (0x3e42_1420, 0x9ec2_0420),
            (0x1ea0_8000, 0x1ec2_f820),
            (0x1ea0_6000, 0x1ec2_f820),
            (0x1ec0_f820, 0x1ec2_f820),
            (0x1ec4_f820, 0x1ec2_f820),
        ] {
            assert_eq!(decode(bad), Err(DecodeFault::Undefined), "{bad:#010x}");
            assert!(decode(ok).is_ok(), "{ok:#010x}");
        }
    }

    #[test]
    fn feat_fp16_scalar_all_groups_and_inf_to_int() {
        for (w, h1, h2, want) in [
            (0x1ee2_2820u32, 0x3c00u128, 0x4000u128, 0x4200u128),
            (0x1ee2_3820, 0x4200, 0x4000, 0x3c00),
            (0x1ee2_0820, 0x3e00, 0x4000, 0x4200),
            (0x1ee2_1820, 0x4200, 0x4000, 0x3e00),
            (0x1ee2_8820, 0x3e00, 0x4000, 0xc200),
            (0x1ee2_4820, 0x3c00, 0x4000, 0x4000),
            (0x1ee2_5820, 0x3c00, 0x4000, 0x3c00),
            (0x1ee2_6820, 0x7e01, 0x4000, 0x4000),
            (0x1ee2_7820, 0x3c00, 0x7e01, 0x3c00),
            (0x1ee0_4020, 0xbe00, 0, 0xbe00),
            (0x1ee0_c020, 0xbe00, 0, 0x3e00),
            (0x1ee1_4020, 0x3e00, 0, 0xbe00),
            (0x1ee1_c020, 0x4400, 0, 0x4000),
            (0x1ee4_4020, 0x3e00, 0, 0x4000),
            (0x1ee4_c020, 0x3d00, 0, 0x4000),
            (0x1ee5_4020, 0xbe00, 0, 0xc000),
            (0x1ee5_c020, 0xbe00, 0, 0xbc00),
            (0x1ee6_4020, 0xbe00, 0, 0xc000),
            (0x1ee7_4020, 0x3e00, 0, 0x4000),
            (0x1ee7_c020, 0x3e00, 0, 0x4000),
        ] {
            assert_eq!(run_v(w, u128::MAX, h1, h2).v[0], want, "{w:#010x}");
        }
        for (w, want) in [
            (0x1fc2_0c20u32, 0x4700u128),
            (0x1fc2_8c20, 0x3c00),
            (0x1fe2_0c20, 0xc700),
            (0x1fe2_8c20, 0xbc00),
        ] {
            let st = exec_one(w, |c| (c.v[1], c.v[2], c.v[3]) = (0x3e00, 0x4000, 0x4400));
            assert_eq!(st.v[0], want, "{w:#010x}");
        }
        assert_eq!(run_v(0x1ee2_2020, 0, 0x3c00, 0x4000).pstate.nzcv, 8);
        assert_eq!(run_v(0x1ee0_2028, 0, 0x8000, 0).pstate.nzcv, 6);
        assert_eq!(exec_one(0x1ee2_0425, |c| c.pstate.nzcv = 0).pstate.nzcv, 5);
        let sel = exec_one(0x1ee2_0c20, |c| {
            (c.pstate.nzcv, c.v[1], c.v[2]) = (4, 0x3c00, 0x4000);
        });
        assert_eq!(sel.v[0], 0x3c00);
        let fz = exec_one(0x1ee2_2820, |c| (c.fpcr, c.v[1]) = (1 << 19, 1));
        assert_eq!((fz.v[0], fz.fpsr), (0, 0));
        for (w, x1, want) in [
            (0x1ee2_0020u32, (-3i32) as u32 as u64, 0xc200u128),
            (0x9ee3_0020, 4, 0x4400),
            (0x1ee7_0020, 0x3c00, 0x3c00),
        ] {
            assert_eq!(exec_one(w, |c| c.x[1] = x1).v[0], want, "{w:#010x}");
        }
        for (w, h1, want_x, want_f) in [
            (0x1ef8_0020u32, 0x7c00u128, 0x7fff_ffffu64, 1u32),
            (0x9ef8_0020, 0xfc00, 1u64 << 63, 1),
            (0x1ef9_0020, 0x7c00, u64::from(u32::MAX), 1),
            (0x1ee6_0020, 0x3c00, 0x3c00, 0),
        ] {
            let st = run_v(w, 0, h1, 0);
            assert_eq!((st.x[0], st.fpsr), (want_x, want_f), "{w:#010x}");
        }
    }

    #[test]
    fn feat_fp16_advsimd_vector_scalar_and_fsub_nan() {
        let (a, b) = (
            h4([0x3c00, 0x4000, 0x4200, 0x4400]),
            h4([0x4000, 0x4000, 0x3c00, 0x4000]),
        );
        let one4 = h4([0x3c00; 4]);
        let v8 = a | (h4([0x4500, 0xbc00, 0x4700, 0x3800]) << 64);
        let (abs_in, abs_out) = (
            h4([0xbc00, 0x4000, 0x8000, 0xc200]),
            h4([0x3c00, 0x4000, 0, 0x4200]),
        );
        let (neg_in, neg_out) = (
            h4([0x3c00, 0xc000, 0, 0]),
            h4([0xbc00, 0x4000, 0x8000, 0x8000]),
        );
        let (cv_in, cv_out) = (
            h4([0x3e00, 0xc200, 0x7c00, 0xfc00]),
            h4([1, 0xfffd, 0x7fff, 0x8000]),
        );
        let cases = [
            (0x0f03_fe00u32, 0u128, 0u128, 0u128, one4),
            (0x4f03_fe00, 0, 0, 0, one4 | (one4 << 64)),
            (0x0e42_1420, 0, a, b, h4([0x4200, 0x4400, 0x4400, 0x4600])),
            (0x0ec2_1420, 0, a, b, h4([0xbc00, 0x0000, 0x4000, 0x4000])),
            (0x2e42_1c20, 0, a, b, h4([0x4000, 0x4400, 0x4200, 0x4800])),
            (0x2e42_3c20, 0, a, b, h4([0x3800, 0x3c00, 0x4200, 0x4000])),
            (
                0x0e42_0c20,
                one4,
                a,
                b,
                h4([0x4200, 0x4500, 0x4400, 0x4880]),
            ),
            (0x0e42_2420, 0, a, b, h4([0, 0xffff, 0, 0])),
            (0x5e42_1c20, 0, 0x0000, 0x7c00, 0x4000),
            (0x5e42_2420, 0, 0x3c00, 0x3c00, 0xffff),
            (0x0ef8_f820, 0, abs_in, 0, abs_out),
            (0x2ef8_f820, 0, neg_in, 0, neg_out),
            (0x2ef9_f820, 0, h4([0x3c00, 0x4400, 0x4880, 0x4c00]), 0, a),
            (
                0x0e79_d820,
                0,
                h4([1, 0xfffe, 3, 0]),
                0,
                h4([0x3c00, 0xc000, 0x4200, 0]),
            ),
            (0x0ef9_b820, 0, cv_in, 0, cv_out),
            (0x5ef9_f820, 0, 0x4000, 0, 0x3c00),
            (0x5ef9_f820, 0, 0x4400, 0, 0x3800),
            (0x0e30_f820, 0, a, 0, 0x4400),
            (0x4e30_f820, 0, v8, 0, 0x4700),
            (0x4eb0_f820, 0, v8, 0, 0xbc00),
            (0x5e30_d820, 0, a, 0, 0x4200),
            (0x5e30_f820, 0, a, 0, 0x4000),
            (0x5eb0_f820, 0, a, 0, 0x3c00),
        ];
        for (w, v0, v1, v2, want) in cases {
            assert_eq!(run_v(w, v0, v1, v2).v[0], want, "{w:#010x}");
        }
        // B1: Vector FSUB (.4H/.8H) preserves raw NaN sign (no pre-NaN flip) and raises IOC on sNaN.
        let (op1, op2) = (
            h4([0x3c00, 0x7e03, 0x3c00, 0x3c00]),
            h4([0x7e01, 0x3c00, 0x7c01, 0xfe02]),
        );
        let want4 = h4([0x7e01, 0x7e03, 0x7e01, 0xfe02]);
        let s4 = run_v(0x0ec2_1420, 0, op1, op2);
        assert_eq!((s4.v[0], s4.fpsr), (want4, 1));
        let s4q = run_v(0x0ec2_1420, 0, one4, h4([0x7e01; 4]));
        assert_eq!((s4q.v[0], s4q.fpsr), (h4([0x7e01; 4]), 0));
        let s8 = run_v(0x4ec2_1420, 0, op1 | (op1 << 64), op2 | (op2 << 64));
        assert_eq!((s8.v[0], s8.fpsr), (want4 | (want4 << 64), 1));
    }
}
