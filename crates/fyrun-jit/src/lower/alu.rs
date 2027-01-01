use crate::abi::{CTX, NZCV, SP_REG, STAGED_NZCV};
use crate::emit::x64::{Alu, Alu::*, Cc, Encoder, Reg, Reg::*, Shift::*};
use fyrun_arm64::native::{ones, ror};
use fyrun_arm64::{IntegerOp, Operand};

impl Encoder {
    /// Produce the operand in DX. The base in AX survives extension.
    pub(crate) fn operand(&mut self, rhs: Operand, wide: bool) {
        match rhs {
            Operand::Immediate(value) => self.imm(Dx, value),
            Operand::Shifted { reg, shift, amount } => {
                if reg == 31 {
                    self.imm(Dx, 0);
                } else {
                    let src = self.allocate(reg, false);
                    let op = [Shl, Shr, Sar, Ror][shift as usize];
                    self.shift_from(op, Dx, src, amount, wide);
                }
            }
            Operand::Extended {
                reg,
                option,
                amount,
            } => {
                self.get(Dx, reg, false);
                let padding = 64 - (8 << (option & 3));
                if padding == 32 && option & 4 == 0 {
                    self.mov(Dx, Dx, false);
                } else if padding != 0 {
                    self.shift(Shl, Dx, padding, true);
                    self.shift(if option & 4 == 0 { Shr } else { Sar }, Dx, padding, true);
                }
                if amount != 0 {
                    self.shift(Shl, Dx, amount, true);
                }
            }
        }
    }

    // Each byte holds one bit (V,C,Z,N). SETcc stores preserve EFLAGS
    // for a following fused branch or conditional move.
    pub(crate) fn materialize(&mut self) {
        let pending = self.pending.take();
        self.write_flags(pending, NZCV);
    }

    // A guard will destroy EFLAGS. Preserve the definition in the context's
    // four padding bytes until an actual consumer or an exit needs it.
    pub(crate) fn stage_flags(&mut self) {
        if let Some(sub) = self.pending.take() {
            self.write_flags(Some(sub), STAGED_NZCV);
            self.staged = true;
        }
    }

    pub(crate) fn write_flags(&mut self, pending: Option<bool>, target: i32) {
        if let Some(sub) = pending {
            for (i, cc) in [
                Cc::Overflow,
                if sub { Cc::AboveEqual } else { Cc::Below },
                Cc::Equal,
                Cc::Sign,
            ]
            .into_iter()
            .enumerate()
            {
                self.set_mem(cc, CTX, target + i as i32);
            }
        }
    }

    pub(crate) fn condition(&mut self, cond: u8) -> Cc {
        let live = self.pending;
        self.materialize();
        if let Some(sub) = live {
            let cc = match cond {
                0 => Some(Cc::Equal),
                1 => Some(Cc::NotEqual),
                2 => Some(if sub { Cc::AboveEqual } else { Cc::Below }),
                3 => Some(if sub { Cc::Below } else { Cc::AboveEqual }),
                4 => Some(Cc::Sign),
                5 => Some(Cc::NotSign),
                6 => Some(Cc::Overflow),
                7 => Some(Cc::NoOverflow),
                8 if sub => Some(Cc::Above),
                9 if sub => Some(Cc::BelowEqual),
                10 => Some(Cc::GreaterEqual),
                11 => Some(Cc::Less),
                12 => Some(Cc::Greater),
                13 => Some(Cc::LessEqual),
                _ => None,
            };
            if let Some(cc) = cc {
                return cc;
            }
        }
        if matches!(cond, 8..=13) {
            self.borrow_condition_scratch();
        }
        let positive = match cond >> 1 {
            i @ 0..=3 => {
                self.load(Cx, CTX, NZCV + [2, 1, 3, 0][i as usize], 1, false);
                self.test(Cx, Cx);
                Cc::NotEqual
            }
            4 => {
                self.load(Cx, CTX, NZCV + 1, 1, false);
                self.load(R8, CTX, NZCV + 2, 1, false);
                self.alu(Sub, Cx, R8, false);
                self.immediate(Cmp, Cx, 1);
                Cc::Equal
            }
            5 | 6 => {
                self.load(Cx, CTX, NZCV + 3, 1, false);
                self.load(R8, CTX, NZCV, 1, false);
                self.alu(Xor, Cx, R8, false);
                if cond >> 1 == 6 {
                    self.load(R8, CTX, NZCV + 2, 1, false);
                    self.alu(Or, Cx, R8, false);
                }
                Cc::Equal
            }
            _ => {
                self.alu(Xor, Cx, Cx, false);
                return Cc::Equal;
            }
        };
        match (positive, cond & 1) {
            (cc, 0) => cc,
            (Cc::Equal, _) => Cc::NotEqual,
            _ => Cc::Equal,
        }
    }

    fn binary_rhs(&mut self, rhs: Operand, wide: bool) -> Reg {
        if let Operand::Shifted { reg, amount: 0, .. } = rhs
            && reg != 31
        {
            return self.allocate(reg, false);
        }
        self.operand(rhs, wide);
        Dx
    }

    // Allocate the destination last. A write-only allocation can spill a
    // source but never overwrites its physical value. Resolve aliases before
    // issuing the first destructive x86 operation.
    fn binary(&mut self, op: Alu, rd: u8, rn: u8, rhs: Reg, wide: bool) {
        let left = if rn == 31 {
            self.imm(Ax, 0);
            Ax
        } else if let Some(src) = self.regs.cached(rn) {
            src
        } else {
            self.load(Ax, CTX, crate::abi::slot(rn), 8, false);
            Ax
        };
        let dst = if rd == 31 {
            Ax
        } else {
            self.allocate(rd, true)
        };
        if dst == rhs && dst != left {
            if !matches!(op, Sub) {
                self.alu(op, dst, left, wide);
                return;
            }
            self.mov(Dx, rhs, true);
            self.mov(dst, left, true);
            self.alu(op, dst, Dx, wide);
            return;
        }
        if dst != left {
            self.mov(dst, left, true);
        }
        self.alu(op, dst, rhs, wide);
    }

    pub(crate) fn integer(&mut self, pc: u64, op: IntegerOp, rd: u8, rn: u8, width: u8) {
        use IntegerOp::*;
        let wide = width == 64;
        let mut sp = false;
        match op {
            Address { page, offset } => self.imm(
                Ax,
                if page {
                    (pc & !4095).wrapping_add(offset << 12)
                } else {
                    pc.wrapping_add(offset)
                },
            ),
            Move { bits, keep: 0 } => {
                if rd != 31 {
                    let dst = self.allocate(rd, true);
                    self.imm(dst, bits & ones(width));
                }
                return;
            }
            Move { bits, keep } => {
                self.imm(Ax, bits & ones(width));
                self.get(Dx, rd, false);
                self.imm(Cx, keep);
                self.alu(And, Dx, Cx, wide);
                self.alu(Or, Ax, Dx, wide);
            }
            Add {
                subtract,
                flags,
                rhs,
            } => {
                let alu = if subtract { Sub } else { Alu::Add };
                self.pending = flags.then_some(subtract);
                if let Operand::Immediate(n) = rhs
                    && let Ok(n) = i32::try_from(n)
                {
                    let src = if rn == 31 {
                        SP_REG
                    } else {
                        self.allocate(rn, false)
                    };
                    if rd == 31 && flags && subtract {
                        self.alu_immediate(Cmp, src, n, wide);
                        return;
                    }
                    let dst = if rd != 31 {
                        self.allocate(rd, true)
                    } else if flags {
                        Ax
                    } else {
                        // This immediate form updates the pinned SP without put().
                        self.sp_aligned_16 &= wide && rn == 31 && n & 15 == 0;
                        SP_REG
                    };
                    if dst != src {
                        self.mov(dst, src, true);
                    }
                    self.alu_immediate(alu, dst, n, wide);
                    return;
                }
                if matches!(rhs, Operand::Shifted { .. }) {
                    let right = self.binary_rhs(rhs, wide);
                    return self.binary(alu, rd, rn, right, wide);
                }
                sp = !flags;
                self.get(Ax, rn, true);
                self.operand(rhs, wide);
                self.alu(alu, Ax, Dx, wide);
            }
            Logical { opc, invert, rhs } => {
                self.pending = (opc == 3).then_some(false);
                if rn == 31
                    && opc == 1
                    && !invert
                    && let Operand::Shifted { reg, amount: 0, .. } = rhs
                {
                    if rd != 31 {
                        let src = self.regs.cached(reg);
                        let dst = self.allocate(rd, true);
                        if let Some(src) = src {
                            if dst != src || !wide {
                                self.mov(dst, src, wide);
                            }
                        } else if reg == 31 {
                            self.imm(dst, 0);
                        } else {
                            self.load(dst, CTX, crate::abi::slot(reg), width / 8, false);
                        }
                    }
                    return;
                }
                let right = if invert {
                    self.operand(rhs, wide);
                    self.not(Dx, wide);
                    Dx
                } else {
                    self.binary_rhs(rhs, wide)
                };
                let alu = match opc {
                    1 => Or,
                    2 => Xor,
                    _ => And,
                };
                if rd == 31 && opc != 3 && matches!(rhs, Operand::Immediate(_)) {
                    self.get(Ax, rn, false);
                    self.alu(alu, Ax, right, wide);
                    sp = true;
                } else {
                    return self.binary(alu, rd, rn, right, wide);
                }
            }
            Multiply { subtract, rm, ra } => {
                self.get(Ax, rn, false);
                self.get(Dx, rm, false);
                self.imul(Ax, Dx, wide);
                if subtract {
                    self.neg(Ax, wide);
                }
                if ra != 31 {
                    self.get(Cx, ra, false);
                    self.alu(Alu::Add, Ax, Cx, wide);
                }
            }
            Select { rm, cond, op } => {
                self.get(Ax, rm, false);
                self.get(Dx, rn, false);
                match op {
                    1 => self.immediate(crate::emit::x64::Alu::Add, Ax, 1),
                    2 => self.not(Ax, wide),
                    3 => self.neg(Ax, wide),
                    _ => {}
                }
                let cc = self.condition(cond);
                self.cmov(cc, Ax, Dx, wide);
                if !wide {
                    self.mov(Ax, Ax, false);
                }
            }
            Bitfield { opc, rotate, end } => {
                // UBFM/SBFM ending at the top bit are LSR/ASR aliases.
                if end == width - 1 && opc != 1 && rn != 31 && rd != 31 {
                    let src = self.allocate(rn, false);
                    let dst = self.allocate(rd, true);
                    self.shift_from(if opc == 0 { Sar } else { Shr }, dst, src, rotate, wide);
                    return;
                }
                let len = (end.wrapping_sub(rotate) & (width - 1)) + 1;
                let field = ror(ones(end + 1), rotate, width) & ones(len);
                self.get(Ax, rn, false);
                self.shift(Ror, Ax, rotate, wide);
                self.imm(Dx, field);
                self.alu(And, Ax, Dx, wide);
                if opc == 0 && len < width {
                    self.shift(Shl, Ax, width - len, wide);
                    self.shift(Sar, Ax, width - len, wide);
                } else if opc == 1 {
                    self.get(Cx, rd, false);
                    self.not(Dx, wide);
                    self.alu(And, Cx, Dx, wide);
                    self.alu(Or, Ax, Cx, wide);
                }
            }
        }
        self.put(rd, sp, Ax);
    }
}
