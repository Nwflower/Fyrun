//! SIMD encodings are selected only after the decoder validates VectorExt.
//! Its Kind is private to neon, so use masked instruction fields here.
use crate::jit::emit::sse::Xmm::{self, *};
use crate::jit::emit::x64::{Encoder, Reg::Ax};
use vmm_contracts::VmmError;

impl Encoder {
    pub(in crate::jit) fn neon_ext(
        &mut self,
        pc: u64,
        w: u32,
        rd: u8,
        rn: u8,
        rm: u8,
    ) -> Result<bool, VmmError> {
        if w & 0x8f00_0400 == 0x0f00_0000 {
            return self.neon_fp_indexed(pc, w, rd, rn, rm);
        }
        if w & 0x8f80_0400 == 0x0f00_0400 {
            return self.neon_shift_ext(pc, w, rd, rn);
        }
        let q = w & (1 << 30) != 0;
        let bits = 8 << ((w >> 22) & 3);
        let second = w & (1 << 14) != 0;
        self.guard_fp(pc, w)?;
        self.read_vector(X0, rn);
        match w & 0xbfe0_fc00 {
            0x0ee0_1c00 => {
                // ORN
                self.read_vector(X1, rm);
                self.pcmpeq(8, X2, X2);
                self.pxor(X1, X2);
                self.por(X0, X1);
            }
            0x2e60_1c00 | 0x2ea0_1c00 | 0x2ee0_1c00 => {
                // select(mask, yes, no) = ((yes XOR no) AND mask) XOR no
                let (mask, no) = if w & (1 << 23) == 0 {
                    (rd, rm)
                } else {
                    (rm, rd)
                };
                self.read_vector(X1, mask);
                self.read_vector(X2, no);
                self.pxor(X0, X2);
                if w & 0x00c0_0000 == 0x00c0_0000 {
                    // BIF selects on zero
                    self.pandn(X1, X0);
                    self.movdqa(X0, X1);
                } else {
                    self.pand(X0, X1);
                }
                self.pxor(X0, X2);
            }
            _ if w & 0xbfff_fc00 == 0x2e20_5800 => {
                self.pcmpeq(8, X1, X1);
                self.pxor(X0, X1);
            }
            _ if w & 0xbfff_fc00 == 0x0e20_5800 => self.count_bytes(),
            _ => match w & 0xbf20_fc00 {
                0x0e00_3800 | 0x0e00_7800 => {
                    self.read_vector(X1, rm);
                    if second {
                        for r in [X0, X1] {
                            self.psrldq(r, if q { 8 } else { 4 });
                        }
                    }
                    self.zip_low(bits);
                }
                0x0e00_1800 | 0x0e00_5800 | 0x0e00_2800 | 0x0e00_6800 => {
                    self.read_vector(X1, rm);
                    self.compact(X0, bits, second);
                    self.compact(X1, bits, second);
                    if w & (1 << 13) != 0 {
                        // TRN interleaves the selected lanes.
                        self.zip_low(bits);
                    } else if q {
                        self.punpcklqdq(X0, X1);
                    } else {
                        self.punpckldq(X0, X1);
                    }
                }
                0x0e20_9400 | 0x2e20_9400 => {
                    self.read_vector(X1, rm);
                    if bits != 16 {
                        self.borrow_scratch(X3);
                    }
                    match bits {
                        8 => self.emit_mul_byte(),
                        16 => self.pmullw(X0, X1),
                        _ => self.pmulld_sse2(X0, X1),
                    }
                    self.read_vector(X1, rd);
                    if w & (1 << 29) != 0 {
                        self.psub(bits, X1, X0);
                        self.movdqa(X0, X1);
                    } else {
                        self.padd(bits, X0, X1);
                    }
                }
                _ => match w & 0xbf3f_fc00 {
                    0x0e20_1800 => self.rev_lanes(bits, 16),
                    0x2e20_0800 => self.rev_lanes(bits, 32),
                    0x0e20_0800 => self.rev_lanes(bits, 64),
                    0x0e30_a800 | 0x2e30_a800 | 0x0e31_a800 | 0x2e31_a800 => {
                        self.extrema_across(bits, q, w & (1 << 29) == 0, w & (1 << 16) != 0);
                    }
                    0x0e31_b800 => self.reduce_lanes(bits, q, |e| e.padd(bits, X0, X1)),
                    0x0e21_2800 => {
                        self.compact(X0, bits, false);
                        if q {
                            self.read_vector(X1, rd);
                            self.punpcklqdq(X1, X0);
                            self.movdqa(X0, X1);
                        }
                    }
                    _ => return Ok(false),
                },
            },
        }
        self.store_result(rd, q);
        Ok(true)
    }

    fn zip_low(&mut self, bits: u8) {
        match bits {
            8 => self.punpcklbw(X0, X1),
            16 => self.punpcklwd(X0, X1),
            32 => self.punpckldq(X0, X1),
            _ => self.punpcklqdq(X0, X1),
        }
    }

    // Pack every other lane to the low qword. Sign extending the selected
    // sublane first makes PACKSS lossless even for unsigned narrowing.
    fn compact(&mut self, r: Xmm, bits: u8, odd: bool) {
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

    fn rev_lanes(&mut self, mut bits: u8, block: u8) {
        if self.simd.ssse3 {
            let flip = (block - bits) / 8;
            let mask = u64::from_le_bytes(std::array::from_fn(|i| i as u8 ^ flip));
            self.imm(Ax, mask);
            self.movq_to_xmm(X1, Ax);
            self.imm(Ax, mask | 0x0808_0808_0808_0808);
            self.movq_to_xmm(X2, Ax);
            self.punpcklqdq(X1, X2);
            self.pshufb(X0, X1);
            return;
        }
        while bits < block {
            self.movdqa(X1, X0);
            self.psll_imm(bits * 2, X0, bits);
            self.psrl_imm(bits * 2, X1, bits);
            self.por(X0, X1);
            bits *= 2;
        }
    }
}
