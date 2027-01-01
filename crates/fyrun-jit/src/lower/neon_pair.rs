//! Integer VectorExt helpers. X0 holds Vn on entry and the result on return.
use crate::emit::sse::Xmm::{self, *};
use crate::emit::x64::{Encoder, Reg::Ax};

impl Encoder {
    pub(super) fn multiply_long(&mut self, bits: u8, high: bool, signed: bool) {
        match bits {
            8 => {
                if !signed {
                    self.pxor(X2, X2);
                }
                for r in [X0, X1] {
                    // Duplicating a signed byte puts its sign at bit 15.
                    let upper = if signed { r } else { X2 };
                    if high {
                        self.punpckhbw(r, upper);
                    } else {
                        self.punpcklbw(r, upper);
                    }
                    if signed {
                        self.psra_imm(16, r, 8);
                    }
                }
                self.pmullw(X0, X1);
            }
            16 => {
                self.movdqa(X2, X0);
                self.pmullw(X0, X1);
                self.pmulhw(X2, X1, signed);
                if high {
                    self.punpckhwd(X0, X2);
                } else {
                    self.punpcklwd(X0, X2);
                }
            }
            _ => {
                // PMUL[U]DQ reads dwords 0 and 2 only.
                for r in [X0, X1] {
                    self.pshufd(r, r, if high { 0xfa } else { 0x50 });
                }
                if !signed {
                    self.pmuludq(X0, X1);
                } else if self.simd.sse41 {
                    self.pmuldq(X0, X1);
                } else {
                    // Subtract the opposite operand from the high product
                    // dword for each negative input, modulo 2^64.
                    self.borrow_scratch(X3);
                    self.movdqa(X2, X0);
                    self.psra_imm(32, X2, 31);
                    self.pand(X2, X1);
                    self.movdqa(X3, X1);
                    self.psra_imm(32, X3, 31);
                    self.pand(X3, X0);
                    self.padd(32, X2, X3);
                    self.psll_imm(64, X2, 32);
                    self.pmuludq(X0, X1);
                    self.psub(64, X0, X2);
                }
            }
        }
    }

    pub(super) fn adalp(&mut self, bits: u8, signed: bool, rd: u8) {
        // Bias signed inputs into unsigned order. Each pair gains 2^bits.
        if signed {
            self.imm(Ax, 1 << (bits - 1));
            self.splat_gpr(X2, Ax, bits);
            self.pxor(X0, X2);
        }
        self.uaddlp(bits);
        if signed {
            self.psll_imm(2 * bits, X2, 1);
            self.psub(2 * bits, X0, X2);
        }
        self.read_vector(X1, rd);
        self.padd(2 * bits, X0, X1);
    }

    // Pack every other lane to the low qword. Sign extending the selected
    // sublane first makes PACKSS lossless even for unsigned narrowing.
    pub(super) fn compact(&mut self, r: Xmm, bits: u8, odd: bool) {
        match bits {
            64 => {
                if odd {
                    self.psrldq(r, 8);
                }
            }
            32 => self.pshufd(r, r, if odd { 0xdd } else { 0x88 }),
            _ => {
                if !odd {
                    self.psll_imm(bits * 2, r, bits);
                }
                self.psra_imm(bits * 2, r, bits);
                self.pack_signed(bits, r, r);
            }
        }
    }

    /// Split the concatenated active lanes of Vn and Vm into even X0 and odd X1.
    pub(super) fn pair_lanes(&mut self, bits: u8, q: bool, rn: u8, rm: u8) {
        if !q && bits == 32 && rn == rm {
            // Swapping adjacent dwords repeats the same commutative result.
            self.pshufd(X1, X0, 0xb1);
            return;
        }
        self.read_vector(X1, rm);
        if !q {
            self.punpcklqdq(X0, X1);
            self.movdqa(X1, X0);
            self.compact(X0, bits, false);
            self.compact(X1, bits, true);
        } else if bits >= 32 {
            self.movdqa(X2, X0);
            if bits == 32 {
                self.shufps(X0, X1, 0x88);
                self.shufps(X2, X1, 0xdd);
            } else {
                self.punpcklqdq(X0, X1);
                self.punpckhqdq(X2, X1);
            }
            self.movdqa(X1, X2);
        } else {
            self.movdqa(X2, X0);
            self.compact(X0, bits, false);
            self.compact(X1, bits, false);
            self.punpcklqdq(X0, X1);
            self.read_vector(X1, rm);
            self.compact(X2, bits, true);
            self.compact(X1, bits, true);
            self.punpcklqdq(X2, X1);
            self.movdqa(X1, X2);
        }
    }

    pub(super) fn compare_zero(&mut self, w: u32, bits: u8, q: bool) -> bool {
        let scalar = w & (1 << 28) != 0;
        if (bits == 64 && !q) || (scalar && bits != 64) {
            return false;
        }
        let op = w & 0xaf3f_fc00;
        let invert = match op {
            0x0e20_9800 => {
                self.equal_zero(bits);
                false
            }
            0x0e20_a800 | 0x2e20_8800 => {
                // LT tests the sign bit, GE is its complement.
                if bits == 64 {
                    self.pshufd(X0, X0, 0xf5);
                    self.psra_imm(32, X0, 31);
                } else {
                    self.pxor(X1, X1);
                    self.pcmpgt(bits, X1, X0);
                    self.movdqa(X0, X1);
                }
                op == 0x2e20_8800
            }
            0x0e20_8800 | 0x2e20_9800 if bits == 64 => {
                // Without PCMPGTQ, compute LE as negative OR zero.
                self.pshufd(X2, X0, 0xf5);
                self.psra_imm(32, X2, 31);
                self.equal_zero(bits);
                self.por(X0, X2);
                op == 0x0e20_8800
            }
            0x0e20_8800 | 0x2e20_9800 => {
                self.pxor(X1, X1);
                self.pcmpgt(bits, X0, X1);
                op == 0x2e20_9800
            }
            _ => return false,
        };
        if invert {
            self.pcmpeq(8, X1, X1);
            self.pxor(X0, X1);
        }
        true
    }

    fn equal_zero(&mut self, bits: u8) {
        self.pxor(X1, X1);
        self.pcmpeq(bits.min(32), X0, X1);
        if bits == 64 {
            // SSE2 has no PCMPEQQ. Both dwords must compare equal.
            self.pshufd(X1, X0, 0xb1);
            self.pand(X0, X1);
        }
    }
}
