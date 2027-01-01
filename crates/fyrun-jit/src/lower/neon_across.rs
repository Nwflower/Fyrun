//! Integer reductions, population count and immediate shifts on validated VectorExt words.
use crate::emit::sse::Xmm::*;
use crate::emit::x64::{Encoder, Reg::Ax};
use fyrun_types::VmmError;

impl Encoder {
    pub(crate) fn reduce_lanes(&mut self, bits: u8, q: bool, mut merge: impl FnMut(&mut Self)) {
        // Only the low half of each merge feeds the next step. Starting at
        // four bytes for D forms excludes the entire inactive high qword.
        let mut half = if q { 8 } else { 4 };
        while half >= bits / 8 {
            self.movdqa(X1, X0);
            self.psrldq(X1, half);
            merge(self);
            half /= 2;
        }
        self.pslldq(X0, 16 - bits / 8);
        self.psrldq(X0, 16 - bits / 8);
    }

    // Bias once per reduction to use SSE2's unsigned byte / signed word
    // extrema and signed dword comparison for the opposite signedness.
    fn bias_extrema(&mut self, bits: u8, signed: bool) -> bool {
        let bias = !self.simd.sse41 && matches!((bits, signed), (8, true) | (16 | 32, false));
        if bias {
            self.imm(Ax, 1 << (bits - 1));
            self.splat_gpr(X2, Ax, bits);
            self.pxor(X0, X2);
        }
        bias
    }

    fn merge_extrema(&mut self, bits: u8, signed: bool, min: bool) {
        match (bits, signed, min) {
            (8, false, true) => self.pminub(X0, X1),
            (8, false, false) => self.pmaxub(X0, X1),
            (16, true, true) => self.pminsw(X0, X1),
            (16, true, false) => self.pmaxsw(X0, X1),
            _ if self.simd.sse41 => self.pminmax_sse41(bits, signed, min, X0, X1),
            _ => {
                // Select X1 iff X0 > X1 for minimum, X1 > X0 for maximum.
                self.movdqa(X2, if min { X0 } else { X1 });
                self.pcmpgt(32, X2, if min { X1 } else { X0 });
                self.pxor(X1, X0);
                self.pand(X1, X2);
                self.pxor(X0, X1);
            }
        }
    }

    pub(super) fn pair_extrema(&mut self, bits: u8, signed: bool, min: bool) {
        let bias = self.bias_extrema(bits, signed);
        if bias {
            self.pxor(X1, X2);
        }
        self.merge_extrema(bits, signed ^ bias, min);
        if bias {
            if bits == 32 {
                // The dword selection above used X2 as scratch.
                self.splat_gpr(X2, Ax, bits);
            }
            self.pxor(X0, X2);
        }
    }

    pub(crate) fn extrema_across(&mut self, bits: u8, q: bool, signed: bool, min: bool) {
        let bias = self.bias_extrema(bits, signed);
        self.reduce_lanes(bits, q, |e| e.merge_extrema(bits, signed ^ bias, min));
        if bias {
            // Ax still holds just the sign bit of the scalar lane.
            self.movd_to_xmm(X1, Ax);
            self.pxor(X0, X1);
        }
    }

    pub(crate) fn byte_mask(&mut self, mask: u8) {
        self.imm(Ax, u64::from(u32::from_ne_bytes([mask; 4])));
        self.splat_gpr(X2, Ax, 32);
    }

    pub(crate) fn count_bytes(&mut self) {
        if self.simd.ssse3 {
            self.borrow_scratch(X3);
            self.byte_mask(0x0f);
            self.movdqa(X1, X0);
            self.psrl_imm(16, X1, 4);
            self.pand(X0, X2);
            self.pand(X1, X2);
            self.imm(Ax, 0x0302_0201_0201_0100);
            self.movq_to_xmm(X2, Ax);
            self.imm(Ax, 0x0403_0302_0302_0201);
            self.movq_to_xmm(X3, Ax);
            self.punpcklqdq(X2, X3);
            self.movdqa(X3, X2);
            self.pshufb(X2, X0);
            self.pshufb(X3, X1);
            self.movdqa(X0, X2);
            self.padd(8, X0, X3);
        } else {
            // SWAR: sum bits in pairs, then nibbles, then bytes. Each
            // mask also removes bits shifted in from the neighbouring byte.
            self.movdqa(X1, X0);
            self.psrl_imm(16, X1, 1);
            self.byte_mask(0x55);
            self.pand(X1, X2);
            self.psub(8, X0, X1);
            self.movdqa(X1, X0);
            self.psrl_imm(16, X1, 2);
            self.byte_mask(0x33);
            self.pand(X1, X2);
            self.pand(X0, X2);
            self.padd(8, X0, X1);
            self.movdqa(X1, X0);
            self.psrl_imm(16, X1, 4);
            self.padd(8, X0, X1);
            self.byte_mask(0x0f);
            self.pand(X0, X2);
        }
    }

    // Plain vector SHL/SSHR/USHR are VectorOp, handled by Encoder::neon.
    // VectorExt adds their scalar D forms and scalar/vector SSRA/USRA.
    pub(crate) fn neon_shift_ext(
        &mut self,
        pc: u64,
        w: u32,
        rd: u8,
        rn: u8,
    ) -> Result<bool, VmmError> {
        let scalar = w & (1 << 28) != 0;
        let q = w & (1 << 30) != 0;
        let imm = (w >> 16) as u8 & 127;
        if imm < 8 {
            // immh == 0 selects modified immediates, including ORR/BIC.
            return Ok(false);
        }
        let bits = 1u8 << imm.ilog2();
        if (scalar && bits != 64) || (bits == 64 && !q) {
            return Ok(false);
        }
        let unsigned = w & (1 << 29) != 0;
        let opcode = (w >> 11) & 31;
        let accumulate = match opcode {
            0b00010 => true,
            0b00000 if scalar => false,
            0b01010 if scalar && !unsigned => false,
            _ => return Ok(false),
        };
        self.guard_fp(pc, w)?;
        self.read_vector(X0, rn);
        let left = imm - bits;
        if opcode == 0b01010 {
            self.psll_imm(64, X0, left);
        } else {
            self.shift_right(bits, bits - left, unsigned);
        }
        if accumulate {
            self.read_vector(X1, rd);
            self.padd(bits, X0, X1);
        }
        self.store_result(rd, q && !scalar);
        Ok(true)
    }

    fn shift_right(&mut self, bits: u8, shift: u8, unsigned: bool) {
        match (bits, unsigned) {
            (8, false) => {
                // Duplicate each byte into the sign position of a word.
                // PSRAW saturates at 15, so SSHR #8 also yields the sign.
                self.movdqa(X1, X0);
                self.punpcklbw(X0, X0);
                self.punpckhbw(X1, X1);
                self.psra_imm(16, X0, shift + 8);
                self.psra_imm(16, X1, shift + 8);
                self.pack_signed(8, X0, X1);
            }
            (8, true) => {
                self.psrl_imm(16, X0, shift);
                self.byte_mask((0xffu16 >> shift) as u8);
                self.pand(X0, X2);
            }
            (_, true) => self.psrl_imm(bits, X0, shift),
            (64, false) => {
                // Replicate the high dword sign of each qword. For #64 the
                // logical shift clears X0 and the entire sign mask survives.
                self.pshufd(X1, X0, 0xf5);
                self.psra_imm(32, X1, 31);
                self.psll_imm(64, X1, 64 - shift);
                self.psrl_imm(64, X0, shift);
                self.por(X0, X1);
            }
            _ => self.psra_imm(bits, X0, shift),
        }
    }
}

#[cfg(test)]
mod tests {
    use crate::{LeasedRam, Tier1JitEngine};
    use fyrun_arm64::{
        CpuState, DecodeFault, Interpreter, TranslationMode, decode, default_macos_config,
    };
    use fyrun_memory::GuestMemoryManager;
    use fyrun_types::{Gpa, GuestMemory, HostSimdCap, MemoryLayout, VmmError};

    const Q: u32 = 1 << 30;
    const U: u32 = 1 << 29;
    const SCALAR: u32 = 1 << 28;
    const MIXED: u128 = 0x7fff_0000_8000_ffff_80ff_7f01_7ffe_0081;

    fn state() -> CpuState {
        let mut cpu = CpuState::default();
        cpu.sys.cpacr_el1 = 3 << 20;
        cpu.fpsr = 1 << 27;
        cpu.v = std::array::from_fn(|i| MIXED.rotate_left(i as u32 * 7));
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
        for cap in [HostSimdCap::Auto, HostSimdCap::Sse2] {
            let mut jit = Tier1JitEngine::with_arena(cfg, ram()?, 0, 65536)?;
            jit.set_host_simd_cap(cap);
            jit.replace_state(cpu.clone())?;
            assert_eq!(outcome, jit.run(budget)?, "{words:x?} {cap:?}");
            assert_eq!(vm.state(), jit.state(), "{words:x?} {cap:?}");
            let stats = jit.stats();
            let trapped = cpu.sys.cpacr_el1 == 0;
            assert_eq!(stats.slow_steps, u64::from(trapped), "{words:x?} {cap:?}");
            if !trapped {
                assert_eq!(stats.native_retired, budget, "{words:x?} {cap:?}");
            }
        }
        Ok(())
    }

    #[test]
    fn macos_hot_words_and_fp_guard() -> Result<(), VmmError> {
        for word in [
            0x6e31_a801,
            0x6e31_a820,
            0x6e31_a821,
            0x6e31_a800,
            0x0e20_5863,
            0x2f30_1603,
            0x2f21_1464,
            0x2f21_1401,
            0x2f30_14e0,
            0x2f30_14e3,
            0x6f21_1486,
            0x6f30_1606,
        ] {
            parity(&[word], state())?;
        }
        for word in [0x6e31_a801, 0x0e20_5863, 0x2f30_1603, 0x5f40_5401] {
            let mut cpu = state();
            cpu.sys.cpacr_el1 = 0;
            parity(&[word], cpu)?;
        }
        Ok(())
    }

    #[test]
    fn widening_accumulates_both_halves_overflow_and_aliasing() -> Result<(), VmmError> {
        for size in 0..=2 {
            for form in [0, Q, U, U | Q] {
                let mlal = 0x0e20_8000 | form | (size << 22);
                let adalp = 0x0e20_6800 | form | (size << 22);
                let mut cpu = state();
                cpu.v[0] = u128::MAX;
                cpu.v[1] = 0x8000_0000_ffff_ffff_7fff_ffff_8000_0001;
                cpu.v[2] = 0x8000_0000_0000_0002_8000_0000_ffff_ffff;
                cpu.v[3] = cpu.v[1];
                cpu.v[4] = cpu.v[2];
                cpu.v[5] = u128::MAX;
                cpu.v[6] = 0x0101_0101_0101_0101_0101_0101_0101_0101;
                cpu.v[7] = u128::MAX;
                parity(
                    &[
                        0x6e20_5bff, // Dirty X3 before signed SSE2 multiplication borrows it.
                        mlal | (6 << 16) | (6 << 5),
                        mlal | (2 << 16) | (1 << 5) | 10,
                        mlal | (2 << 16) | (3 << 5) | 3,
                        mlal | (4 << 16) | (1 << 5) | 4,
                        mlal | (5 << 16) | (5 << 5) | 5,
                        adalp | (6 << 5) | 7,
                        adalp | (1 << 5) | 1,
                        adalp | (2 << 5) | 11,
                        adalp | (31 << 5) | 31,
                    ],
                    cpu,
                )?;
            }
        }
        Ok(())
    }

    #[test]
    fn pairwise_extrema_and_addp_lane_order_and_wrap() -> Result<(), VmmError> {
        for base in [
            0x0e20_a400,
            0x2e20_a400,
            0x0e20_ac00,
            0x2e20_ac00,
            0x0e20_bc00,
        ] {
            for q in [0, Q] {
                for size in 0..=3 {
                    let op = base | q | (size << 22);
                    if size == 3 && (base != 0x0e20_bc00 || q == 0) {
                        assert_eq!(decode(op), Err(DecodeFault::Undefined));
                        continue;
                    }
                    let mut cpu = state();
                    cpu.v[0] = u128::MAX;
                    cpu.v[1] = 0x0000_0001_ffff_ffff_8000_0000_7fff_ffff;
                    cpu.v[2] = 0x7fff_0000_8000_ffff_0000_0000_ffff_fffe;
                    parity(
                        &[
                            op | (1 << 16) | (1 << 5) | 4,
                            op | (2 << 16) | (1 << 5) | 10,
                            op | (2 << 16) | (1 << 5) | 2,
                            op | (3 << 16) | (1 << 5) | 1,
                            op,
                        ],
                        cpu,
                    )?;
                }
            }
        }
        let mut cpu = state();
        cpu.v[0] = u128::MAX;
        cpu.v[1] = (1 << 64) | u128::from(u64::MAX);
        parity(&[0x5ef1_b800, 0x5ef1_b83f, 0x5ef1_b842], cpu)
    }

    #[test]
    fn compare_zero_all_conditions_vector_and_scalar() -> Result<(), VmmError> {
        for base in [
            0x0e20_9800,
            0x0e20_a800,
            0x2e20_8800,
            0x0e20_8800,
            0x2e20_9800,
        ] {
            for (size, form) in [
                (0, 0),
                (0, Q),
                (1, 0),
                (1, Q),
                (2, 0),
                (2, Q),
                (3, Q),
                (3, Q | SCALAR),
            ] {
                let op = base | form | (size << 22);
                let mut cpu = state();
                cpu.v[0] = 0;
                cpu.v[1] = 0x0000_0000_0000_0001_8000_0000_0000_0000;
                cpu.v[2] = 0xffff_ffff_ffff_ffff_0000_0001_0000_0000;
                cpu.v[3] = 0x8000_0000_0000_0000_0000_0000_0000_0000;
                parity(&[op, op | 33, op | 66, op | 99, op | (4 << 5) | 31], cpu)?;
            }
            assert_eq!(decode(base | (3 << 22)), Err(DecodeFault::Undefined));
        }
        Ok(())
    }

    #[test]
    fn pairwise_and_compare_fp_guard() -> Result<(), VmmError> {
        for word in [
            0x2ea2_8020,
            0x6ea2_8020,
            0x6ea0_6820,
            0x2ea1_a424,
            0x4ea0_9863,
            0x5ee0_9820,
            0x5ef1_b800,
            0x4ee2_bc20,
        ] {
            let mut cpu = state();
            cpu.sys.cpacr_el1 = 0;
            parity(&[word], cpu)?;
        }
        Ok(())
    }

    #[test]
    fn extrema_all_shapes_and_dirty_inactive_lanes() -> Result<(), VmmError> {
        for base in [0x0e30_a800, 0x2e30_a800, 0x0e31_a800, 0x2e31_a800] {
            for (size, q) in [(0, 0), (0, Q), (1, 0), (1, Q), (2, Q)] {
                let op = base | (size << 22) | q;
                let bits = 8 << size;
                let sign = 1u128 << (bits - 1);
                let mask = 2 * sign - 1;
                let mut cpu = state();
                cpu.v[16] = sign | ((sign - 1) << bits) | (mask << (128 - bits));
                cpu.v[17] = !cpu.v[16];
                // All active lanes are interior values. Every possible winner
                // from the dirty high half must be ignored on D forms.
                cpu.v[18] = 0x8000_7fff_ffff_0000_1213_3422_1756_3911;
                cpu.v[31] = MIXED;
                parity(
                    &[
                        op | (16 << 5) | 16,
                        op | (17 << 5) | 25,
                        op | (18 << 5) | 18,
                        op | (31 << 5) | 30,
                    ],
                    cpu,
                )?;
            }
            for invalid in [(2 << 22), (3 << 22), (3 << 22) | Q] {
                assert_eq!(decode(base | invalid), Err(DecodeFault::Undefined));
            }
        }
        Ok(())
    }

    #[test]
    fn count_all_bytes_and_preserve_cached_vectors() -> Result<(), VmmError> {
        for q in [0, Q] {
            let mut cpu = state();
            let mut words = Vec::new();
            let bytes = if q == 0 { 8 } else { 16 };
            for (r, reg) in cpu.v.iter_mut().take(256 / bytes).enumerate() {
                let value = u128::from_le_bytes(std::array::from_fn(|i| (r * bytes + i) as u8));
                *reg = if q == 0 {
                    value | (u128::MAX << 64)
                } else {
                    value
                };
                words.push(0x0e20_5800 | q | (r as u32 * 33));
            }
            parity(&words, cpu)?;
            // NOT dirties the first cache slot before SSSE3 borrows X3.
            parity(&[0x2e20_5bff | q, 0x0e20_5bf0 | q], state())?;
        }
        Ok(())
    }

    #[test]
    fn shift_dispatch_excludes_modified_immediates_rounding_and_insert() -> Result<(), VmmError> {
        for word in [
            0x0f00_1400, // ORR
            0x2f00_1400, // BIC
            0x2f30_3400, // URSRA
            0x5f40_2400, // scalar SRSHR
            0x7f40_5400, // scalar SLI
        ] {
            assert!(decode(word).is_ok());
            let mut encoder = super::Encoder::default();
            assert!(!encoder.neon_ext(0, word, 0, 0, 0)?);
            assert!(encoder.bytes.is_empty());
        }
        Ok(())
    }

    #[test]
    fn immediate_shifts_and_wrapping_accumulates() -> Result<(), VmmError> {
        for (bits, form) in [
            (8, 0),
            (8, Q),
            (16, 0),
            (16, Q),
            (32, 0),
            (32, Q),
            (64, Q),
            (64, Q | SCALAR),
        ] {
            for op in [0x5400, 0x0400, U | 0x0400, 0x1400, U | 0x1400] {
                let amounts = if op == 0x5400 {
                    [0, 1, bits / 2, bits - 1]
                } else {
                    [1, bits / 2, bits - 1, bits]
                };
                let mut cpu = state();
                let mut words = Vec::new();
                for (i, shift) in amounts.into_iter().enumerate() {
                    let imm = if op == 0x5400 {
                        bits + shift
                    } else {
                        2 * bits - shift
                    };
                    let word = 0x0f00_0000 | form | op | (imm << 16);
                    let rd = 16 + i as u32;
                    cpu.v[rd as usize] = MIXED;
                    cpu.v[31 - i] = u128::MAX;
                    cpu.v[i] = !MIXED;
                    words.push(word | (rd << 5) | rd);
                    words.push(word | ((i as u32) << 5) | (31 - i as u32));
                }
                parity(&words, cpu)?;
            }
        }
        for invalid in [0x0f40_1400, 0x5f20_1400, 0x7f20_0400, 0x5f00_1400] {
            assert_eq!(decode(invalid), Err(DecodeFault::Undefined));
        }
        Ok(())
    }
}
