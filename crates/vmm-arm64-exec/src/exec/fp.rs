use crate::neon::softfloat::{DZC, Finite, Format, IOC};
use crate::{
    CpuState, FloatInsn, FloatOp,
    decode::{ones, sign},
};
use FloatOp::*;

impl Format {
    fn immediate(self, imm: u8) -> u64 {
        let sign = if imm & 128 != 0 { self.sign } else { 0 };
        let exp = (self.inf >> (self.frac + 1)) + u64::from(imm & 64 == 0);
        let exp = if imm & 64 != 0 { exp - 3 } else { exp };
        sign | ((exp + u64::from((imm >> 4) & 3)) << self.frac)
            | (u64::from(imm & 15) << (self.frac - 4))
    }

    // For non-NaNs the sign-adjusted bit pattern is monotonic. Both zeroes
    // compare equal even though min/max distinguish their signs.
    fn compare(self, x: u64, y: u64, signal: bool, flags: &mut u32) -> u8 {
        if self.nan(x) || self.nan(y) {
            if signal || self.signaling(x) || self.signaling(y) {
                *flags |= IOC;
            }
            return 3;
        }
        if x == y || (x | y) & (self.sign - 1) == 0 {
            return 6;
        }
        let key = |v: u64| {
            if v & self.sign == 0 {
                v | self.sign
            } else {
                !v & (self.sign - 1)
            }
        };
        if key(x) < key(y) { 8 } else { 2 }
    }

    fn binary(self, op: FloatOp, x: u64, y: u64, flags: &mut u32) -> u64 {
        if let Extremum { number: true, .. } = op
            && !self.signaling(x)
            && !self.signaling(y)
            && self.nan(x) != self.nan(y)
        {
            return if self.nan(x) { y } else { x };
        }
        if let Some(n) = self.propagate(&[x, y], flags) {
            return n;
        }
        let y = if op == Sub { y ^ self.sign } else { y };
        let ax = x & !self.sign;
        let ay = y & !self.sign;
        let sign = (x ^ y) & self.sign;
        let a = self.unpack(x);
        let b = self.unpack(y);
        let result = match op {
            Extremum { min, .. } => {
                if ax | ay == 0 {
                    return if min { x | y } else { x & y };
                }
                return if (self.compare(x, y, false, flags) == 8) == min {
                    x
                } else {
                    y
                };
            }
            Add | Sub => {
                if ax == self.inf && ay == self.inf && sign != 0 {
                    return self.invalid(flags);
                }
                if ax == self.inf {
                    return x;
                }
                if ay == self.inf {
                    return y;
                }
                a.add(b, self.mode)
            }
            Mul => {
                if ax == self.inf || ay == self.inf {
                    if ax == 0 || ay == 0 {
                        return self.invalid(flags);
                    }
                    return sign | self.inf;
                }
                a.mul(b)
            }
            Div => {
                if ax == ay && (ax == 0 || ax == self.inf) {
                    return self.invalid(flags);
                }
                if ax == self.inf {
                    return sign | self.inf;
                }
                if ay == 0 {
                    *flags |= DZC;
                    return sign | self.inf;
                }
                if ax == 0 || ay == self.inf {
                    return sign;
                }
                a.div(b)
            }
            _ => return self.invalid(flags),
        };
        self.pack(result, flags)
    }

    fn fused(self, x: u64, y: u64, z: u64, flags: &mut u32) -> u64 {
        let (ax, ay) = (x & !self.sign, y & !self.sign);
        if (ax == 0 && ay == self.inf || ay == 0 && ax == self.inf) && !self.signaling(z) {
            return self.invalid(flags);
        }
        if let Some(n) = self.propagate(&[z, x, y], flags) {
            return n;
        }
        if ax == self.inf || ay == self.inf {
            let sign = (x ^ y) & self.sign;
            if z & !self.sign == self.inf && z & self.sign != sign {
                return self.invalid(flags);
            }
            return sign | self.inf;
        }
        if z & !self.sign == self.inf {
            return z;
        }
        let prod = self.unpack(x).mul(self.unpack(y));
        self.pack(prod.add(self.unpack(z), self.mode), flags)
    }

    fn integer_bits(self, x: u64, unsigned: bool, width: u8, flags: &mut u32) -> u64 {
        let value = if unsigned {
            i128::from(x & ones(width))
        } else {
            i128::from(sign(x, width) as i64)
        };
        self.pack(
            Finite {
                neg: value < 0,
                mag: value.unsigned_abs(),
                exp: 0,
            },
            flags,
        )
    }

    fn unary(self, op: FloatOp, x: u64, flags: &mut u32) -> u64 {
        if let Some(n) = self.propagate(&[x], flags) {
            return n;
        }
        let abs = x & !self.sign;
        if abs == 0 {
            return x;
        }
        if op == Sqrt && x & self.sign != 0 {
            return self.invalid(flags);
        }
        if abs == self.inf {
            return x;
        }
        let a = self.unpack(x);
        let result = if let Integral(mode) = op {
            a.integral(if mode >= 6 { self.mode } else { mode }, mode == 6, flags)
        } else {
            a.sqrt()
        };
        self.pack(result, flags)
    }
}

impl CpuState {
    pub(crate) fn float_cond_compare(&mut self, cmp: FloatInsn, cond: u8, nzcv: u8) {
        if self.pstate.holds(cond) {
            self.float(cmp);
        } else {
            self.pstate.nzcv = nzcv;
        }
    }

    pub(crate) fn float(&mut self, i: FloatInsn) {
        let FloatInsn {
            op,
            rd,
            rn,
            rm,
            bits,
            lanes,
            int_bits,
        } = i;
        let f = Format::new(bits, self.fpcr);
        let mask = ones(bits);
        let mut result = 0;
        let mut flags = 0;
        for lane in 0..lanes {
            let shift = bits * lane;
            let get = |r: u8| (self.v[r as usize] >> shift) as u64 & mask;
            let raw = get(rn);
            let x = match op {
                Move | Abs | Neg | Immediate(_) | Select(_) | FromGpr | ToGpr | FromInt { .. } => {
                    raw
                }
                _ => f.flush(raw, &mut flags),
            };
            let value = match op {
                Move => x,
                Abs => x & !f.sign,
                Neg => x ^ f.sign,
                Immediate(imm) => f.immediate(imm),
                FromGpr => self.reg(rn, false) & mask,
                ToGpr => x,
                Select(cond) => {
                    if self.pstate.holds(cond) {
                        x
                    } else {
                        get(rm)
                    }
                }
                Convert => f.convert(Format::new(96 - bits, self.fpcr), x, &mut flags),
                Sqrt | Integral(_) => f.unary(op, x, &mut flags),
                FromInt { unsigned } => {
                    let input = if lanes == 1 { self.reg(rn, false) } else { x };
                    f.integer_bits(input, unsigned, int_bits, &mut flags)
                }
                ToInt { unsigned, mode } => {
                    crate::neon::fp16::fp_to_int(f, x, int_bits, unsigned, mode, &mut flags)
                }
                Compare { signal, zero } => {
                    let y = if zero {
                        0
                    } else {
                        f.flush(get(rm), &mut flags)
                    };
                    self.pstate.nzcv = f.compare(x, y, signal, &mut flags);
                    self.fpsr |= flags;
                    return;
                }
                Mask { cond, zero } => {
                    let y = if zero {
                        0
                    } else {
                        f.flush(get(rm), &mut flags)
                    };
                    let cmp = f.compare(x, y, cond != 0, &mut flags);
                    let yes = match cond {
                        0 => cmp == 6,
                        10 => cmp == 6 || cmp == 2,
                        _ => cmp == 2,
                    };
                    if yes { mask } else { 0 }
                }
                Fused {
                    ra,
                    neg_add,
                    neg_product,
                } => {
                    let y = f.flush(get(rm), &mut flags);
                    let z = f.flush(get(ra), &mut flags);
                    let x = if neg_product { x ^ f.sign } else { x };
                    let z = if neg_add { z ^ f.sign } else { z };
                    f.fused(x, y, z, &mut flags)
                }
                // ARMv8-A C7.2.155: FNMUL computes FPNeg(FPMul(op1, op2, fpcr)).
                NegMul => f.binary(Mul, x, f.flush(get(rm), &mut flags), &mut flags) ^ f.sign,
                Add | Sub | Mul | Div | Extremum { .. } => {
                    f.binary(op, x, f.flush(get(rm), &mut flags), &mut flags)
                }
            };
            result |= u128::from(value) << shift;
        }
        self.fpsr |= flags;
        if lanes == 1 && matches!(op, ToGpr | ToInt { .. }) {
            self.put(rd, false, result as u64);
        } else {
            self.v[rd as usize] = result;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    // Independent round-to-nearest oracle. Keep non-finite inputs in the
    // architectural tests, since host NaN payload selection is unspecified.
    #[test]
    fn finite_arithmetic_matches_host_nearest_even() {
        let mut seed = 0x72a6_7a09_e667_f3bcu64;
        let mut next = || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed
        };
        for _ in 0..4096 {
            let [a, b, c] = [next(), next(), next()];
            macro_rules! check {
                ($ty:ty,$bits:ty,$width:expr) => {{
                    let [x, y, z] = [a, b, c].map(|n| <$ty>::from_bits(n as $bits));
                    if x.is_finite() && y.is_finite() && z.is_finite() && y != 0. {
                        let f = Format::new($width, 0);
                        let [u, v, w] = [x, y, z].map(|n| u64::from(n.to_bits()));
                        for (op, want) in [(Add, x + y), (Sub, x - y), (Mul, x * y), (Div, x / y)] {
                            assert_eq!(
                                f.binary(op, u, v, &mut 0),
                                u64::from(want.to_bits()),
                                "{op:?} {x:e} {y:e}"
                            );
                        }
                        assert_eq!(
                            f.binary(Mul, u, v, &mut 0) ^ f.sign,
                            u64::from((-(x * y)).to_bits()),
                            "NegMul {x:e} {y:e}"
                        );
                        assert_eq!(
                            f.fused(u, v, w, &mut 0),
                            u64::from(x.mul_add(y, z).to_bits()),
                            "{x:e} {y:e} {z:e}"
                        );
                        if x >= 0. {
                            assert_eq!(f.unary(Sqrt, u, &mut 0), u64::from(x.sqrt().to_bits()));
                        }
                    }
                }};
            }
            check!(f32, u32, 32);
            check!(f64, u64, 64);
        }
    }

    #[test]
    fn fnmul_decode_special_cases_and_rounding() {
        use crate::neon::softfloat::{IDC, IXC, OFC, UFC};
        use crate::{Instruction, decode};

        // Live WindowServer encoding: 0x1e618887 = FNMUL D7, D4, D1; S form = 0x1e218887.
        for (word, bits) in [(0x1e61_8887u32, 64u8), (0x1e21_8887u32, 32u8)] {
            assert_eq!(
                decode(word),
                Ok(Instruction::Float(FloatInsn {
                    op: NegMul,
                    rd: 7,
                    rn: 4,
                    rm: 1,
                    bits,
                    lanes: 1,
                    int_bits: 32,
                }))
            );
        }
        // Opcodes 9..=15 in scalar 2-source remain unimplemented/undefined.
        for opcode in 9u32..=15 {
            assert!(decode(0x1e61_0887 | (opcode << 12)).is_err());
            assert!(decode(0x1e21_0887 | (opcode << 12)).is_err());
        }

        let (d, s) = (0x1e61_8887u32, 0x1e21_8887u32);
        let b64 = |v: f64| u128::from(v.to_bits());
        let b32 = |v: f32| u128::from(v.to_bits());
        let exec_word = |word: u32, rn: u128, rm: u128, fpcr: u32| -> (u128, u32) {
            let mut cpu = CpuState {
                fpcr,
                ..Default::default()
            };
            cpu.v[7] = u128::MAX;
            cpu.v[4] = rn;
            cpu.v[1] = rm;
            let Ok(Instruction::Float(insn)) = decode(word) else {
                panic!("expected FloatInsn for {word:#x}");
            };
            cpu.float(insn);
            (cpu.v[7], cpu.fpsr)
        };

        // Signed zeros, +/-Inf, 0*Inf (FPNeg(DefaultNaN) = negative DefaultNaN, IOC=1), upper-lane zeroing.
        let (pz64, nz64, p5_64, n5_64) = (b64(0.0), b64(-0.0), b64(5.0), b64(-5.0));
        let (pinf64, ninf64, neg_dnan64) = (
            b64(f64::INFINITY),
            b64(f64::NEG_INFINITY),
            0xfff8_0000_0000_0000u128,
        );
        let (pz32, nz32, p5_32, n5_32) = (b32(0.0), b32(-0.0), b32(5.0), b32(-5.0));
        let (pinf32, ninf32, neg_dnan32) =
            (b32(f32::INFINITY), b32(f32::NEG_INFINITY), 0xffc0_0000u128);
        let (pq64, nq64) = (0x7ff8_0000_0000_1234u128, 0xfff8_0000_0000_5678u128);
        let (ps64, ns64) = (0x7ff0_0000_0000_00ab_u128, 0xfff0_0000_0000_00cd_u128);
        let (dn, fz, mn64) = (1u32 << 25, 1u32 << 24, 0x0010_0000_0000_0000u128);
        for (w, rn, rm, fpcr, want, fpsr) in [
            (
                d,
                pz64 | (u128::MAX << 64),
                p5_64 | (u128::MAX << 64),
                0,
                nz64,
                0,
            ),
            (d, nz64, p5_64, 0, pz64, 0),
            (d, nz64, n5_64, 0, nz64, 0),
            (d, pz64, nz64, 0, pz64, 0),
            (d, pinf64, p5_64, 0, ninf64, 0),
            (d, ninf64, p5_64, 0, pinf64, 0),
            (d, ninf64, n5_64, 0, ninf64, 0),
            (d, pz64, pinf64, 0, neg_dnan64, IOC),
            (d, ninf64, nz64, 0, neg_dnan64, IOC),
            (
                s,
                pz32 | (u128::MAX << 32),
                p5_32 | (u128::MAX << 32),
                0,
                nz32,
                0,
            ),
            (s, nz32, p5_32, 0, pz32, 0),
            (s, nz32, n5_32, 0, nz32, 0),
            (s, pinf32, p5_32, 0, ninf32, 0),
            (s, ninf32, p5_32, 0, pinf32, 0),
            (s, pz32, ninf32, 0, neg_dnan32, IOC),
            // ARMv8-A C7.2.155 FPNeg(FPMul(op1, op2)): NaN sign bit is flipped by FPNeg,
            // and FPCR.DN=1 yields negative DefaultNaN.
            (d, pq64, p5_64, 0, pq64 ^ (1 << 63), 0),
            (d, nq64, p5_64, 0, nq64 ^ (1 << 63), 0),
            (d, p5_64, nq64, 0, nq64 ^ (1 << 63), 0),
            (d, ps64, p5_64, 0, (ps64 | (1 << 51)) ^ (1 << 63), IOC),
            (d, ns64, p5_64, 0, (ns64 | (1 << 51)) ^ (1 << 63), IOC),
            (d, pq64, ns64, 0, (ns64 | (1 << 51)) ^ (1 << 63), IOC),
            (d, pq64, p5_64, dn, neg_dnan64, 0),
            (d, nq64, p5_64, dn, neg_dnan64, 0),
            (d, ns64, p5_64, dn, neg_dnan64, IOC),
            (s, 0x7fc0_0123, p5_32, 0, 0xffc0_0123, 0),
            (s, 0xffc0_0123, p5_32, 0, 0x7fc0_0123, 0),
            (s, 0xff80_0456, p5_32, 0, 0x7fc0_0456, IOC),
            (s, 0xffc0_0123, p5_32, dn, neg_dnan32, 0),
            // FPCR.FZ=1: denormal input -> IDC + negated zero; tiny output -> UFC + negated zero.
            (d, 1, p5_64, fz, nz64, IDC),
            (d, (1 << 63) | 1, p5_64, fz, pz64, IDC),
            (d, mn64, b64(0.5), fz, nz64, UFC),
            (d, mn64, b64(-0.5), fz, pz64, UFC),
        ] {
            assert_eq!(exec_word(w, rn, rm, fpcr), (want, fpsr));
        }

        // Directed rounding happens on FPMul(op1, op2) FIRST, then FPNeg flips the sign bit:
        // (1 + 2^-52)^2 = +(1 + 2^-51 + 2^-104) -> RP rounds up to +(1 + 3*2^-52) -> FPNeg = n3;
        // RM rounds down to +(1 + 2^-51) -> FPNeg = n2.
        let (u64p, u64n) = (0x3ff0_0000_0000_0001u128, 0xbff0_0000_0000_0001u128);
        let (max64, two64, nmax64) = (b64(f64::MAX), b64(2.0), b64(-f64::MAX));
        let (n2, n3, p2, p3) = (
            0xbff0_0000_0000_0002u128,
            0xbff0_0000_0000_0003u128,
            0x3ff0_0000_0000_0002u128,
            0x3ff0_0000_0000_0003u128,
        );
        for (rmode, w_neg64, w_pos64, w_neg32, w_ovf64) in [
            (0u32, n2, p2, 0xbf80_0002u128, ninf64), // RN
            (1u32, n3, p2, 0xbf80_0003u128, ninf64), // RP (+Inf on FPMul, then FPNeg)
            (2u32, n2, p3, 0xbf80_0002u128, nmax64), // RM (-Inf on FPMul, then FPNeg)
            (3u32, n2, p2, 0xbf80_0002u128, nmax64), // RZ (0 on FPMul, then FPNeg)
        ] {
            let fpcr = rmode << 22;
            assert_eq!(exec_word(d, u64p, u64p, fpcr), (w_neg64, IXC));
            assert_eq!(exec_word(d, u64n, u64p, fpcr), (w_pos64, IXC));
            assert_eq!(exec_word(s, 0x3f80_0001, 0x3f80_0001, fpcr), (w_neg32, IXC));
            assert_eq!(exec_word(d, max64, two64, fpcr), (w_ovf64, OFC | IXC));
        }
    }
}
