//! Integer conversions and the scalar half conversion encoder.
use super::emit::sse::Xmm::*;
use super::emit::x64::{Alu, Cc, Encoder, Reg::*, Shift};
use fyrun_arm64::{FloatInsn, FloatOp};

impl Encoder {
    pub(super) fn integer_convert(&mut self, i: FloatInsn, unsigned: bool) {
        let from = matches!(i.op, FloatOp::FromInt { .. });
        if i.lanes != 1 && i.bits == 32 && !unsigned {
            if from {
                self.fp_source(X0, i, i.rn);
                self.bytes.extend([0x0f, 0x5b, 0xc0]); // CVTDQ2PS
            } else {
                self.bytes.extend([0xf3, 0x0f, 0x5b, 0xc0]); // CVTTPS2DQ
            }
            return;
        }

        // SSE2 has no packed qword conversion. Assemble active lanes in X2,
        // keeping the original vector in X1 until every lane has been read.
        if i.lanes != 1 {
            if from {
                self.read_vector(X1, i.rn);
            } else {
                self.movdqa(X1, X0);
            }
            self.pxor(X2, X2);
        }
        for lane in 0..i.lanes {
            if i.lanes != 1 {
                self.movdqa(X0, X1);
                self.psrldq(X1, i.bits / 8);
            }
            let wide = i.int_bits == 64 || unsigned;
            if from {
                if i.lanes == 1 {
                    self.get(Ax, i.rn, false);
                } else {
                    self.movq_from_xmm(Ax, X0);
                }
                self.pxor(X0, X0);
                if unsigned {
                    if i.int_bits == 32 {
                        self.mov(Ax, Ax, false);
                    } else {
                        self.alu(Alu::Or, R9, Ax, true);
                    }
                }
            }
            self.bytes.push(if i.bits == 64 { 0xf2 } else { 0xf3 });
            if wide {
                self.bytes.push(0x48);
            }
            // CVTSI2S[S/D] X0, (E/R)AX or CVTTS[S/D]2SI (E/R)AX, X0.
            self.bytes
                .extend([0x0f, if from { 0x2a } else { 0x2c }, 0xc0]);
            if !from {
                if unsigned {
                    self.alu(Alu::Or, R9, Ax, true);
                }
                self.movq_to_xmm(X0, Ax);
            }
            if i.lanes != 1 {
                self.pslldq(X0, lane * (i.bits / 8));
                self.por(X2, X0);
            }
        }
        if unsigned {
            // Reject any negative signed result, high-half u64 input or
            // unsigned dword overflow. MXCSR.IE covers signed saturation.
            self.shift(Shift::Shr, R9, if i.int_bits == 64 { 63 } else { 32 }, true);
        }
        if i.lanes != 1 {
            self.movdqa(X0, X2);
        }
    }

    // Only considered AFTER the shared decoder returns FloatOp::Convert.
    // The current guest ISA profile rejects both encodings before this point.
    pub(super) fn half_conversion(word: u32) -> Option<bool> {
        match word & !0x3ff {
            0x1ee2_4000 => Some(true),
            0x1e23_c000 => Some(false),
            _ => None,
        }
    }

    pub(super) fn convert_half(&mut self, widen: bool) -> u8 {
        self.movd_from_xmm(Ax, X0);
        if widen {
            self.immediate(Alu::And, Ax, 0xffff);
            self.movd_to_xmm(X0, Ax);
            self.bytes.extend([0xc4, 0xe2, 0x79, 0x13, 0xc0]); // VCVTPH2PS
            self.bytes.extend([0x0f, 0x2f, 0xc0]); // COMISS signals on all NaNs
            32
        } else {
            self.movd_to_xmm(X0, Ax);
            self.bytes.extend([0x0f, 0x2f, 0xc0]);
            self.bytes.extend([0xc4, 0xe3, 0x79, 0x1d, 0xc0, 0]); // VCVTPS2PH, RNE
            self.movd_from_xmm(Ax, X0);
            self.immediate(Alu::And, Ax, 0x7fff);
            self.immediate(Alu::Cmp, Ax, 0x400);
            self.set(Cc::Equal, R9);
            16
        }
    }
}
