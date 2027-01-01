//! Default-FPCR native subset. An FP operation is speculative until MXCSR
//! and the extra result checks agree that its value and flags can commit.
use crate::abi::*;
use crate::emit::sse::Xmm::{self, *};
use crate::emit::x64::{Alu, Cc, Encoder, Reg::*, Shift};
use crate::xmm_cache::HOST;
use fyrun_arm64::{FloatInsn, FloatOp::*};
use fyrun_types::VmmError;

fn immediate(bits: u8, imm: u8) -> u64 {
    let frac = if bits == 64 { 52 } else { 23 };
    let bias = (1u64 << (bits - frac - 2)) - 1;
    let exponent = if imm & 64 == 0 { bias + 1 } else { bias - 3 };
    (u64::from(imm >> 7) << (bits - 1))
        | ((exponent + u64::from(imm >> 4 & 3)) << frac)
        | (u64::from(imm & 15) << (frac - 4))
}

impl Encoder {
    pub(crate) fn supports_float(&self, i: FloatInsn, word: u32) -> bool {
        if i.bits == 16 {
            return matches!(i.op, Convert)
                && Self::half_conversion(word).is_some()
                && self.simd.f16c;
        }
        match i.op {
            Integral(_) => false,
            ToInt { mode, .. } => mode == 3,
            Fused { .. } => self.simd.fma,
            Convert if Self::half_conversion(word).is_some() => self.simd.f16c,
            _ => true,
        }
    }

    pub(crate) fn guard_control(&mut self, pc: u64, word: u32) -> Result<(), VmmError> {
        self.guard_fp(pc, word)?;
        if !self.checked_fpcr {
            self.checked_fpcr = true;
            self.memory_imm32(Alu::Cmp, CTX, FPCR, 0);
            self.slow_exit(Some(Cc::NotEqual), pc, word);
        }
        Ok(())
    }

    // Save even status bits. The host may have enabled traps, FTZ or DAZ.
    fn save_float_env(&mut self) {
        self.mem(false, &[0x0f, 0xae], 3, CTX, SAVED, false);
        self.mem(false, &[0x0f, 0xae], 2, CTX, CLEAN, false);
    }

    pub(crate) fn begin_float(&mut self) {
        self.save_float_env();
        self.imm(R9, 0);
    }

    fn restore_float_env(&mut self) {
        self.mem(false, &[0x0f, 0xae], 3, CTX, STATUS, false);
        self.mem(false, &[0x0f, 0xae], 2, CTX, SAVED, false);
    }

    pub(crate) fn finish_float(&mut self, pc: u64, word: u32) -> Result<(), VmmError> {
        self.restore_float_env();
        self.commit_float_status(pc, word);
        Ok(())
    }

    fn commit_float_status(&mut self, pc: u64, word: u32) {
        self.load(Dx, CTX, STATUS, 4, false);
        self.mov(Ax, Dx, false);
        // IE, ZE, OE, UE require reference handling. DE is benign with FZ=0.
        self.immediate(Alu::And, Ax, 0x1d);
        self.alu(Alu::Or, Ax, R9, false);
        self.slow_exit(Some(Cc::NotEqual), pc, word);
        // MXCSR.PE -> FPSR.IXC, preserving QC and all earlier sticky bits.
        self.shift(Shift::Shr, Dx, 1, false);
        self.immediate(Alu::And, Dx, 16);
        self.mem(false, &[0x09], Dx as u8, CTX, FPSR, false);
    }

    pub(super) fn begin_float_batch(&mut self, bits: u8) {
        self.borrow_scratch(X14);
        self.borrow_scratch(X15);
        self.save_float_env();
        self.splat_min_normal(bits, X15);
        self.pxor(X14, X14);
    }

    pub(super) fn validate_float_batch_result(&mut self, bits: u8) {
        let prefix = if bits == 64 { 0x66 } else { 0 };
        let avx = self.simd.fma || self.simd.avx2;
        if avx {
            // VPSLLD/Q X2, X0, 1: VEX.vvvv is the destination of this form.
            let op = if bits == 64 { 0x73 } else { 0x72 };
            self.bytes.extend([0xc5, 0xe9, op, 0xf0, 1]);
        } else {
            self.movdqa(X2, X0);
            self.psll_imm(bits, X2, 1);
        }
        self.psrl_imm(bits, X2, 1);
        self.simd_rr(prefix, false, &[0x0f, 0xc2], X2 as u8, X15 as u8);
        self.bytes.push(0); // |result| == MIN_NORMAL
        if avx {
            // VCMPUNORDPS/PD X1, X0, X0: keep the original result in X0.
            self.bytes
                .extend([0xc5, 0xf8 | u8::from(bits == 64), 0xc2, 0xc8, 3]);
        } else {
            self.movdqa(X1, X0);
            self.simd_rr(prefix, false, &[0x0f, 0xc2], X1 as u8, X0 as u8);
            self.bytes.push(3);
        }
        self.por(X14, X2);
        self.por(X14, X1);
    }

    pub(super) fn finish_float_batch(&mut self, pc: u64, word: u32) {
        self.restore_float_env();
        self.pmovmskb(R9, X14);
        self.commit_float_status(pc, word);
    }

    pub(crate) fn fp_rr(&mut self, i: FloatInsn, op: u8, dst: Xmm, src: Xmm) {
        let prefix = match (i.lanes == 1, i.bits) {
            (true, 32) => 0xf3,
            (true, _) => 0xf2,
            (false, 64) => 0x66,
            _ => 0,
        };
        if self.simd.avx2 && matches!(op, 0x58 | 0x59 | 0x5c..=0x5f) {
            // VEX.128 merge source is the old destination, including SS/SD.
            let pp = match prefix {
                0x66 => 1,
                0xf3 => 2,
                0xf2 => 3,
                _ => 0,
            };
            self.bytes.extend([0xc5, (0xf8 ^ ((dst as u8) << 3)) | pp]);
        } else {
            if prefix != 0 {
                self.bytes.push(prefix);
            }
            self.bytes.push(0x0f);
        }
        self.bytes
            .extend([op, 0xc0 | ((dst as u8) << 3) | src as u8]);
    }

    pub(crate) fn fp_source(&mut self, dst: Xmm, i: FloatInsn, guest: u8) {
        self.fp_source_in::<{ HOST.len() }>(dst, i, guest);
    }

    pub(super) fn fp_source_in<const N: usize>(&mut self, dst: Xmm, i: FloatInsn, guest: u8) {
        self.read_vector_in::<N>(dst, guest);
        if i.bits == 32 && i.lanes == 2 {
            // D forms execute two copies of the active pair. Padding with
            // zero would synthesize invalid 0/0 on a valid two-lane divide.
            self.punpcklqdq(dst, dst);
        }
    }

    fn compare(&mut self, double: bool) {
        if double {
            self.bytes.push(0x66);
        }
        // COMIS[S/D] raises masked invalid even on qNaN. Reference handles unordered.
        self.bytes.extend([0x0f, 0x2f, 0xc1]);
        self.imm(R8, 0x100);
        self.imm(Ax, 0x10100);
        self.imm(Dx, 0x1000000);
        self.cmov(Cc::Equal, R8, Ax, false);
        self.cmov(Cc::Below, R8, Dx, false);
    }

    pub(crate) fn fused(&mut self, i: FloatInsn, opcode: u8) {
        // FMA3 X0,X1,X2. VEX.W selects double, opcode bit 0 selects scalar.
        let op = opcode | u8::from(i.lanes == 1);
        let vex = if i.bits == 64 { 0xf1 } else { 0x71 };
        self.bytes.extend([0xc4, 0xe2, vex, op, 0xc2]);
    }

    pub(crate) fn validate_result(&mut self, i: FloatInsn) {
        if matches!(i.op, Mul | NegMul | Div | Fused { .. } | Convert) {
            // ARM detects tininess before rounding. A tiny inexact result
            // rounded up to MIN_NORMAL may lack x86 UE. Retry that boundary.
            self.movdqa(X2, X0);
            self.psll_imm(i.bits, X2, 1);
            self.psrl_imm(i.bits, X2, 1);
            self.splat_min_normal(i.bits, X1);
            self.fp_rr(i, 0xc2, X2, X1);
            self.bytes.push(0); // |result| == MIN_NORMAL
            // MUL and FMA propagate every input NaN to the result. Compare
            // against the finite constant to catch all payloads in one pass.
            self.fp_rr(i, 0xc2, X1, X0);
            self.bytes.push(3); // CMPUNORDPS/PD/SS/SD
            self.por(X2, X1);
            self.reject_mask(i, X2);
        } else {
            // Signaling LT on the result catches quiet NaNs too.
            self.movdqa(X2, X0);
            self.fp_rr(i, 0xc2, X2, X0);
            self.bytes.push(1);
        }
    }

    fn splat_min_normal(&mut self, bits: u8, dst: Xmm) {
        self.imm(Ax, if bits == 64 { 1 << 52 } else { 1 << 23 });
        self.splat_gpr(dst, Ax, bits);
    }

    fn reject_mask(&mut self, i: FloatInsn, mask: Xmm) {
        self.pmovmskb(R9, mask);
        if i.lanes == 1 {
            self.immediate(Alu::And, R9, 1);
        }
    }

    fn arithmetic(&mut self, i: FloatInsn) {
        match i.op {
            Sqrt => self.fp_rr(i, 0x51, X0, X0),
            Fused {
                ra,
                neg_add,
                neg_product,
            } => {
                self.fp_source(X2, i, ra);
                // V[F/N]M[ADD/SUB]213 X0,X1,X2 = (+/-X0 * X1) +/- X2.
                self.fused(
                    i,
                    0xa8 | (u8::from(neg_product) << 2) | (u8::from(neg_add) << 1),
                );
            }
            Extremum { min, .. } => {
                // Signal on either NaN, and retry ties (including mixed signed zero).
                self.movdqa(X2, X0);
                self.fp_rr(i, 0xc2, X2, X1);
                self.bytes.push(1);
                self.movdqa(X2, X0);
                self.fp_rr(i, 0xc2, X2, X1);
                self.bytes.push(0);
                self.reject_mask(i, X2);
                self.fp_rr(i, if min { 0x5d } else { 0x5f }, X0, X1);
                return;
            }
            Add => self.fp_rr(i, 0x58, X0, X1),
            Sub => self.fp_rr(i, 0x5c, X0, X1),
            Mul => self.fp_rr(i, 0x59, X0, X1),
            NegMul => {
                self.fp_rr(i, 0x59, X0, X1);
                let sign = 1u64 << (i.bits - 1);
                self.imm(Ax, sign);
                self.movq_to_xmm(X2, Ax);
                self.pxor(X0, X2);
            }
            Div => self.fp_rr(i, 0x5e, X0, X1),
            _ => return,
        }
        self.validate_result(i);
    }

    pub(crate) fn float(&mut self, pc: u64, word: u32, i: FloatInsn) -> Result<(), VmmError> {
        self.guard_control(pc, word)?;
        let mut width = i.bits * i.lanes;
        if !matches!(i.op, Immediate(_) | FromGpr | FromInt { .. }) {
            self.fp_source(X0, i, i.rn);
        }
        match i.op {
            Move => {}
            Immediate(imm) => {
                self.imm(Ax, immediate(i.bits, imm));
                self.movq_to_xmm(X0, Ax);
            }
            FromGpr => {
                self.get(Ax, i.rn, false);
                self.movq_to_xmm(X0, Ax);
            }
            ToGpr => {
                self.fp_to_gpr(i.rd, i.bits);
                return Ok(());
            }
            Abs | Neg => {
                let sign = 1u64 << (i.bits - 1);
                self.imm(Ax, if i.op == Abs { !sign } else { sign });
                self.splat_gpr(X1, Ax, i.bits);
                if i.op == Abs {
                    self.pand(X0, X1);
                } else {
                    self.pxor(X0, X1);
                }
            }
            Select(cond) => {
                self.read_vector(X1, i.rm);
                let cc = self.condition(cond);
                let yes = self.jump(Some(cc));
                self.movdqa(X0, X1);
                self.patch(yes, self.label())?;
            }
            op => {
                self.begin_float();
                match op {
                    FromInt { unsigned } | ToInt { unsigned, .. } => {
                        self.integer_convert(i, unsigned)
                    }
                    Convert => {
                        if let Some(widen) = Self::half_conversion(word) {
                            width = self.convert_half(widen);
                        } else {
                            width = 96 - i.bits;
                            self.fp_rr(i, 0x5a, X0, X0);
                            self.validate_result(FloatInsn { bits: width, ..i });
                        }
                    }
                    Compare { zero, .. } | Mask { zero, .. } => {
                        if zero {
                            self.pxor(X1, X1);
                        } else {
                            self.fp_source(X1, i, i.rm);
                        }
                        if let Mask { cond, .. } = op {
                            if cond == 0 {
                                self.fp_rr(i, 0xc2, X0, X1);
                                self.bytes.push(0);
                            } else {
                                self.fp_rr(i, 0xc2, X1, X0);
                                self.bytes.push(if cond == 10 { 2 } else { 1 });
                                self.movdqa(X0, X1);
                            }
                        } else {
                            self.compare(i.bits == 64);
                        }
                    }
                    _ => {
                        if op != Sqrt {
                            self.fp_source(X1, i, i.rm);
                        }
                        self.arithmetic(i);
                    }
                }
                self.finish_float(pc, word)?;
                if matches!(op, Compare { .. }) {
                    self.store(CTX, NZCV, R8, 4);
                    return Ok(());
                }
                if matches!(op, ToInt { .. }) && i.lanes == 1 {
                    self.fp_to_gpr(i.rd, i.int_bits);
                    return Ok(());
                }
            }
        }
        self.write_float(i.rd, width);
        Ok(())
    }

    pub(crate) fn write_float(&mut self, rd: u8, width: u8) {
        self.clear_inactive_float_lanes(width);
        self.write_vector(rd);
    }

    pub(super) fn clear_inactive_float_lanes(&mut self, width: u8) {
        match width {
            32 => {
                self.movd_from_xmm(Ax, X0);
                self.movd_to_xmm(X0, Ax);
            }
            64 => self.zero_upper_xmm(X0),
            _ => {}
        }
    }

    fn fp_to_gpr(&mut self, rd: u8, bits: u8) {
        if bits == 64 {
            self.movq_from_xmm(Ax, X0);
        } else {
            self.movd_from_xmm(Ax, X0);
        }
        self.put(rd, false, Ax);
    }
}
