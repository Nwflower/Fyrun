//! Full-width inline ops retain both caches. Only fallback enters the helper ABI.
use crate::ShaOp::*;
use crate::jit::abi::{CRYPTO_FN, JitContext};
use crate::jit::emit::crypto::Crypto38::*;
use crate::jit::emit::sse::Xmm::*;
use crate::jit::emit::x64::Encoder;
use crate::{CryptoOp, Instruction, IsaExt, MemExt, decode};
use vmm_contracts::VmmError;

impl Encoder {
    pub(in crate::jit) fn crypto(
        &mut self,
        pc: u64,
        word: u32,
        op: CryptoOp,
        rd: u8,
        rn: u8,
        rm: u8,
    ) -> Result<(), VmmError> {
        // compile stages pending NZCV before guard_fp. All subsequent inline
        // operations (including cache moves) leave EFLAGS untouched.
        self.guard_fp(pc, word)?;
        match op {
            CryptoOp::Aes { inverse, mix } if self.simd.aes => {
                self.read_vector(X0, rn);
                if mix && inverse {
                    self.crypto38(Aesimc, X0, X0);
                } else {
                    if !mix {
                        self.read_vector(X1, rd);
                        self.pxor(X0, X1);
                    }
                    self.pxor(X1, X1);
                    // For MC, cancel AESENC's substitution and row permutation.
                    self.crypto38(
                        if inverse || mix {
                            Aesdeclast
                        } else {
                            Aesenclast
                        },
                        X0,
                        X1,
                    );
                    if mix {
                        self.crypto38(Aesenc, X0, X1);
                    }
                }
            }
            CryptoOp::Pmull { wide: true, upper } if self.simd.pclmulqdq => {
                self.read_vector(X0, rn);
                self.read_vector(X1, rm);
                self.pclmulqdq(X0, X1, if upper { 0x11 } else { 0 });
            }
            CryptoOp::Sha(kind @ (Sha256H | Sha256H2 | Sha256Su0 | Sha256Su1))
                if self.simd.sha && self.simd.ssse3 =>
            {
                match kind {
                    Sha256H => self.sha256_rounds(rd, rn, rm, false),
                    Sha256H2 => self.sha256_rounds(rn, rd, rm, true),
                    _ => {
                        self.read_vector(X0, rd);
                        self.read_vector(X1, rn);
                        if kind == Sha256Su0 {
                            self.crypto38(Sha256msg1, X0, X1);
                        } else {
                            self.read_vector(X2, rm);
                            self.borrow_scratch(X3);
                            self.movdqa(X3, X2);
                            self.palignr(X3, X1, 4);
                            self.padd(32, X0, X3);
                            self.crypto38(Sha256msg2, X0, X2);
                        }
                    }
                }
            }
            _ => {
                self.emit_vector_helper_call(word, CRYPTO_FN);
                return Ok(());
            }
        }
        self.write_vector(rd);
        Ok(())
    }

    fn sha256_rounds(&mut self, lo: u8, hi: u8, wk: u8, second: bool) {
        self.read_vector(X0, wk);
        self.read_vector(X1, hi);
        self.read_vector(X2, lo);
        // A cache miss can refill X3, so borrow it only after all reads.
        self.borrow_scratch(X3);
        self.pshufd(X1, X1, 0xb1);
        self.pshufd(X2, X2, 0xb1);
        self.movdqa(X3, X1);
        self.punpcklqdq(X1, X2); // F E B A (low to high)
        self.punpckhqdq(X3, X2); // H G D C
        self.crypto38(Sha256rnds2, X3, X1);
        self.psrldq(X0, 8);
        self.crypto38(Sha256rnds2, X1, X3);
        if second {
            self.punpcklqdq(X1, X3);
        } else {
            self.punpckhqdq(X1, X3);
        }
        self.pshufd(X0, X1, 0xb1);
    }

    pub(in crate::jit) fn crypto_ext(
        &mut self,
        pc: u64,
        word: u32,
        rd: u8,
        rn: u8,
        rm: u8,
    ) -> Result<(), VmmError> {
        self.guard_fp(pc, word)?;
        // Only validated CE VectorExt words arrive here. Kind is private to neon.
        match word & 0xffe0_0000 {
            0xce00_0000 | 0xce20_0000 => {
                self.read_vector(X0, (word >> 10) as u8 & 31);
                self.read_vector(X1, rm);
                if word & (1 << 21) == 0 {
                    self.pxor(X0, X1);
                } else {
                    self.pandn(X0, X1);
                }
                self.read_vector(X1, rn);
                self.pxor(X0, X1);
            }
            0xce80_0000 => {
                self.read_vector(X0, rn);
                self.read_vector(X1, rm);
                self.pxor(X0, X1);
                self.ror_lanes((word >> 10) as u8 & 63);
            }
            _ if word & 0xffe0_fc00 == 0xce60_8c00 => {
                self.read_vector(X0, rm);
                self.ror_lanes(63);
                self.read_vector(X1, rn);
                self.pxor(X0, X1);
            }
            _ => {
                self.emit_vector_helper_call(word, CRYPTO_FN);
                return Ok(());
            }
        }
        self.write_vector(rd);
        Ok(())
    }

    fn ror_lanes(&mut self, shift: u8) {
        if shift != 0 {
            self.movdqa(X1, X0);
            self.psrl_imm(64, X0, shift);
            self.psll_imm(64, X1, 64 - shift);
            self.por(X0, X1);
        }
    }
}

#[allow(unsafe_code)]
pub(in crate::jit) extern "C" fn jit_crypto_helper(ctx: *mut JitContext, word: u32) {
    // SAFETY: Both trampoline entries keep disjoint, exclusive context and
    // CPU borrows live through the synchronous call. Neither pointer escapes.
    let (ctx, cpu) = unsafe {
        let ctx = &mut *ctx;
        let cpu = &mut *ctx.crypto_cpu;
        (ctx, cpu)
    };
    // During native execution ctx.v is authoritative. Refresh all inputs
    // (including old Rd and EOR3/BCAX Ra) before writing any result.
    let rd = (word & 31) as usize;
    for shift in [0, 5, 10, 16] {
        let i = ((word >> shift) & 31) as usize;
        cpu.v[i] = ctx.v[i];
    }
    match decode(word) {
        Ok(Instruction::Crypto { op, rd, rn, rm }) => cpu.crypto(op, rd, rn, rm),
        Ok(Instruction::MemExt(MemExt::IsaExt(IsaExt::VectorExt { op, rd, rn, rm }))) => {
            cpu.vector_ext(op, rd, rn, rm);
        }
        _ => unreachable!("only validated crypto words reach this helper"),
    }
    ctx.v[rd] = cpu.v[rd];
}
