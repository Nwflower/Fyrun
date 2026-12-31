//! Scalar fixed-point GPR<->FP conversions, FMOV .d[1]/H, FJCVTZS, FRINT32/64, and FP16 converts.
use super::softfloat::{Finite, Format, IOC, IXC};
use crate::decode::{ones, sign};
use crate::{CpuState, DecodeFault};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ScalarFpExtOp {
    FixedCvt {
        to_int: bool,
        unsigned: bool,
        int_bits: u8,
        fbits: u8,
    },
    FmovD1 {
        to_gpr: bool,
    },
    FmovHalf {
        to_gpr: bool,
    },
    Fjcvtzs,
    Frint3264 {
        bits64: bool,
        exact: bool,
        vector: bool,
    },
    FcvtHalf {
        to_half: bool,
        other_bits: u8,
        vector: bool,
    },
}

pub(super) fn decode_scalar_fp_ext(w: u32) -> Result<Option<(ScalarFpExtOp, u8)>, DecodeFault> {
    use ScalarFpExtOp::*;
    let sf = w >> 31 != 0;
    let int_bits = if sf { 64u8 } else { 32u8 };
    let ftype = ((w >> 22) & 3) as u8;

    // Scalar fixed-point GPR <-> FP: SCVTF / UCVTF / FCVTZS / FCVTZU (F16/F32/F64, bit 21 = 0).
    if w & 0x7f20_0000 == 0x1e00_0000 {
        if ftype == 2 {
            return Err(DecodeFault::Undefined);
        }
        let rmode = (w >> 19) & 3;
        let opcode = (w >> 16) & 7;
        let scale = ((w >> 10) & 0x3f) as u8;
        let fp_bits = match ftype {
            0 => 32u8,
            1 => 64u8,
            _ => 16u8,
        };
        let fbits = 64u8.saturating_sub(scale);
        if fbits == 0 || fbits > int_bits {
            return Err(DecodeFault::Undefined);
        }
        let op = match (rmode, opcode) {
            (0, 2) => FixedCvt {
                to_int: false,
                unsigned: false,
                int_bits,
                fbits,
            },
            (0, 3) => FixedCvt {
                to_int: false,
                unsigned: true,
                int_bits,
                fbits,
            },
            (3, 0) => FixedCvt {
                to_int: true,
                unsigned: false,
                int_bits,
                fbits,
            },
            (3, 1) => FixedCvt {
                to_int: true,
                unsigned: true,
                int_bits,
                fbits,
            },
            _ => return Err(DecodeFault::Undefined),
        };
        return Ok(Some((op, fp_bits)));
    }

    // FMOV Xd, Vn.D[1] / FMOV Vd.D[1], Xn
    if w & 0xffff_fc00 == 0x9eae_0000 {
        return Ok(Some((FmovD1 { to_gpr: true }, 64)));
    }
    if w & 0xffff_fc00 == 0x9eaf_0000 {
        return Ok(Some((FmovD1 { to_gpr: false }, 64)));
    }

    // FJCVTZS Wd, Dn
    if w & 0xffff_fc00 == 0x1e7e_0000 {
        return Ok(Some((Fjcvtzs, 64)));
    }

    // FMOV W/X <-> H (ftype = 11)
    if w & 0x7fff_fc00 == 0x1ee6_0000 {
        return Ok(Some((FmovHalf { to_gpr: true }, 16)));
    }
    if w & 0x7fff_fc00 == 0x1ee7_0000 {
        return Ok(Some((FmovHalf { to_gpr: false }, 16)));
    }

    // Scalar FRINT32Z / FRINT32X / FRINT64Z / FRINT64X
    if w & 0xffa0_7c00 == 0x1e20_4000 && ftype < 2 {
        let opc = (w >> 15) & 63;
        if (16..=19).contains(&opc) {
            return Ok(Some((
                Frint3264 {
                    bits64: (opc & 2) != 0,
                    exact: (opc & 1) != 0,
                    vector: false,
                },
                32u8 << ftype,
            )));
        }
    }

    // Vector FRINT32Z / FRINT32X / FRINT64Z / FRINT64X
    if w & 0x9fbf_ec00 == 0x0e21_e800 {
        let q = w & (1 << 30) != 0;
        let bits = 32u8 << ((w >> 22) & 1);
        if bits == 64 && !q {
            return Err(DecodeFault::Undefined);
        }
        return Ok(Some((
            Frint3264 {
                bits64: w & (1 << 12) != 0,
                exact: w & (1 << 29) != 0,
                vector: true,
            },
            bits,
        )));
    }

    // Scalar FCVT H <-> S / D
    match w & 0xffff_fc00 {
        0x1e23_c000 => {
            return Ok(Some((
                FcvtHalf {
                    to_half: true,
                    other_bits: 32,
                    vector: false,
                },
                32,
            )));
        }
        0x1e63_c000 => {
            return Ok(Some((
                FcvtHalf {
                    to_half: true,
                    other_bits: 64,
                    vector: false,
                },
                64,
            )));
        }
        0x1ee2_4000 => {
            return Ok(Some((
                FcvtHalf {
                    to_half: false,
                    other_bits: 32,
                    vector: false,
                },
                32,
            )));
        }
        0x1ee2_c000 => {
            return Ok(Some((
                FcvtHalf {
                    to_half: false,
                    other_bits: 64,
                    vector: false,
                },
                64,
            )));
        }
        _ => {}
    }

    // Vector FCVTL/FCVTL2 (.4h/.8h -> .4s) and FCVTN/FCVTN2 (.4s -> .4h/.8h)
    if w & 0xbfff_fc00 == 0x0e21_7800 {
        return Ok(Some((
            FcvtHalf {
                to_half: false,
                other_bits: 32,
                vector: true,
            },
            32,
        )));
    }
    if w & 0xbfff_fc00 == 0x0e21_6800 {
        return Ok(Some((
            FcvtHalf {
                to_half: true,
                other_bits: 32,
                vector: true,
            },
            32,
        )));
    }

    Ok(None)
}

fn frint3264_lane(f: Format, x: u64, bits64: bool, exact: bool, flags: &mut u32) -> u64 {
    let x = f.flush(x, flags);
    let min_val = Finite {
        neg: true,
        mag: 1,
        exp: if bits64 { 63 } else { 31 },
    };
    if f.nan(x) || (x & !f.sign) == f.inf {
        *flags |= IOC;
        return f.pack(min_val, &mut 0);
    }
    if (x & !f.sign) == 0 {
        return x;
    }
    let u = f.unpack(x);
    let mode = if exact { f.mode } else { 3 };
    let mut r_flags = 0u32;
    let rounded = u.integral(mode, true, &mut r_flags);
    let limit_exp = if bits64 { 63 } else { 31 };
    let out_of_range = if rounded.mag == 0 {
        false
    } else {
        let top = 127 - rounded.mag.leading_zeros() as i32 + rounded.exp;
        if rounded.neg {
            top > limit_exp
                || (top == limit_exp && (rounded.mag << rounded.exp) > (1u128 << limit_exp))
        } else {
            top >= limit_exp
        }
    };
    if out_of_range {
        *flags |= IOC;
        f.pack(min_val, &mut 0)
    } else {
        *flags |= r_flags;
        f.pack(rounded, flags)
    }
}

pub(super) fn exec_scalar_fp_ext(
    cpu: &mut CpuState,
    op: ScalarFpExtOp,
    bits: u8,
    q: bool,
    rd: u8,
    rn: u8,
) {
    use ScalarFpExtOp::*;
    let f = Format::new(bits, cpu.fpcr);
    let mask = ones(bits);
    let mut flags = 0u32;
    match op {
        FixedCvt {
            to_int,
            unsigned,
            int_bits,
            fbits,
        } => {
            if to_int {
                let x = f.flush(cpu.v[rn as usize] as u64 & mask, &mut flags);
                let val = if f.nan(x) {
                    flags |= IOC;
                    0
                } else if (x & !f.sign) == f.inf {
                    flags |= IOC;
                    let neg = (x & f.sign) != 0;
                    if unsigned {
                        if neg { 0 } else { ones(int_bits) }
                    } else if neg {
                        1u64 << (int_bits - 1)
                    } else {
                        (1u64 << (int_bits - 1)) - 1
                    }
                } else if (x & !f.sign) == 0 {
                    0
                } else {
                    let mut u = f.unpack(x);
                    u.exp += i32::from(fbits);
                    u.integer(int_bits, unsigned, 3, &mut flags) & ones(int_bits)
                };
                cpu.put(rd, false, val);
            } else {
                let raw = cpu.reg(rn, false) & ones(int_bits);
                let iv = if unsigned {
                    i128::from(raw)
                } else {
                    i128::from(sign(raw, int_bits) as i64)
                };
                let fin = Finite {
                    neg: iv < 0,
                    mag: iv.unsigned_abs(),
                    exp: -i32::from(fbits),
                };
                cpu.v[rd as usize] = u128::from(f.pack(fin, &mut flags));
            }
        }
        FmovD1 { to_gpr } => {
            if to_gpr {
                cpu.put(rd, false, (cpu.v[rn as usize] >> 64) as u64);
            } else {
                let lo = cpu.v[rd as usize] as u64;
                cpu.v[rd as usize] = u128::from(lo) | (u128::from(cpu.reg(rn, false)) << 64);
            }
        }
        FmovHalf { to_gpr } => {
            if to_gpr {
                cpu.put(rd, false, cpu.v[rn as usize] as u64 & 0xffff);
            } else {
                cpu.v[rd as usize] = u128::from(cpu.reg(rn, false) & 0xffff);
            }
        }
        Fjcvtzs => {
            let raw = cpu.v[rn as usize] as u64;
            let x = f.flush(raw, &mut flags);
            let flushed = x != raw;
            let (out, exact_z) = if f.nan(x) || (x & !f.sign) == f.inf {
                flags |= IOC;
                (0u64, false)
            } else if (x & !f.sign) == 0 {
                (0u64, !flushed && (x & f.sign) == 0)
            } else {
                let u = f.unpack(x);
                let mut r_flags = 0u32;
                let trunc = u.integral(3, true, &mut r_flags);
                let frac_lost = (r_flags & IXC) != 0;
                let mod32 = if trunc.exp >= 32 {
                    0u32
                } else {
                    let v = (trunc.mag << trunc.exp) as u32;
                    if trunc.neg { v.wrapping_neg() } else { v }
                };
                let in_i32 = trunc.exp < 32 && {
                    let abs = trunc.mag << trunc.exp;
                    if trunc.neg {
                        abs <= (1u128 << 31)
                    } else {
                        abs < (1u128 << 31)
                    }
                };
                if !in_i32 {
                    flags |= IOC;
                } else if frac_lost {
                    flags |= IXC;
                }
                (u64::from(mod32), !frac_lost && in_i32)
            };
            cpu.put(rd, false, out);
            cpu.pstate.nzcv = if exact_z { 4 } else { 0 };
        }
        Frint3264 {
            bits64,
            exact,
            vector,
        } => {
            let count = if !vector {
                1
            } else if q {
                128 / bits
            } else {
                64 / bits
            };
            let a = cpu.v[rn as usize];
            let mut out = 0u128;
            for i in 0..count {
                let lane = (a >> (bits * i)) as u64 & mask;
                let v = frint3264_lane(f, lane, bits64, exact, &mut flags);
                out |= u128::from(v) << (bits * i);
            }
            cpu.v[rd as usize] = out;
        }
        FcvtHalf {
            to_half,
            other_bits,
            vector,
        } => {
            let hf = Format::half_cv(cpu.fpcr);
            let of = Format::new(other_bits, cpu.fpcr);
            let a = cpu.v[rn as usize];
            if !vector {
                let res = if to_half {
                    let x = of.flush(a as u64 & ones(other_bits), &mut flags);
                    of.convert(hf, x, &mut flags)
                } else {
                    hf.convert(of, a as u64 & 0xffff, &mut flags)
                };
                cpu.v[rd as usize] = u128::from(res);
            } else if to_half {
                let mut half = 0u64;
                for i in 0..4u8 {
                    let x = of.flush((a >> (32 * i)) as u64 & 0xffff_ffff, &mut flags);
                    half |= (of.convert(hf, x, &mut flags) & 0xffff) << (16 * i);
                }
                cpu.v[rd as usize] = if q {
                    (u128::from(half) << 64) | u128::from(cpu.v[rd as usize] as u64)
                } else {
                    u128::from(half)
                };
            } else {
                let offset = if q { 4 } else { 0 };
                let mut out = 0u128;
                for i in 0..4u8 {
                    let x = (a >> (16 * (i + offset))) as u64 & 0xffff;
                    out |= u128::from(hf.convert(of, x, &mut flags)) << (32 * i);
                }
                cpu.v[rd as usize] = out;
            }
        }
    }
    cpu.fpsr |= flags;
}
