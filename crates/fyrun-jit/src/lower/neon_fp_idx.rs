//! Indexed FP elements from validated VectorExt words (see neon/fp_ext_decode).
use crate::emit::sse::Xmm::*;
use crate::emit::x64::Encoder;
use crate::ir::IrNode;
use fyrun_arm64::{FloatInsn, FloatOp, Instruction, IsaExt, MemExt};
use fyrun_types::VmmError;

pub(super) fn is_indexed_fp(word: u32) -> bool {
    word & 0x8f00_0400 == 0x0f00_0000
}

fn continues_run(node: &IrNode) -> bool {
    match node.insn {
        Ok(Instruction::Nop) => true,
        Ok(Instruction::MemExt(MemExt::IsaExt(IsaExt::VectorExt { .. }))) => {
            is_indexed_fp(node.word)
        }
        _ => node
            .access
            .is_some_and(|a| a.transfer.vector && a.transfer.load),
    }
}

impl Encoder {
    // Keep the guest environment only across indexed arithmetic and inline
    // vector loads/prefetches. A side exit restores its own saved host state.
    pub(crate) fn finish_indexed_run(&mut self, next: Option<&IrNode>) {
        if self.guest_mxcsr && !next.is_some_and(continues_run) {
            self.restore_mxcsr();
            self.guest_mxcsr = false;
        }
    }

    pub(crate) fn neon_fp_indexed(
        &mut self,
        pc: u64,
        w: u32,
        rd: u8,
        rn: u8,
        rm: u8,
    ) -> Result<bool, VmmError> {
        let h = (w >> 11) as u8 & 1;
        let l = (w >> 21) as u8 & 1;
        // PSHUFD repeats either one dword (H:L) or a pair of dwords (H).
        // M belongs to Rm for both formats, even on a 64-bit destination.
        let (bits, shuffle) = match (w >> 22) & 3 {
            2 => (32, ((h << 1) | l) * 0x55),
            3 if l == 0 => (64, if h == 0 { 0x44 } else { 0xee }),
            _ => return Ok(false),
        };
        let op = match w & 0x2000_f000 {
            // FMULX differs at zero * infinity, which sets MXCSR.IE and retries.
            0x9000 | 0x2000_9000 => FloatOp::Mul,
            0x1000 | 0x5000 if self.simd.fma => FloatOp::Fused {
                ra: rd,
                neg_product: w & 0x4000 != 0,
                neg_add: false,
            },
            _ => return Ok(false),
        };
        let width = if w & (1 << 28) != 0 {
            bits
        } else if w & (1 << 30) != 0 {
            128
        } else {
            64
        };
        let i = FloatInsn {
            op,
            rd,
            rn,
            rm,
            bits,
            lanes: width / bits,
            int_bits: bits,
        };
        self.guard_control(pc, w)?;
        // Only Vn and the accumulator use the active lane count. Vm can
        // select any lane, including the high half of an aliased register.
        let elem = if matches!(op, FloatOp::Fused { .. }) {
            self.fp_source(X0, i, rd);
            self.fp_source(X1, i, rn);
            X2
        } else {
            self.fp_source(X0, i, rn);
            X1
        };
        self.read_vector(elem, rm);
        self.pshufd(elem, elem, shuffle);
        // Every operation checks its result before committing. Only benign DE
        // and sticky PE can reach the next one, with no intervening FPSR write.
        if !self.guest_mxcsr {
            self.begin_float();
            self.guest_mxcsr = true;
        }
        if let FloatOp::Fused { neg_product, .. } = op {
            // V[F/N]MADD231 X0, X1, X2 = X0 +/- X1 * X2 (one rounding).
            self.fused(i, if neg_product { 0xbc } else { 0xb8 });
        } else {
            self.fp_rr(i, 0x59, X0, X1);
        }
        self.validate_result(i);
        self.finish_float(pc, w)?;
        self.write_float(rd, width);
        Ok(true)
    }
}
