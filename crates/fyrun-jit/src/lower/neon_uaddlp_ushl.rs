//! Native x86-64 lowering for ARM64 NEON `UADDLP` and vector `USHL`.
//!
//! Both helpers expect `guard_fp` to have run, `Vn` loaded in `X0`, and leave
//! their result in `X0` for the caller's `store_result(rd, q)` (which zeroes
//! the upper 64 bits on `Q == 0`).
use crate::emit::sse::Xmm::{X0, X1, X2, X3, X4, X5};
use crate::emit::x64::{
    Alu::{And, Cmp, Or, Xor},
    Cc, Encoder,
    Reg::{Ax, Cx, Dx, R8, R9, R11},
    Shift,
};

impl Encoder {
    /// ARM64 `UADDLP`: add adjacent unsigned `bits`-wide pairs into `2 * bits` lanes.
    /// Pure SSE2: shift each element into its zero-extended double-width lane and add.
    pub(crate) fn uaddlp(&mut self, bits: u8) {
        self.movdqa(X1, X0);
        self.psll_imm(2 * bits, X0, bits);
        self.psrl_imm(2 * bits, X1, bits);
        self.psrl_imm(2 * bits, X0, bits);
        self.padd(2 * bits, X0, X1);
    }

    /// ARM64 vector `USHL Vd.<T>, Vn.<T>, Vm.<T>`.
    /// Uses only the low 8 bits of each `Vm` lane interpreted as a signed `i8` shift.
    pub(crate) fn ushl(&mut self, rm: u8, bits: u8, q: bool) {
        self.read_vector(X1, rm);
        match bits {
            8 if self.simd.ssse3 => self.ushl_bytes_ssse3(),
            8 => self.ushl_bytes_sse2(q),
            16 => self.ushl_words(q),
            32 => self.ushl_dwords(q),
            _ => self.ushl_qwords(),
        }
    }

    /// Branchless SSSE3 byte `USHL` using `((v as u16) * (1 << (s + 8)) >> 8) as u8`.
    /// For `s` in `-7..=7`, `idx = s + 8` is in `1..=15` and `1 << idx` fits in a `u16`.
    /// Out-of-range shifts (`s <= -8` or `s >= 8`) produce multiplier `0`, yielding `0`.
    fn ushl_bytes_ssse3(&mut self) {
        self.borrow_scratch(X3);
        self.borrow_scratch(X4);
        self.borrow_scratch(X5);

        // idx = (s + 8) wrapping u8. Only idx in 1..=15 is non-zero;
        // idx == 0 (s == -8) maps to 0 in both LUTs below.
        self.byte_mask(8);
        self.padd(8, X1, X2);

        // Set bit 7 on any lane with idx >= 16 so PSHUFB zeroes it.
        self.byte_mask(0xf0);
        self.movdqa(X3, X1);
        self.pand(X3, X2);
        self.pxor(X4, X4);
        self.pcmpeq(8, X3, X4);
        self.byte_mask(0x80);
        self.pandn(X3, X2);
        self.por(X1, X3);

        // lo_lut[0..8]  = [0, 2, 4, 8, 16, 32, 64, 128], upper 8 bytes = 0
        // hi_lut[8..16] = [1, 2, 4, 8, 16, 32, 64, 128], lower 8 bytes = 0
        self.imm(Ax, 0x8040_2010_0804_0200);
        self.movq_to_xmm(X2, Ax);
        self.imm(Ax, 0x8040_2010_0804_0201);
        self.movq_to_xmm(X3, Ax);
        self.pslldq(X3, 8);
        self.pshufb(X2, X1); // lo byte of 16-bit multiplier per byte lane
        self.pshufb(X3, X1); // hi byte of 16-bit multiplier per byte lane

        // Assemble 16-bit multipliers for even bytes (X4) and odd bytes (X2).
        self.imm(Ax, 0x00ff_00ff);
        self.splat_gpr(X1, Ax, 32);
        self.movdqa(X4, X2);
        self.pand(X4, X1);
        self.movdqa(X5, X3);
        self.psll_imm(16, X5, 8);
        self.por(X4, X5);

        self.psrl_imm(16, X2, 8);
        self.pandn(X1, X3);
        self.por(X2, X1);

        // Even lanes: (v_even * pow2_even) >> 8.
        self.movdqa(X1, X0);
        self.psll_imm(16, X1, 8);
        self.psrl_imm(16, X1, 8);
        self.pmullw(X4, X1);
        self.psrl_imm(16, X4, 8);

        // Odd lanes: (v_odd * pow2_odd) & 0xff00.
        self.psrl_imm(16, X0, 8);
        self.pmullw(X0, X2);
        self.psrl_imm(16, X0, 8);
        self.psll_imm(16, X0, 8);

        self.por(X0, X4);
    }

    /// Branchless single-lane unsigned variable shift.
    /// Expects zero-extended `value` in `Ax` and raw shift byte in low 8 bits of `Cx`.
    /// Leaves result in `Ax` (zero-extended for `bits == 8, 16, 32`). Clobbers `Cx, Dx, R8, R9`.
    fn ushl_lane(&mut self, bits: u8) {
        let wide = bits == 64;
        // Sign-extend low 8 bits of Cx to i32 (-128..=127).
        self.shift(Shift::Shl, Cx, 24, false);
        self.shift(Shift::Sar, Cx, 24, false);
        // Dx = |shift| in 0..=128 (handles -128 since neg(-128) == +128).
        self.mov(Dx, Cx, false);
        self.neg(Dx, false);
        self.cmov(Cc::Sign, Dx, Cx, false);
        self.mov(R9, Cx, false);
        self.mov(R8, Ax, wide);
        self.mov(Cx, Dx, false);
        self.shift_cl(Shift::Shr, R8, wide);
        self.shift_cl(Shift::Shl, Ax, wide);
        self.test_zero(R9, false);
        self.cmov(Cc::Sign, Ax, R8, wide);
        self.alu(Xor, Dx, Dx, false);
        self.alu_immediate(Cmp, Cx, i32::from(bits), false);
        self.cmov(Cc::AboveEqual, Ax, Dx, wide);
        if bits == 8 {
            self.immediate(And, Ax, 0xff);
        }
    }

    fn ushl_bytes_sse2(&mut self, q: bool) {
        let pairs = if q { 8 } else { 4 };
        for pair in 0..pairs {
            self.pextrw(Ax, X0, pair);
            self.immediate(And, Ax, 0xff);
            self.pextrw(Cx, X1, pair);
            self.ushl_lane(8);
            self.mov(R11, Ax, false);

            self.pextrw(Ax, X0, pair);
            self.shift(Shift::Shr, Ax, 8, false);
            self.pextrw(Cx, X1, pair);
            self.shift(Shift::Shr, Cx, 8, false);
            self.ushl_lane(8);
            self.shift(Shift::Shl, Ax, 8, false);
            self.alu(Or, Ax, R11, false);
            self.pinsrw(X2, Ax, pair);
        }
        self.movdqa(X0, X2);
    }

    fn ushl_words(&mut self, q: bool) {
        let lanes = if q { 8 } else { 4 };
        for lane in 0..lanes {
            self.pextrw(Ax, X0, lane);
            self.pextrw(Cx, X1, lane);
            self.ushl_lane(16);
            self.pinsrw(X2, Ax, lane);
        }
        self.movdqa(X0, X2);
    }

    fn ushl_dwords(&mut self, q: bool) {
        let lanes = if q { 4 } else { 2 };
        if !self.simd.sse41 {
            self.borrow_scratch(X3);
        }
        for lane in 0..lanes {
            self.movd_from_xmm(Ax, X0);
            self.movd_from_xmm(Cx, X1);
            self.ushl_lane(32);
            if lane == 0 {
                self.movd_to_xmm(X2, Ax);
            } else if self.simd.sse41 {
                self.pinsrd(X2, Ax, lane);
            } else {
                self.movd_to_xmm(X3, Ax);
                self.pslldq(X3, lane * 4);
                self.por(X2, X3);
            }
            if lane + 1 < lanes {
                self.psrldq(X0, 4);
                self.psrldq(X1, 4);
            }
        }
        self.movdqa(X0, X2);
    }

    fn ushl_qwords(&mut self) {
        // Only Q == 1 (.2D) is valid for 64-bit vector USHL.
        self.movq_from_xmm(Ax, X0);
        self.movq_from_xmm(Cx, X1);
        self.ushl_lane(64);
        self.movq_to_xmm(X2, Ax);

        self.psrldq(X0, 8);
        self.psrldq(X1, 8);
        self.movq_from_xmm(Ax, X0);
        self.movq_from_xmm(Cx, X1);
        self.ushl_lane(64);
        self.movq_to_xmm(X0, Ax);
        self.punpcklqdq(X2, X0);
        self.movdqa(X0, X2);
    }
}

#[cfg(test)]
mod tests {
    use super::Encoder;
    use crate::{LeasedRam, Tier1JitEngine};
    use fyrun_arm64::{
        CpuState, DecodeFault, Interpreter, TranslationMode, decode, default_macos_config,
    };
    use fyrun_memory::GuestMemoryManager;
    use fyrun_types::{Gpa, GuestMemory, HostSimdCap, MemoryLayout, VmmError};

    const Q: u32 = 1 << 30;
    const DIRTY: u128 = 0xfedc_ba98_7654_3210_0123_4567_89ab_cdef;

    fn uaddlp_word(size: u32, q: bool, rn: u32, rd: u32) -> u32 {
        0x2e20_2800 | (u32::from(q) << 30) | (size << 22) | (rn << 5) | rd
    }

    fn ushl_word(size: u32, q: bool, rm: u32, rn: u32, rd: u32) -> u32 {
        0x2e20_4400 | (u32::from(q) << 30) | (size << 22) | (rm << 16) | (rn << 5) | rd
    }

    fn pack_lanes(bits: u32, vals: &[u64]) -> u128 {
        let mut out = 0u128;
        let mask = if bits == 64 {
            u64::MAX
        } else {
            (1u64 << bits) - 1
        };
        for (i, &v) in vals.iter().enumerate() {
            out |= u128::from(v & mask) << (i as u32 * bits);
        }
        out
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
    fn uaddlp_all_shapes_max_aliasing_zeroing_and_trap() -> Result<(), VmmError> {
        for (size, bits) in [(0u32, 8u32), (1, 16), (2, 32)] {
            let max = (1u64 << bits) - 1;
            for q in [false, true] {
                let mut cpu = CpuState::default();
                cpu.sys.cpacr_el1 = 3 << 20;
                cpu.v = [DIRTY; 32];
                // All 1s tests unsigned widening carry: 0xff + 0xff = 0x1fe, etc.
                cpu.v[1] = u128::MAX;
                // Dirty high half must never contribute on Q == 0.
                cpu.v[2] = u128::MAX << 64;
                let lanes = (if q { 128 } else { 64 }) / bits as usize;
                let mixed: Vec<u64> = [0, 1, max, 0, 1, max, max, 1, max, max, 2, max - 1]
                    .into_iter()
                    .cycle()
                    .take(lanes)
                    .collect();
                cpu.v[3] = pack_lanes(bits, &mixed);
                if !q {
                    cpu.v[3] |= u128::MAX << 64;
                }
                cpu.v[4] = DIRTY;
                let words = [
                    uaddlp_word(size, q, 1, 1),  // rd == rn, max unsigned carry
                    uaddlp_word(size, q, 2, 31), // dirty high source into dirty dst
                    uaddlp_word(size, q, 3, 10), // mixed values
                    uaddlp_word(size, q, 4, 4),  // in-place mixed
                ];
                parity(&words, cpu.clone())?;

                // CPACR_EL1 == 0 must trap identically to interpreter.
                cpu.sys.cpacr_el1 = 0;
                parity(&[uaddlp_word(size, q, 1, 5)], cpu)?;
            }
            // Reserved size == 3 must stay unimplemented / unlowered.
            for q in [0, Q] {
                let reserved = 0x2ee0_2800 | q;
                assert!(decode(reserved).is_err());
                assert!(!Encoder::default().neon_ext(0, reserved, 0, 0, 0)?);
            }
        }
        Ok(())
    }

    #[test]
    fn ushl_all_shapes_shifts_aliasing_zeroing_and_trap() -> Result<(), VmmError> {
        let shifts: &[i8] = &[
            0, 1, 7, 8, 15, 16, 31, 32, 63, 64, 127, -1, -7, -8, -15, -16, -31, -32, -63, -64, -128,
        ];
        let shapes = [
            (0u32, 8u32, false),
            (0, 8, true),
            (1, 16, false),
            (1, 16, true),
            (2, 32, false),
            (2, 32, true),
            (3, 64, true),
        ];
        for (size, bits, q) in shapes {
            let lanes = (if q { 128 } else { 64 }) / bits as usize;
            let full_mask = if bits == 64 {
                u64::MAX
            } else {
                (1u64 << bits) - 1
            };
            let upper_junk = if bits == 8 { 0 } else { !0xffu64 & full_mask };
            let msb = 1u64 << (bits - 1);
            let sample_vals = [
                full_mask,
                msb,
                1u64,
                0x5a5a_5a5a_5a5a_5a5au64 & full_mask,
                0xa5a5_a5a5_a5a5_a5a5u64 & full_mask,
                msb | 1,
                msb - 1,
                0u64,
            ];
            for (chunk_idx, chunk) in shifts.chunks(lanes).enumerate() {
                let mut padded_sh: Vec<u64> = chunk
                    .iter()
                    .map(|&s| u64::from(s as u8) | upper_junk)
                    .collect();
                padded_sh.resize(lanes, u64::from(0x80u8) | upper_junk);
                let vals: Vec<u64> = (0..lanes)
                    .map(|i| sample_vals[(chunk_idx * lanes + i) % sample_vals.len()])
                    .collect();

                let mut cpu = CpuState::default();
                cpu.sys.cpacr_el1 = 3 << 20;
                cpu.v = [DIRTY; 32];
                cpu.v[1] = pack_lanes(bits, &vals);
                cpu.v[2] = pack_lanes(bits, &padded_sh);
                cpu.v[3] = cpu.v[1];
                cpu.v[4] = cpu.v[2];
                if !q {
                    cpu.v[1] |= 0xaaaa_bbbb_cccc_dddd_u128 << 64;
                    cpu.v[2] |= 0xdead_beef_cafe_babe_u128 << 64;
                }
                let words = [
                    ushl_word(size, q, 2, 1, 10), // distinct regs
                    ushl_word(size, q, 2, 3, 3),  // rd == rn
                    ushl_word(size, q, 4, 1, 4),  // rd == rm
                    ushl_word(size, q, 5, 5, 11), // rn == rm
                    ushl_word(size, q, 6, 6, 6),  // rd == rn == rm
                ];
                parity(&words, cpu.clone())?;

                // CPACR_EL1 == 0 must trap identically to interpreter.
                cpu.sys.cpacr_el1 = 0;
                parity(&[ushl_word(size, q, 2, 1, 10)], cpu)?;
            }
        }
        // Invalid Q == 0, size == 3 vector USHL must stay undefined/unlowered.
        let invalid = 0x2ee0_4400;
        assert_eq!(decode(invalid), Err(DecodeFault::Undefined));
        assert!(!Encoder::default().neon_ext(0, invalid, 0, 0, 0)?);
        // Scalar USHL (0x7ee0_4400) must not be lowered by vector USHL.
        let scalar_ushl = 0x7ee0_4400;
        assert!(!Encoder::default().neon_ext(0, scalar_ushl, 0, 0, 0)?);
        // SSHL (0x0e20_4400) must not be lowered by USHL.
        assert!(!Encoder::default().neon_ext(0, 0x0e20_4400, 0, 0, 0)?);
        Ok(())
    }

    #[test]
    fn ushl_bytes_exhaustive_edge_shifts() -> Result<(), VmmError> {
        // Test all 256 possible signed i8 shifts across representative byte values.
        let vals: [u8; 16] = [
            0x00, 0x01, 0x02, 0x0f, 0x10, 0x55, 0x7f, 0x80, 0x81, 0xaa, 0xc3, 0xf0, 0xfe, 0xff,
            0x3c, 0x99,
        ];
        for start in (0..256usize).step_by(16) {
            let mut cpu = CpuState::default();
            cpu.sys.cpacr_el1 = 3 << 20;
            cpu.v = [DIRTY; 32];
            cpu.v[0] = u128::from_le_bytes(vals);
            cpu.v[1] = u128::from_le_bytes(std::array::from_fn(|i| (start + i) as u8));
            // Also warm X3..X5 cache slots before SSSE3 borrows them.
            parity(
                &[
                    0x2e20_5bff | Q,
                    ushl_word(0, true, 1, 0, 2),
                    ushl_word(0, false, 1, 0, 3),
                ],
                cpu,
            )?;
        }
        Ok(())
    }

    #[test]
    fn macos_26b131_hot_four_op_sequence() -> Result<(), VmmError> {
        // Exact macOS 26B131 hot words:
        // 0x2e284401: ushl   v1.8b, v0.8b, v8.8b
        // 0x2e202821: uaddlp v1.4h, v1.8b
        // 0x2e602821: uaddlp v1.2s, v1.4h
        // 0x2ea02821: uaddlp v1.1d, v1.2s
        let words = [0x2e28_4401, 0x2e20_2821, 0x2e60_2821, 0x2ea0_2821];
        for (v0, v8) in [
            (u128::MAX, 0x0001_0708_fffe_f9f8_u128 | (DIRTY << 64)),
            (
                0x80ff_7f01_00aa_55c3_u128 | (u128::MAX << 64),
                0x0000_0000_0000_0000_u128,
            ),
            (
                DIRTY,
                0x807f_08f8_07f9_01ff_u128 | (0xdead_beef_cafe_babe_u128 << 64),
            ),
        ] {
            let mut cpu = CpuState::default();
            cpu.sys.cpacr_el1 = 3 << 20;
            cpu.v = [DIRTY; 32];
            cpu.v[0] = v0;
            cpu.v[8] = v8;
            parity(&words, cpu)?;
        }
        Ok(())
    }
}
