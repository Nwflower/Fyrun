//! Integer extensions share the straight-line GPR cache. Only AX, CX, DX and
//! the condition helper's R8 are scratch. Commit Rd after consuming all inputs.
use crate::abi::{CTX, NZCV};
use crate::emit::x64::{Alu::*, Cc, Encoder, Reg::*, Shift::*};
use fyrun_arm64::{ExtOp, IntExt};
use fyrun_types::VmmError;

impl Encoder {
    pub(crate) fn int_ext(&mut self, i: IntExt) -> Result<(), VmmError> {
        let IntExt {
            rd,
            rn,
            rm,
            width,
            op,
        } = i;
        let wide = width == 64;
        if let ExtOp::Extract(n) = op
            && rn == rm
            && rn != 31
            && rd != 31
        {
            let src = self.allocate(rn, false);
            let dst = self.allocate(rd, true);
            self.shift_from(Ror, dst, src, n, wide);
            return Ok(());
        }
        self.get(Ax, rn, false);
        match op {
            ExtOp::Div { signed } => {
                self.get(Cx, rm, false);
                self.divide(signed, wide)?;
            }
            ExtOp::Shift(kind) => {
                self.get(Cx, rm, false);
                self.shift_ax_by_cx([Shl, Shr, Sar, Ror][kind as usize], wide);
            }
            ExtOp::Count { signed } => self.count_leading(width, signed),
            ExtOp::Reverse(kind) => self.reverse(kind, wide),
            ExtOp::Extract(n) => {
                self.get(Dx, rm, false);
                if n != 0 {
                    self.shrd(Dx, Ax, n, wide);
                }
                self.mov(Ax, Dx, wide);
            }
            ExtOp::Long { signed, sub, ra } => {
                self.get(Dx, rm, false);
                for reg in [Ax, Dx] {
                    if signed {
                        self.movsxd(reg);
                    } else {
                        self.mov(reg, reg, false);
                    }
                }
                self.imul(Ax, Dx, true);
                if sub {
                    self.neg(Ax, true);
                }
                if ra != 31 {
                    self.get(Cx, ra, false);
                    self.alu(Add, Ax, Cx, true);
                }
            }
            ExtOp::High { signed } => {
                self.get(Cx, rm, false);
                self.mul_high(Cx, signed);
                self.mov(Ax, Dx, true);
            }
            ExtOp::Carry { sub, flags } => {
                self.get(Dx, rm, false);
                // MOVs above preserve CF. A live subtraction leaves !C in CF.
                let inverted = self.pending.take().unwrap_or_else(|| {
                    self.load(Cx, CTX, NZCV + 1, 1, false);
                    self.shift(Shr, Cx, 1, false);
                    false
                });
                if sub != inverted {
                    self.cmc();
                }
                self.alu(if sub { Sbb } else { Adc }, Ax, Dx, wide);
                self.pending = flags.then_some(sub);
            }
            ExtOp::Compare { sub, imm, cond } => {
                // Both CCMP arms must see identical cache contents, including
                // any dirty eviction caused by loading the second operand.
                if !imm {
                    self.get(Dx, rm, false);
                }
                let cc = self.condition(cond);
                let compare = self.jump(Some(cc));
                // The context stores V,C,Z,N as four separate bytes.
                let bits = std::array::from_fn(|bit| (rd >> bit) & 1);
                self.imm(Dx, u32::from_le_bytes(bits).into());
                self.store(CTX, NZCV, Dx, 4);
                let done = self.jump(None);
                self.patch(compare, self.label())?;
                if imm {
                    self.imm(Dx, rm.into());
                }
                self.alu(if sub { Sub } else { Add }, Ax, Dx, wide);
                self.pending = Some(sub);
                self.materialize();
                return self.patch(done, self.label());
            }
            ExtOp::Crc {
                castagnoli: true,
                bytes,
            } if self.simd.sse42 => {
                self.get(Cx, rm, false);
                self.crc32c_ax_cx(bytes);
            }
            ExtOp::Crc { .. } => return Err(VmmError::Unsupported("native CRC")),
        }
        self.put(rd, false, Ax);
        Ok(())
    }

    fn count_leading(&mut self, width: u8, signed: bool) {
        let wide = width == 64;
        if signed {
            self.mov(Dx, Ax, wide);
            self.shift(Sar, Dx, width - 1, wide);
            self.alu(Xor, Ax, Dx, wide);
        }
        self.scan_reverse(Ax, wide);
        if !self.simd.lzcnt {
            // BSR(0) has undefined destination but sets ZF. Replace the index
            // before XOR so zero maps to width and i maps to width - 1 - i.
            self.imm(Dx, u64::from(width * 2 - 1));
            self.cmov(Cc::Equal, Ax, Dx, wide);
            self.immediate(Xor, Ax, i32::from(width - 1));
        }
        if signed {
            self.immediate(Sub, Ax, 1);
        }
    }

    fn reverse(&mut self, kind: u8, wide: bool) {
        if kind == 1 {
            self.swap_groups(8, 0x00ff_00ff_00ff_00ff, wide);
            return;
        }
        self.bswap(Ax, wide);
        if kind == 2 && wide {
            self.shift(Ror, Ax, 32, true);
        } else if kind == 0 {
            self.swap_groups(4, 0x0f0f_0f0f_0f0f_0f0f, wide);
            self.swap_groups(2, 0x3333_3333_3333_3333, wide);
            self.swap_groups(1, 0x5555_5555_5555_5555, wide);
        }
    }

    fn swap_groups(&mut self, n: u8, mask: u64, wide: bool) {
        self.imm(Cx, if wide { mask } else { mask & 0xffff_ffff });
        self.mov(Dx, Ax, wide);
        self.shift(Shr, Dx, n, wide);
        self.alu(And, Dx, Cx, wide);
        self.alu(And, Ax, Cx, wide);
        self.shift(Shl, Ax, n, wide);
        self.alu(Or, Ax, Dx, wide);
    }
}
