//! Tier-2 JIT lowering for ARM64 FEAT_PAuth (`PAC*`, `AUT*`, `XPAC*`).
//!
//! - Under `PauthPolicy::NullCompat`, `PAC*`/`AUT*` lower to zero-instruction inline no-ops.
//! - Under `FullQarma5` or `ImpdefFast` (and `XPAC*`), calls the accelerated `compute_pauth`
//!   C-ABI helper directly with proper 16-byte stack alignment and Win64 32-byte shadow space,
//!   without exiting the trampoline or invalidating code cache / Fast-TLB.
use crate::PauthPolicy;
use crate::jit::abi::{CTX, JitContext, PAUTH_FN};
use crate::jit::emit::x64::{Alu, Encoder, Reg::*};
use crate::pauth::{compute_pacga, compute_pauth, qarma5};

const PACGA: u8 = 0xff;

/// Pass both operands by value. Pinned registers need no context round trip.
#[allow(unsafe_code)]
pub(in crate::jit) extern "C" fn jit_pauth_helper(
    ctx: *const JitContext,
    op: u8,
    ptr: u64,
    modifier: u64,
) -> u64 {
    // SAFETY: The caller exclusively owns this live context throughout the call.
    let ctx = unsafe { &*ctx };
    let full = |data, modifier, key| {
        // SAFETY: enter exclusively borrows this engine's cache through native return.
        // Helpers run synchronously without reentry. ABI probes leave the pointer null.
        match unsafe { ctx.qarma.as_mut() } {
            Some(cache) => cache.compute(data, modifier, key),
            None => qarma5(data, modifier, key),
        }
    };
    if op == PACGA {
        return compute_pacga(ctx.pauth_policy, ctx.key_ga, ptr, modifier, full);
    }
    let class = usize::from(op & 3);
    let data = if op >= 16 {
        usize::from(op == 17) << 1
    } else {
        class & 2
    };
    // SAFETY: `pauth_layouts` points to a valid, pinned `[PauthLayout; 4]` owned by
    // `Tier1JitEngine` (or static test layouts in `JitContext::new`) for the full
    // duration of this synchronous native execution.
    let layout = unsafe { (*ctx.pauth_layouts)[data | ((ptr >> 55) as usize & 1)] };
    compute_pauth(
        ctx.pauth_policy,
        ctx.sctlr_el1,
        layout,
        ctx.keys[class],
        op,
        (ptr, modifier),
        full,
    )
}

impl Encoder {
    pub(in crate::jit) fn pauth(&mut self, policy: PauthPolicy, op: u8, rd: u8, rn: u8) {
        if op < 16 && policy == PauthPolicy::NullCompat {
            return;
        }
        self.auth_call(op, rd, false, if op >= 8 { None } else { Some(rn) });
        self.put(rd, false, Ax);
    }

    pub(in crate::jit) fn pacga(&mut self, rd: u8, rn: u8, rm: u8) {
        self.auth_call(PACGA, rn, false, Some(rm));
        self.put(rd, false, Ax);
    }

    pub(in crate::jit) fn auth_call(&mut self, op: u8, rd: u8, sp: bool, modifier: Option<u8>) {
        #[cfg(windows)]
        let (ptr, salt) = (R8, R9);
        #[cfg(not(windows))]
        let (ptr, salt) = (Dx, Cx);
        self.get(ptr, rd, sp);
        if let Some(rn) = modifier {
            self.get(salt, rn, true);
        } else {
            self.imm(salt, 0);
        }
        self.flush_registers();
        // Entry RSP is 16k + 8. push r10 -> 16k. sub rsp, 32 -> 16k - 32 (Win64 shadow space).
        self.push(CTX);
        self.immediate(Alu::Sub, Sp, 32);
        #[cfg(windows)]
        {
            self.mov(Cx, CTX, true);
            self.imm(Dx, u64::from(op));
        }
        #[cfg(not(windows))]
        {
            self.mov(Di, CTX, true);
            self.imm(Si, u64::from(op));
        }
        self.load(Ax, CTX, PAUTH_FN, 8, false);
        self.call(Ax);
        self.immediate(Alu::Add, Sp, 32);
        self.pop(CTX);
    }
}
