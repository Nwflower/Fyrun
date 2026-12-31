//! Indexed FP elements from validated VectorExt words (see neon/fp_ext_decode).
use crate::emit::sse::Xmm::*;
use crate::emit::x64::Encoder;
use crate::ir::IrNode;
use crate::xmm_cache::{FP_BATCH_SLOTS, HOST};
use fyrun_arm64::{FloatInsn, FloatOp, Instruction, IsaExt, MemExt};
use fyrun_types::VmmError;

#[derive(Clone, Copy)]
pub(crate) struct IndexedFp {
    pub insn: FloatInsn,
    shuffle: u8,
}

impl IndexedFp {
    pub(crate) fn batch_op(node: &IrNode, fma: bool) -> Option<Self> {
        let Ok(Instruction::MemExt(MemExt::IsaExt(IsaExt::VectorExt { rd, rn, rm, .. }))) =
            node.insn
        else {
            return None;
        };
        // Vector indexed forms only. FMULX has different zero * infinity semantics.
        if node.word & 0xbf00_0400 != 0x0f00_0000 {
            return None;
        }
        Self::decode(node.word, rd, rn, rm, fma)
    }

    fn decode(w: u32, rd: u8, rn: u8, rm: u8, fma: bool) -> Option<Self> {
        let h = (w >> 11) as u8 & 1;
        let l = (w >> 21) as u8 & 1;
        // PSHUFD repeats either one dword (H:L) or a pair of dwords (H).
        // M belongs to Rm for both formats, even on a 64-bit destination.
        let (bits, shuffle) = match (w >> 22) & 3 {
            2 => (32, ((h << 1) | l) * 0x55),
            3 if l == 0 => (64, if h == 0 { 0x44 } else { 0xee }),
            _ => return None,
        };
        let op = match w & 0x2000_f000 {
            // FMULX differs at zero * infinity, which sets MXCSR.IE and retries.
            0x9000 | 0x2000_9000 => FloatOp::Mul,
            0x1000 | 0x5000 if fma => FloatOp::Fused {
                ra: rd,
                neg_product: w & 0x4000 != 0,
                neg_add: false,
            },
            _ => return None,
        };
        let width = if w & (1 << 28) != 0 {
            bits
        } else if w & (1 << 30) != 0 {
            128
        } else {
            64
        };
        let insn = FloatInsn {
            op,
            rd,
            rn,
            rm,
            bits,
            lanes: width / bits,
            int_bits: bits,
        };
        Some(Self { insn, shuffle })
    }
}

impl Encoder {
    pub(crate) fn neon_fp_indexed(
        &mut self,
        pc: u64,
        w: u32,
        rd: u8,
        rn: u8,
        rm: u8,
    ) -> Result<bool, VmmError> {
        let Some(op) = IndexedFp::decode(w, rd, rn, rm, self.simd.fma) else {
            return Ok(false);
        };
        self.guard_control(pc, w)?;
        self.indexed_fp_sources::<{ HOST.len() }>(op);
        self.begin_float();
        let i = op.insn;
        self.indexed_fp_arithmetic(i);
        self.validate_result(i);
        self.finish_float(pc, w)?;
        self.write_float(rd, i.bits * i.lanes);
        Ok(true)
    }

    pub(crate) fn lower_indexed_fp_batch(
        &mut self,
        start: &IrNode,
        ops: &[(usize, IndexedFp)],
        dests: u32,
    ) -> Result<(), VmmError> {
        self.stage_flags();
        self.guard_control(start.pc, start.word)?;
        self.checkpoint_batch_dests(dests);
        let bits = ops[0].1.insn.bits;
        self.begin_float_batch(bits);

        let pre_prefix = self.prefix;
        let mut speculative = 0;
        for &(offset, op) in ops {
            self.prefix = pre_prefix + offset as i8; // Cache age includes interleaved NOPs.
            let i = op.insn;
            self.indexed_fp_sources::<FP_BATCH_SLOTS>(op);
            self.indexed_fp_arithmetic(i);
            self.validate_float_batch_result(bits);
            self.clear_inactive_float_lanes(bits * i.lanes);
            self.cache_batch_result(i.rd, speculative);
            speculative |= 1 << i.rd;
        }
        // The exit sees pre-run retirement and only committed dirty slots.
        self.prefix = pre_prefix;
        self.finish_float_batch(start.pc, start.word);
        self.commit_batch_dests(dests);
        Ok(())
    }

    fn indexed_fp_sources<const N: usize>(&mut self, op: IndexedFp) {
        let i = op.insn;
        // Only Vn and the accumulator use the active lane count. Vm can
        // select any lane, including the high half of an aliased register.
        let elem = if let FloatOp::Fused { ra, .. } = i.op {
            self.fp_source_in::<N>(X0, i, ra);
            self.fp_source_in::<N>(X1, i, i.rn);
            X2
        } else {
            self.fp_source_in::<N>(X0, i, i.rn);
            X1
        };
        self.read_vector_in::<N>(elem, i.rm);
        self.pshufd(elem, elem, op.shuffle);
    }

    fn indexed_fp_arithmetic(&mut self, i: FloatInsn) {
        if let FloatOp::Fused { neg_product, .. } = i.op {
            // V[F/N]MADD231 X0, X1, X2 = X0 +/- X1 * X2 (one rounding).
            self.fused(i, if neg_product { 0xbc } else { 0xb8 });
        } else {
            self.fp_rr(i, 0x59, X0, X1);
        }
    }
}
