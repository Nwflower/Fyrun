//! x86-64 SSE2/AVX2 lowering for ARM64 AdvSIMD / NEON 128-bit instructions.
//! Uses strictly volatile `XMM0..XMM5` for Win64 and System V AMD64 ABI safety.
use crate::jit::abi::{CTX, FP_ENABLED, FPSR, JitContext, NEON_FN, X0_REG, slot, vslot};
use crate::jit::emit::sse::Xmm::{X0, X1, X2, X3, X4};
use crate::jit::emit::x64::{Alu::*, Cc, Encoder, Reg::*, Shift};
use crate::{Instruction, VectorOp, decode};
use vmm_contracts::VmmError;

/// Direct C-ABI helper for multi-table lookups, 64-bit compares/saturation and uncommon min/max.
///
/// # Safety
/// `ctx` must point to a live, exclusively accessed `JitContext` for the duration of the call.
#[allow(unsafe_code)]
pub(in crate::jit) extern "C" fn jit_neon_helper(ctx: *mut JitContext, word: u32) {
    // SAFETY: Generated JIT code passes the live caller-frame `JitContext` pointer in `ARG`.
    let ctx = unsafe { &mut *ctx };
    if let Ok(Instruction::Vector { op, rd, rn, rm }) = decode(word) {
        crate::neon::exec_vector(&mut ctx.v, &mut ctx.x, &mut ctx.fpsr, op, rd, rn, rm);
    }
}

impl Encoder {
    /// Exits to the reference slow path when `CPACR_EL1.FPEN` disables FP/SIMD.
    pub(in crate::jit) fn guard_fp(&mut self, pc: u64, word: u32) -> Result<(), VmmError> {
        if self.checked_fp {
            return Ok(());
        }
        self.checked_fp = true;
        self.memory_imm32(Cmp, CTX, FP_ENABLED, 0);
        self.slow_exit(Some(Cc::Equal), pc, word);
        Ok(())
    }

    pub(in crate::jit) fn emit_vector_helper_call(&mut self, word: u32, helper: i32) {
        self.flush_vectors();
        self.store(CTX, slot(0), X0_REG, 8);
        self.push(CTX);
        self.immediate(Sub, Sp, 32);
        #[cfg(windows)]
        {
            self.mov(Cx, CTX, true);
            self.imm(Dx, u64::from(word));
        }
        #[cfg(not(windows))]
        {
            self.mov(Di, CTX, true);
            self.imm(Si, u64::from(word));
        }
        self.load(Ax, CTX, helper, 8, false);
        self.call(Ax);
        self.immediate(Add, Sp, 32);
        self.pop(CTX);
        self.load(X0_REG, CTX, slot(0), 8, false);
    }

    fn load_vec_byte(&mut self, rd: u8, rn: u8, lane_bytes: u8) {
        self.read_vector(X0, rn);
        if lane_bytes > 0 {
            self.psrldq(X0, lane_bytes);
        }
        self.movd_from_xmm(Ax, X0);
        self.immediate(And, Ax, 0xff);
        self.put(rd, false, Ax);
    }

    fn emit_shift_byte(&mut self, op: VectorOp) {
        match op {
            VectorOp::Shl { shift, .. } if shift > 0 => {
                self.psll_imm(16, X0, shift);
                self.imm(Ax, u64::from(0xffu8.wrapping_shl(u32::from(shift))));
                self.splat_gpr(X1, Ax, 8);
                self.pand(X0, X1);
            }
            VectorOp::Ushr { shift, .. } => {
                if shift >= 8 {
                    self.pxor(X0, X0);
                } else {
                    self.psrl_imm(16, X0, shift);
                    self.imm(Ax, u64::from(0xffu8 >> shift));
                    self.splat_gpr(X1, Ax, 8);
                    self.pand(X0, X1);
                }
            }
            VectorOp::Sshr { shift, .. } => {
                let s = shift.min(7);
                self.psrl_imm(16, X0, s);
                self.imm(Ax, u64::from(0xffu8 >> s));
                self.splat_gpr(X1, Ax, 8);
                self.pand(X0, X1);
                self.imm(Ax, u64::from(1u8 << (7 - s)));
                self.splat_gpr(X2, Ax, 8);
                self.pxor(X0, X2);
                self.psub(8, X0, X2);
            }
            _ => {}
        }
    }

    pub(in crate::jit) fn emit_mul_byte(&mut self) {
        self.movdqa(X2, X0);
        self.movdqa(X3, X1);
        self.pmullw(X0, X1);
        self.imm(Ax, 0x00ff_00ff);
        self.splat_gpr(X1, Ax, 32);
        self.pand(X0, X1);
        self.psrl_imm(16, X2, 8);
        self.psrl_imm(16, X3, 8);
        self.pmullw(X2, X3);
        self.psll_imm(16, X2, 8);
        self.por(X0, X2);
    }

    pub(in crate::jit) fn store_result(&mut self, rd: u8, q: bool) {
        if !q {
            self.zero_upper_xmm(X0);
        }
        self.write_vector(rd);
    }

    fn saturate(&mut self, bits: u8, signed: bool, sub: bool, q: bool) {
        // X2 is the wrapping result. Saturation is observable exactly
        // where it differs from X0, ignoring inactive lanes of a D form.
        self.movdqa(X2, X0);
        if sub {
            self.psub(bits, X2, X1);
        } else {
            self.padd(bits, X2, X1);
        }
        match (bits, signed, sub) {
            (8, true, false) => self.paddsb(X0, X1),
            (8, true, true) => self.psubsb(X0, X1),
            (8, false, false) => self.paddusb(X0, X1),
            (8, false, true) => self.psubusb(X0, X1),
            (16, true, false) => self.paddsw(X0, X1),
            (16, true, true) => self.psubsw(X0, X1),
            (16, false, false) => self.paddusw(X0, X1),
            (16, false, true) => self.psubusw(X0, X1),
            (_, true, _) => {
                // Overflow iff sign(a) != sign(result) and the operands
                // have equal signs for ADD, different signs for SUB.
                self.pxor(X1, X0);
                self.movdqa(X3, X0);
                self.pxor(X3, X2);
                if sub {
                    self.pand(X1, X3);
                } else {
                    self.pandn(X1, X3);
                }
                self.psra_imm(32, X1, 31);
                self.psra_imm(32, X0, 31);
                self.imm(Ax, 0x7fffffff);
                self.splat_gpr(X4, Ax, 32);
                self.pxor(X0, X4);
                self.pand(X0, X1);
                self.pandn(X1, X2);
                self.por(X0, X1);
            }
            (_, false, _) => {
                // Bias into signed ordering. Carry iff a > sum, borrow iff b > a.
                self.imm(Ax, 0x80000000);
                self.splat_gpr(X3, Ax, 32);
                self.pxor(X0, X3);
                if sub {
                    self.pxor(X1, X3);
                    self.pcmpgt(32, X1, X0);
                    self.pandn(X1, X2);
                    self.movdqa(X0, X1);
                } else {
                    self.pxor(X3, X2);
                    self.pcmpgt(32, X0, X3);
                    self.por(X0, X2);
                }
            }
        }
        self.pcmpeq(8, X2, X0);
        self.pmovmskb(Ax, X2);
        self.immediate(And, Ax, if q { 65535 } else { 255 });
        self.immediate(Cmp, Ax, if q { 65535 } else { 255 });
        self.imm(Dx, 0);
        self.set(Cc::NotEqual, Dx);
        self.shift(Shift::Shl, Dx, 27, false);
        self.load(Ax, CTX, FPSR, 4, false);
        self.alu(Or, Ax, Dx, false);
        self.store(CTX, FPSR, Ax, 4);
    }

    fn emit_bin_alu(&mut self, word: u32, op: VectorOp, rd: u8, rn: u8, rm: u8) -> bool {
        let avx2 = self.simd.avx2;
        self.read_vector(X0, rn);
        self.read_vector(X1, rm);
        // Byte/dword multiply and saturating dword arithmetic borrow X3/X4.
        match op {
            VectorOp::Mul { bits: 8 | 32, .. } => self.borrow_scratch(X3),
            VectorOp::Sqadd { bits: 32, .. }
            | VectorOp::Sqsub { bits: 32, .. }
            | VectorOp::Uqadd { bits: 32, .. }
            | VectorOp::Uqsub { bits: 32, .. } => {
                self.borrow_scratch(X3);
                self.borrow_scratch(X4);
            }
            _ => {}
        }
        let q = match op {
            VectorOp::Add { bits, q } => {
                if avx2 {
                    self.vpadd(bits, X0, X0, X1);
                } else {
                    self.padd(bits, X0, X1);
                }
                q
            }
            VectorOp::Sub { bits, q } => {
                if avx2 {
                    self.vpsub(bits, X0, X0, X1);
                } else {
                    self.psub(bits, X0, X1);
                }
                q
            }
            VectorOp::Mul { bits, q } => {
                match bits {
                    8 => self.emit_mul_byte(),
                    16 => self.pmullw(X0, X1),
                    _ => self.pmulld_sse2(X0, X1),
                }
                q
            }
            VectorOp::And { q } => {
                if avx2 {
                    self.vpand(X0, X0, X1);
                } else {
                    self.pand(X0, X1);
                }
                q
            }
            VectorOp::Orr { q } => {
                if avx2 {
                    self.vpor(X0, X0, X1);
                } else {
                    self.por(X0, X1);
                }
                q
            }
            VectorOp::Eor { q } => {
                if avx2 {
                    self.vpxor(X0, X0, X1);
                } else {
                    self.pxor(X0, X1);
                }
                q
            }
            VectorOp::Bic { q } => {
                if avx2 {
                    self.vpandn(X0, X1, X0);
                } else {
                    self.movdqa(X2, X0);
                    self.movdqa(X0, X1);
                    self.pandn(X0, X2);
                }
                q
            }
            VectorOp::Cmeq { bits, q } if bits < 64 => {
                self.pcmpeq(bits, X0, X1);
                q
            }
            VectorOp::Cmgt { bits, q } if bits < 64 => {
                self.pcmpgt(bits, X0, X1);
                q
            }
            VectorOp::Umin { bits: 8, q } => {
                self.pminub(X0, X1);
                q
            }
            VectorOp::Umax { bits: 8, q } => {
                self.pmaxub(X0, X1);
                q
            }
            VectorOp::Smin { bits: 8, q } => {
                // Signed byte minimum via SSE2 compare and blend.
                self.movdqa(X2, X0);
                self.pcmpgt(8, X2, X1);
                self.pand(X1, X2);
                self.pandn(X2, X0);
                self.movdqa(X0, X2);
                self.por(X0, X1);
                q
            }
            VectorOp::Smin { bits: 16, q } => {
                self.pminsw(X0, X1);
                q
            }
            VectorOp::Smax { bits: 16, q } => {
                self.pmaxsw(X0, X1);
                q
            }
            VectorOp::Sqadd { bits, q }
            | VectorOp::Sqsub { bits, q }
            | VectorOp::Uqadd { bits, q }
            | VectorOp::Uqsub { bits, q }
                if bits <= 32 =>
            {
                let signed = matches!(op, VectorOp::Sqadd { .. } | VectorOp::Sqsub { .. });
                let sub = matches!(op, VectorOp::Sqsub { .. } | VectorOp::Uqsub { .. });
                self.saturate(bits, signed, sub, q);
                q
            }
            _ => {
                self.emit_vector_helper_call(word, NEON_FN);
                return false;
            }
        };
        self.store_result(rd, q);
        true
    }

    pub(in crate::jit) fn neon(
        &mut self,
        pc: u64,
        word: u32,
        op: VectorOp,
        rd: u8,
        rn: u8,
        rm: u8,
    ) -> Result<(), VmmError> {
        self.guard_fp(pc, word)?;
        match op {
            VectorOp::Movi(val) => {
                self.imm(Ax, val as u64);
                self.movq_to_xmm(X0, Ax);
                self.imm(Ax, (val >> 64) as u64);
                self.movq_to_xmm(X1, Ax);
                self.punpcklqdq(X0, X1);
                self.write_vector(rd);
            }
            VectorOp::Dup { bits, q } => {
                self.get(Ax, rn, false);
                self.splat_gpr(X0, Ax, bits);
                self.store_result(rd, q);
            }
            VectorOp::DupElem { bits, lane, q } => {
                self.read_vector(X0, rn);
                let byte_off = ((u16::from(bits) * u16::from(lane)) / 8) as u8;
                if byte_off > 0 {
                    self.psrldq(X0, byte_off);
                }
                match bits {
                    64 => self.punpcklqdq(X0, X0),
                    32 => self.pshufd(X0, X0, 0),
                    16 => {
                        self.punpcklwd(X0, X0);
                        self.pshufd(X0, X0, 0);
                    }
                    _ => {
                        self.punpcklbw(X0, X0);
                        self.punpcklwd(X0, X0);
                        self.pshufd(X0, X0, 0);
                    }
                }
                self.store_result(rd, q);
            }
            VectorOp::Umov { bits, lane } => {
                let byte_off = ((u16::from(bits) * u16::from(lane)) / 8) as u8;
                if bits == 8 {
                    self.load_vec_byte(rd, rn, byte_off);
                } else {
                    self.read_vector(X0, rn);
                    if byte_off > 0 {
                        self.psrldq(X0, byte_off);
                    }
                    match bits {
                        64 => self.movq_from_xmm(Ax, X0),
                        32 => self.movd_from_xmm(Ax, X0),
                        _ => {
                            self.movd_from_xmm(Ax, X0);
                            self.immediate(And, Ax, 0xffff);
                        }
                    }
                    self.put(rd, false, Ax);
                }
            }
            VectorOp::Smov { bits, lane, q } => {
                let byte_off = ((u16::from(bits) * u16::from(lane)) / 8) as u8;
                self.read_vector(X0, rn);
                if byte_off > 0 {
                    self.psrldq(X0, byte_off);
                }
                self.movd_from_xmm(Ax, X0);
                let pad = 64 - bits;
                self.shift(Shift::Shl, Ax, pad, true);
                self.shift(Shift::Sar, Ax, pad, true);
                if !q {
                    self.mov(Ax, Ax, false);
                }
                self.put(rd, false, Ax);
            }
            VectorOp::Ins { bits, lane } => {
                self.flush_vectors();
                let byte_off = usize::from((u16::from(bits) * u16::from(lane)) / 8);
                self.get(Ax, rn, false);
                self.store(CTX, vslot(rd) + byte_off as i32, Ax, bits / 8);
            }
            VectorOp::Shl { bits, shift, q } => {
                self.read_vector(X0, rn);
                if bits == 8 {
                    self.emit_shift_byte(op);
                } else if shift > 0 {
                    self.psll_imm(bits, X0, shift);
                }
                self.store_result(rd, q);
            }
            VectorOp::Ushr { bits, shift, q } => {
                self.read_vector(X0, rn);
                if bits == 8 {
                    self.emit_shift_byte(op);
                } else if shift >= bits {
                    self.pxor(X0, X0);
                } else {
                    self.psrl_imm(bits, X0, shift);
                }
                self.store_result(rd, q);
            }
            VectorOp::Sshr { bits, shift, q } => {
                self.read_vector(X0, rn);
                match bits {
                    8 => self.emit_shift_byte(op),
                    16 | 32 => self.psra_imm(bits, X0, shift.min(bits - 1)),
                    _ => {
                        let s = shift.min(63);
                        self.psrl_imm(64, X0, s);
                        self.imm(Ax, 1u64 << (63 - s));
                        self.splat_gpr(X1, Ax, 64);
                        self.pxor(X0, X1);
                        self.psub(64, X0, X1);
                    }
                }
                self.store_result(rd, q);
            }
            VectorOp::Ext { imm, q } => {
                self.read_vector(X0, rn);
                self.read_vector(X1, rm);
                if q {
                    let s = imm & 15;
                    if s > 0 {
                        self.psrldq(X0, s);
                        self.pslldq(X1, 16 - s);
                        self.por(X0, X1);
                    }
                } else {
                    let s = imm & 7;
                    self.zero_upper_xmm(X0);
                    if s > 0 {
                        self.pslldq(X1, 8 - s);
                        self.zero_upper_xmm(X1);
                        self.psrldq(X0, s);
                        self.por(X0, X1);
                    }
                }
                self.write_vector(rd);
            }
            VectorOp::Tbl { len: 1, q } if self.simd.ssse3 => {
                self.read_vector(X0, rn);
                self.read_vector(X1, rm);
                // Bias 0..15 into 0x70..0x7f (same low nibble). Saturating
                // addition sets the PSHUFB zero bit for all other indices.
                self.imm(Ax, 0x70707070);
                self.splat_gpr(X2, Ax, 32);
                self.paddusb(X1, X2);
                self.pshufb(X0, X1);
                self.store_result(rd, q);
            }
            VectorOp::Tbl { .. } => self.emit_vector_helper_call(word, NEON_FN),
            other => {
                self.emit_bin_alu(word, other, rd, rn, rm);
            }
        }
        Ok(())
    }
}

#[test]
#[allow(unsafe_code)]
fn forced_vector_helper_reads_and_replaces_x0() -> Result<(), VmmError> {
    use crate::jit::abi::{ARG, X0_REG};
    // DUP and UMOV usually inline. Force both through the real NEON ABI
    // to observe the pre-call store and post-call reload independently.
    let mut code = Encoder::default();
    code.mov(CTX, ARG, true);
    code.save_host();
    code.imm(X0_REG, 0x1234);
    code.emit_vector_helper_call(0x4e08_0c00, NEON_FN); // DUP V0.2D,X0
    code.emit_vector_helper_call(0x4e08_3c20, NEON_FN); // UMOV X0,V1.D[0]
    code.leave();
    let mut arena = vmm_host::DualMappedCodeRegion::new(4096)?;
    let entry = arena.write_code(0, &code.bytes)?;
    let mut ctx = JitContext::empty();
    ctx.v[1] = 0x5678;
    // SAFETY: The complete C-ABI frame above only accesses the live context
    // and its built-in NEON helper. The RX mapping stays pinned through return.
    unsafe {
        let run: unsafe extern "C" fn(*mut JitContext) = std::mem::transmute(entry);
        run(&mut ctx);
    }
    assert_eq!(ctx.v[0], (0x1234 << 64) | 0x1234);
    assert_eq!(ctx.x[0], 0x5678);
    Ok(())
}
