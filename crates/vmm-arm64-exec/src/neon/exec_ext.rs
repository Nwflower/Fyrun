use super::decode_ext::{Kind::*, VectorExtOp, ZeroCond};
use super::softfloat::{Finite, Format, IOC};
use crate::{
    CpuState,
    decode::{ones, sign},
};

fn pack(count: u8, bits: u8, mut lane: impl FnMut(u8) -> u64) -> u128 {
    let mut out = 0;
    for i in 0..count {
        out |= u128::from(lane(i) & ones(bits)) << (i * bits);
    }
    out
}

fn variable_shift(value: u64, shift: i8, bits: u8, signed: bool) -> u64 {
    let n = shift.unsigned_abs();
    if shift < 0 && signed {
        (sign(value, bits) as i64 >> n.min(bits - 1)) as u64
    } else if n >= bits {
        0
    } else if shift < 0 {
        value >> n
    } else {
        value << n
    }
}

impl CpuState {
    pub(crate) fn vector_ext(&mut self, op: VectorExtOp, rd: u8, rn: u8, rm: u8) {
        let VectorExtOp { kind, bits, q } = op;
        if let ScalarFp(sfp) = kind {
            super::scalar_fp_ext::exec_scalar_fp_ext(self, sfp, bits, q, rd, rn);
            return;
        }
        let d = self.v[rd as usize];
        let a = self.v[rn as usize];
        let b = self.v[rm as usize];
        let total = if q { 128 } else { 64 };
        let count = total / bits;
        let mask = if q { u128::MAX } else { u128::from(u64::MAX) };
        let lane = |v: u128, i: u8| (v >> (bits * i)) as u64 & ones(bits);
        let wide = |v: u128, i: u8| (v >> (2 * bits * i)) as u64 & ones(2 * bits);
        let extend = |x, signed| if signed { sign(x, bits) } else { x };
        let offset = u8::from(q) * (64 / bits);
        let src = |i: u8| {
            if i < count {
                lane(a, i)
            } else {
                lane(b, i - count)
            }
        };
        self.v[rd as usize] = match kind {
            Fp(fp_op) => {
                super::fp_ext::exec_fp_ext((d, a, b), self.fpcr, &mut self.fpsr, fp_op, bits, q)
            }
            Int(int_op) => {
                super::int_ext::exec_int_ext(&self.v, &mut self.fpsr, int_op, bits, q, (rd, rn, rm))
            }
            Int2(op2) => super::int_ext_wide::exec_int_ext2(d, a, b, &mut self.fpsr, op2, bits, q),
            ScalarFp(_) => d,
            Eor3 { ra } => a ^ b ^ self.v[ra as usize],
            Bcax { ra } => a ^ (b & !self.v[ra as usize]),
            Xar { imm6 } => pack(2, 64, |i| lane(a ^ b, i).rotate_right(imm6.into())),
            Rax1 => a ^ pack(2, 64, |i| lane(b, i).rotate_left(1)),
            Sha512(op) => super::crypto::sha512(op, d, a, b),
            Dot { signed, index } => pack(count, 32, |i| {
                let x = (lane(a, i) as u32).to_le_bytes();
                let y = (lane(b, index.unwrap_or(i)) as u32).to_le_bytes();
                let mut acc = lane(d, i) as u32;
                for (lhs, rhs) in x.into_iter().zip(y) {
                    let product = if signed {
                        (i32::from(lhs as i8) * i32::from(rhs as i8)) as u32
                    } else {
                        u32::from(lhs) * u32::from(rhs)
                    };
                    acc = acc.wrapping_add(product);
                }
                u64::from(acc)
            }),
            Orn => (a | !b) & mask,
            Bsl => ((a & d) | (b & !d)) & mask,
            Bit => ((a & b) | (d & !b)) & mask,
            Bif => ((a & !b) | (d & b)) & mask,
            Not => !a & mask,
            Cnt => pack(total / 8, 8, |i| {
                u64::from(((a >> (i * 8)) as u8).count_ones())
            }),
            Uzp(odd) => pack(count, bits, |i| src(2 * i + u8::from(odd))),
            Trn(odd) => pack(count, bits, |i| {
                src((i % 2) * count + (i & !1) + u8::from(odd))
            }),
            Zip(high) => pack(count, bits, |i| {
                src((i % 2) * count + i / 2 + u8::from(high) * count / 2)
            }),
            Rev(block) => pack(count, bits, |i| lane(a, i ^ (block / bits - 1))),
            Addp => pack(count, bits, |i| src(2 * i).wrapping_add(src(2 * i + 1))),
            Shift { signed } => pack(count, bits, |i| {
                variable_shift(lane(a, i), lane(b, i) as i8, bits, signed)
            }),
            CompareZero(cond) => pack(count, bits, |i| {
                let x = sign(lane(a, i), bits) as i64;
                let yes = match cond {
                    ZeroCond::Eq => x == 0,
                    ZeroCond::Ge => x >= 0,
                    ZeroCond::Gt => x > 0,
                    ZeroCond::Le => x <= 0,
                    ZeroCond::Lt => x < 0,
                };
                u64::from(yes).wrapping_neg()
            }),
            Cmtst => pack(count, bits, |i| {
                u64::from(lane(a & b, i) != 0).wrapping_neg()
            }),
            Neg => pack(count, bits, |i| lane(a, i).wrapping_neg()),
            InsElem { dst, src } => {
                let shift = dst * bits;
                (d & !(u128::from(ones(bits)) << shift)) | (u128::from(lane(a, src)) << shift)
            }
            ScalarDup(index) => u128::from(lane(a, index)),
            LogicalImm { clear, imm } => {
                let value = super::decode::replicate(u64::from(imm), bits, q);
                if clear {
                    d & !value & mask
                } else {
                    (d | value) & mask
                }
            }
            ScalarAdd => u128::from((a as u64).wrapping_add(b as u64)),
            ScalarShl(n) => u128::from((a as u64) << n),
            ScalarCvtf { unsigned } => {
                let value = if unsigned {
                    i128::from(lane(a, 0))
                } else {
                    i128::from(sign(lane(a, 0), bits) as i64)
                };
                let input = Finite {
                    neg: value < 0,
                    mag: value.unsigned_abs(),
                    exp: 0,
                };
                u128::from(Format::new(bits, self.fpcr).pack(input, &mut self.fpsr))
            }
            ScalarFcvtzs => {
                let format = Format::new(bits, self.fpcr);
                let value = format.flush(lane(a, 0), &mut self.fpsr);
                if format.nan(value) {
                    self.fpsr |= IOC;
                    0
                } else {
                    u128::from(
                        format.unpack(value).integer(bits, false, 3, &mut self.fpsr) & ones(bits),
                    )
                }
            }
            ScalarAddp => u128::from((a as u64).wrapping_add((a >> 64) as u64)),
            Addv => u128::from((0..count).map(src).sum::<u64>() & ones(bits)),
            Extrema { signed, min } | PairExtrema { signed, min } => {
                let bias = u64::from(signed) << (bits - 1);
                let choose = |x, y| {
                    if ((x ^ bias) < (y ^ bias)) == min {
                        x
                    } else {
                        y
                    }
                };
                if matches!(kind, PairExtrema { .. }) {
                    pack(count, bits, |i| choose(src(2 * i), src(2 * i + 1)))
                } else {
                    u128::from((1..count).map(src).fold(src(0), choose))
                }
            }
            Mla { sub } => pack(count, bits, |i| {
                let product = lane(a, i) * lane(b, i);
                if sub {
                    lane(d, i).wrapping_sub(product)
                } else {
                    lane(d, i).wrapping_add(product)
                }
            }),
            Adalp { signed } => pack(count / 2, 2 * bits, |i| {
                wide(d, i)
                    .wrapping_add(extend(lane(a, 2 * i), signed))
                    .wrapping_add(extend(lane(a, 2 * i + 1), signed))
            }),
            Addlv { signed } => {
                let sum = (0..count)
                    .map(|i| extend(lane(a, i), signed))
                    .fold(0, u64::wrapping_add);
                u128::from(sum & ones(2 * bits))
            }
            AddLong {
                signed,
                wide: wide_rn,
            } => pack(64 / bits, 2 * bits, |i| {
                let x = if wide_rn {
                    wide(a, i)
                } else {
                    extend(lane(a, i + offset), signed)
                };
                x.wrapping_add(extend(lane(b, i + offset), signed))
            }),
            Mull { signed } | Mlal { signed } => pack(64 / bits, bits * 2, |i| {
                let get = |v| extend(lane(v, i + offset), signed);
                let product = get(a).wrapping_mul(get(b));
                if matches!(kind, Mlal { .. }) {
                    product.wrapping_add(wide(d, i))
                } else {
                    product
                }
            }),
            UmullElem(index) => pack(64 / bits, bits * 2, |i| {
                lane(a, i + offset) * lane(b, index)
            }),
            Xtn | Uqxtn => {
                let half = pack(64 / bits, bits, |i| {
                    let x = wide(a, i);
                    if kind == Uqxtn && x > ones(bits) {
                        self.fpsr |= super::exec::FPSR_QC;
                        ones(bits)
                    } else {
                        x
                    }
                });
                if q {
                    (half << 64) | u128::from(d as u64)
                } else {
                    half
                }
            }
        };
    }
}
