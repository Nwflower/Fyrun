//! SIMD encodings are selected only after the decoder validates VectorExt.
//! Its Kind is private to neon, so use masked instruction fields here.
use crate::emit::sse::Xmm::{self, *};
use crate::emit::x64::{
    Alu::{And, Or},
    Encoder,
    Reg::{Ax, Dx},
    Shift,
};
use fyrun_types::VmmError;

impl Encoder {
    pub(crate) fn neon_ext(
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
        if w & 0xffe0_8400 == 0x6e00_0400 {
            return self.neon_ins_elem(pc, w, rd, rn);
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

    fn neon_ins_elem(&mut self, pc: u64, w: u32, rd: u8, rn: u8) -> Result<bool, VmmError> {
        let imm5 = (w >> 16) as u8 & 31;
        let tz = imm5.trailing_zeros() as u8;
        if tz > 3 {
            return Ok(false);
        }
        let width = 8u8 << tz;
        let dst = imm5 >> (tz + 1);
        let src = ((w >> 11) as u8 & 15) >> tz;
        self.guard_fp(pc, w)?;
        if rd == rn && dst == src {
            return Ok(true);
        }
        self.read_vector(X0, rd);
        if rd == rn && width == 32 && self.simd.sse41 {
            self.insertps_sse41(X0, X0, (src << 6) | (dst << 4));
            self.write_vector(rd);
            return Ok(true);
        }
        self.read_vector(X1, rn);
        match width {
            64 => match (dst, src) {
                (0, 0) => self.movsd(X0, X1),
                (0, 1) => {
                    self.shufpd(X1, X0, 0x03);
                    self.movdqa(X0, X1);
                }
                _ => self.shufpd(X0, X1, src << 1),
            },
            32 if self.simd.sse41 => self.insertps_sse41(X0, X1, (src << 6) | (dst << 4)),
            32 => {
                if src != 0 {
                    self.pshufd(X1, X1, src);
                }
                let swap = match dst {
                    1 => 0xe1,
                    2 => 0xc6,
                    3 => 0x27,
                    _ => 0,
                };
                if swap != 0 {
                    self.pshufd(X0, X0, swap);
                }
                self.movss(X0, X1);
                if swap != 0 {
                    self.pshufd(X0, X0, swap);
                }
            }
            16 => {
                self.pextrw(Ax, X1, src);
                self.pinsrw(X0, Ax, dst);
            }
            _ => {
                if self.simd.sse41 {
                    self.pextrb_sse41(Ax, X1, src);
                    self.pinsrb_sse41(X0, Ax, dst);
                } else {
                    self.pextrw(Ax, X1, src / 2);
                    if src & 1 != 0 {
                        self.shift(Shift::Shr, Ax, 8, false);
                    } else {
                        self.immediate(And, Ax, 0xff);
                    }
                    self.pextrw(Dx, X0, dst / 2);
                    if dst & 1 != 0 {
                        self.immediate(And, Dx, 0x00ff);
                        self.shift(Shift::Shl, Ax, 8, false);
                    } else {
                        self.immediate(And, Dx, 0xff00);
                    }
                    self.alu(Or, Dx, Ax, false);
                    self.pinsrw(X0, Dx, dst / 2);
                }
            }
        }
        self.write_vector(rd);
        Ok(true)
    }
}

#[cfg(test)]
mod tests {
    use super::Encoder;
    use crate::{LeasedRam, Tier1JitEngine};
    use fyrun_arm64::{CpuState, Interpreter, TranslationMode, decode, default_macos_config};
    use fyrun_memory::GuestMemoryManager;
    use fyrun_types::{Gpa, GuestMemory, HostSimdCap, MemoryLayout, VmmError};

    fn ins_word(tz: u32, dst: u32, src: u32, rn: u32, rd: u32, low_imm4: u32) -> u32 {
        let imm5 = (dst << (tz + 1)) | (1 << tz);
        let imm4 = (src << tz) | (low_imm4 & ((1 << tz) - 1));
        0x6e00_0400 | (imm5 << 16) | (imm4 << 11) | (rn << 5) | rd
    }

    fn base_state() -> CpuState {
        let mut cpu = CpuState::default();
        cpu.sys.cpacr_el1 = 3 << 20;
        cpu.v = std::array::from_fn(|i| {
            let lo = 0x0123_4567_89ab_cdefu64
                .wrapping_add((i as u64).wrapping_mul(0x1111_2223_3334_4445));
            let hi = 0xfedc_ba98_7654_3210u64
                .wrapping_sub((i as u64).wrapping_mul(0x0706_0504_0302_0109));
            u128::from(lo) | (u128::from(hi) << 64)
        });
        cpu
    }

    fn parity(words: &[u32], cpu: CpuState) -> Result<(), VmmError> {
        let cfg = default_macos_config();
        let mem = GuestMemoryManager::new_ram(MemoryLayout::linux_default(), 4096)?;
        let code: Vec<_> = words.iter().flat_map(|w| w.to_le_bytes()).collect();
        mem.write_gpa(Gpa(0), &code)?;
        let ram = || LeasedRam::new(&mem, Gpa(0), 4096);
        let budget = words.len() as u64;
        let mut vm = Interpreter::new_with_pauth(cfg, TranslationMode::SoftTlb, ram()?, 0)?;
        vm.replace_state(cpu.clone())?;
        let outcome = vm.run(budget)?;
        let trapped = cpu.sys.cpacr_el1 == 0;
        for cap in [HostSimdCap::Auto, HostSimdCap::Sse2] {
            let mut jit = Tier1JitEngine::with_arena(cfg, ram()?, 0, 65536)?;
            jit.set_host_simd_cap(cap);
            jit.replace_state(cpu.clone())?;
            assert_eq!(outcome, jit.run(budget)?, "{words:x?} {cap:?}");
            assert_eq!(vm.state(), jit.state(), "{words:x?} {cap:?}");
            let stats = jit.stats();
            assert_eq!(stats.slow_steps, u64::from(trapped), "{words:x?} {cap:?}");
            if !trapped {
                assert_eq!(stats.native_retired, budget, "{words:x?} {cap:?}");
            }
        }
        Ok(())
    }

    #[test]
    fn ins_elem_all_widths_lanes_and_aliasing() -> Result<(), VmmError> {
        for tz in 0..=3 {
            let max = (16u32 >> tz) - 1;
            let mid = max / 2;
            let pairs = [
                (0, 0),
                (0, max),
                (max, 0),
                (max, max),
                (mid, mid),
                (1, 0),
                (0, 1),
            ];
            let low_mask = (1u32 << tz) - 1;
            let mut words = Vec::new();
            for (dst, src) in pairs {
                let dst = dst.min(max);
                let src = src.min(max);
                // Distinct registers with non-zero ignored imm4 bits below tz.
                words.push(ins_word(tz, dst, src, 2, 10, low_mask));
                // Self-aliasing (rd == rn).
                words.push(ins_word(tz, dst, src, 5, 5, low_mask));
            }
            // High-register aliasing and non-zero cache pressure.
            words.push(ins_word(tz, max, 0, 31, 30, 0));
            words.push(ins_word(tz, 0, max, 19, 19, 0));
            parity(&words, base_state())?;
        }
        Ok(())
    }

    #[test]
    fn ins_elem_openblas_sgemm_oncopy_transpose() -> Result<(), VmmError> {
        let mut words = Vec::with_capacity(16);
        for dst in 0..4u32 {
            for src in 0..4u32 {
                // INS V(8+src).S[dst], V(dst).S[src] covering 0x6e040408..0x6e1c646b.
                words.push(ins_word(2, dst, src, dst, 8 + src, 0));
            }
        }
        assert_eq!(words[0], 0x6e04_0408);
        assert_eq!(words[15], 0x6e1c_646b);
        parity(&words, base_state())
    }

    #[test]
    fn ins_elem_fp_disabled_and_scalar_dup_excluded() -> Result<(), VmmError> {
        for word in [
            ins_word(0, 3, 7, 1, 2, 0),
            ins_word(1, 2, 5, 4, 4, 1),
            0x6e04_0408,
            ins_word(3, 1, 0, 6, 7, 3),
            // Self no-op (rd == rn && dst == src) must still trap when FP is disabled.
            ins_word(2, 1, 1, 9, 9, 0),
        ] {
            let mut cpu = base_state();
            cpu.sys.cpacr_el1 = 0;
            parity(&[word], cpu)?;
        }
        // ScalarDup (0x5e00_0400) must not be lowered by InsElem.
        let scalar_dup = 0x5e04_0408;
        assert!(decode(scalar_dup).is_ok());
        let mut enc = Encoder::default();
        assert!(!enc.neon_ext(0, scalar_dup, 8, 0, 0)?);
        Ok(())
    }

    #[test]
    fn ins_elem_emits_sse41_when_available() -> Result<(), VmmError> {
        if !is_x86_feature_detected!("sse4.1") {
            return Ok(());
        }
        let simd = crate::probe::Simd::detect(HostSimdCap::Auto);
        let mut enc = Encoder {
            checked_fp: true,
            simd,
            ..Encoder::default()
        };
        assert!(enc.neon_ext(0, 0x6e04_0408, 8, 0, 0)?);
        assert!(
            enc.bytes.windows(4).any(|b| b == [0x66, 0x0f, 0x3a, 0x21]),
            "expected INSERTPS for .S InsElem on SSE4.1 host"
        );
        let mut enc_b = Encoder {
            checked_fp: true,
            simd,
            ..Encoder::default()
        };
        assert!(enc_b.neon_ext(0, ins_word(0, 5, 9, 1, 2, 0), 2, 1, 0)?);
        assert!(
            enc_b
                .bytes
                .windows(4)
                .any(|b| b == [0x66, 0x0f, 0x3a, 0x14])
        );
        assert!(
            enc_b
                .bytes
                .windows(4)
                .any(|b| b == [0x66, 0x0f, 0x3a, 0x20])
        );
        Ok(())
    }
}
