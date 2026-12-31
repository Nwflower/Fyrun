use crate::decode::{ones, ror, sign};
use crate::{Branch, CpuState, IntegerOp, Operand};

impl CpuState {
    pub(crate) fn operand(&self, rhs: Operand, width: u8) -> u64 {
        match rhs {
            Operand::Immediate(n) => n,
            Operand::Shifted { reg, shift, amount } => {
                let x = self.reg(reg, false) & ones(width);
                match shift {
                    0 => x << amount,
                    1 => x >> amount,
                    2 => ((sign(x, width) as i64) >> amount) as u64,
                    _ => ror(x, amount, width),
                }
            }
            Operand::Extended {
                reg,
                option,
                amount,
            } => {
                let bits = 8 << (option & 3);
                let x = self.reg(reg, false);
                let value = if option & 4 != 0 {
                    sign(x, bits)
                } else {
                    x & ones(bits)
                };
                value << amount
            }
        }
    }

    fn flags(&mut self, value: u64, width: u8, carry: bool, overflow: bool) {
        self.pstate.nzcv = ((value >> (width - 1)) as u8) << 3
            | ((value == 0) as u8) << 2
            | (carry as u8) << 1
            | overflow as u8;
    }

    pub(crate) fn integer(&mut self, op: IntegerOp, rd: u8, rn: u8, width: u8) {
        use IntegerOp::*;
        let mask = ones(width);
        let src = self.reg(rn, false) & mask;
        let old = self.reg(rd, false);
        let mut sp = false;
        let result = match op {
            Address { page, offset } => {
                if page {
                    (self.pc & !4095).wrapping_add(offset << 12)
                } else {
                    self.pc.wrapping_add(offset)
                }
            }
            Move { bits, keep } => old & keep | bits,
            Add {
                subtract,
                flags,
                rhs,
            } => {
                let base_sp = !matches!(rhs, Operand::Shifted { .. });
                sp = base_sp && !flags;
                let x = self.reg(rn, base_sp) & mask;
                let y = (self.operand(rhs, width) ^ if subtract { mask } else { 0 }) & mask;
                self.add_with_carry(x, y, width, subtract, flags)
            }
            Logical { opc, invert, rhs } => {
                sp = opc != 3 && matches!(rhs, Operand::Immediate(_));
                let y = self.operand(rhs, width) ^ if invert { mask } else { 0 };
                let value = match opc {
                    1 => src | y,
                    2 => src ^ y,
                    _ => src & y,
                } & mask;
                if opc == 3 {
                    self.flags(value, width, false, false);
                }
                value
            }
            Bitfield { opc, rotate, end } => {
                // Non-wrapping fields extract down to bit 0. Wrapping fields insert
                // the low (end + 1) bits at width - rotate.
                let field = ror(ones(end + 1), rotate, width)
                    & ones((end.wrapping_sub(rotate) & (width - 1)) + 1);
                let top = match opc {
                    0 if src & (1 << end) != 0 => {
                        !ones((end.wrapping_sub(rotate) & (width - 1)) + 1)
                    }
                    1 => old & !field,
                    _ => 0,
                };
                top | (ror(src, rotate, width) & field)
            }
            Multiply { subtract, rm, ra } => {
                let product = src.wrapping_mul(self.reg(rm, false));
                let acc = self.reg(ra, false);
                if subtract {
                    acc.wrapping_sub(product)
                } else {
                    acc.wrapping_add(product)
                }
            }
            Select { rm, cond, op } => {
                if self.pstate.holds(cond) {
                    src
                } else {
                    let other = self.reg(rm, false) & mask;
                    match op {
                        1 => other.wrapping_add(1),
                        2 => !other,
                        3 => other.wrapping_neg(),
                        _ => other,
                    }
                }
            }
        };
        self.put(rd, sp, result & mask);
    }

    pub(crate) fn branch(&mut self, kind: Branch, offset: u64, next: u64) -> u64 {
        let target = self.pc.wrapping_add(offset);
        match kind {
            Branch::Direct { link } => {
                if link {
                    self.x[30] = next;
                }
                target
            }
            Branch::Register { link, rn } => {
                let dest = self.reg(rn, false);
                if link {
                    self.x[30] = next;
                }
                dest
            }
            Branch::Condition(cond) => {
                if self.pstate.holds(cond) {
                    target
                } else {
                    next
                }
            }
            Branch::Test { rt, mask, nonzero } => {
                if (self.reg(rt, false) & mask != 0) == nonzero {
                    target
                } else {
                    next
                }
            }
        }
    }
}

impl CpuState {
    fn add_with_carry(&mut self, x: u64, y: u64, width: u8, carry: bool, flags: bool) -> u64 {
        let sum = u128::from(x) + u128::from(y) + u128::from(carry);
        let value = sum as u64 & ones(width);
        if flags {
            let overflow = ((x ^ value) & (y ^ value)) >> (width - 1) != 0;
            self.flags(value, width, sum >> width != 0, overflow);
        }
        value
    }

    pub(crate) fn int_ext(&mut self, insn: crate::IntExt) {
        use crate::ExtOp::*;
        let crate::IntExt {
            rd,
            rn,
            rm,
            width,
            op,
        } = insn;
        let mask = ones(width);
        let x = self.reg(rn, false) & mask;
        let y = self.reg(rm, false) & mask;
        let result = match op {
            Div { .. } if y == 0 => 0,
            Div { signed: true } => {
                (sign(x, width) as i64).wrapping_div(sign(y, width) as i64) as u64
            }
            Div { signed: false } => x / y,
            Shift(shift) => self.operand(
                Operand::Shifted {
                    reg: rn,
                    shift,
                    amount: y as u8 & (width - 1),
                },
                width,
            ),
            Count { signed } => {
                let high = x << (64 - width);
                let count = if signed && high >> 63 != 0 {
                    high.leading_ones()
                } else {
                    high.leading_zeros()
                };
                u64::from(count.min(width.into()) - u32::from(signed))
            }
            Reverse(0) => x.reverse_bits() >> (64 - width),
            Reverse(1) => (x & 0x00ff_00ff_00ff_00ff) << 8 | (x & 0xff00_ff00_ff00_ff00) >> 8,
            Reverse(2) => x.swap_bytes().rotate_left(32),
            Reverse(_) => x.swap_bytes(),
            Extract(n) => (((u128::from(x) << width) | u128::from(y)) >> n) as u64,
            Carry { sub, flags } => self.add_with_carry(
                x,
                if sub { !y & mask } else { y },
                width,
                self.pstate.nzcv & 2 != 0,
                flags,
            ),
            Compare { sub, imm, cond } => {
                if self.pstate.holds(cond) {
                    let rhs = if imm { u64::from(rm) } else { y };
                    self.add_with_carry(x, if sub { !rhs & mask } else { rhs }, width, sub, true);
                } else {
                    self.pstate.nzcv = rd & 15;
                }
                return;
            }
            Long { signed, sub, ra } => {
                let extend = |v| if signed { sign(v, 32) } else { v & 0xffff_ffff };
                let p = extend(x).wrapping_mul(extend(y));
                let acc = self.reg(ra, false);
                if sub {
                    acc.wrapping_sub(p)
                } else {
                    acc.wrapping_add(p)
                }
            }
            High { signed: true } => ((i128::from(x as i64) * i128::from(y as i64)) >> 64) as u64,
            High { signed: false } => ((u128::from(x) * u128::from(y)) >> 64) as u64,
            Crc { castagnoli, bytes } => {
                let polynomial = if castagnoli { 0x82f6_3b78 } else { 0xedb8_8320 };
                let mut crc = x as u32;
                for b in &y.to_le_bytes()[..bytes as usize] {
                    crc ^= u32::from(*b);
                    for _ in 0..8 {
                        crc = (crc >> 1) ^ (polynomial & 0u32.wrapping_sub(crc & 1));
                    }
                }
                u64::from(crc)
            }
        };
        self.put(rd, false, result & mask);
    }
}
