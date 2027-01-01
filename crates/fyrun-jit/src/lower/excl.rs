//! Width-exact RAM-only exclusives. Use the same native monitor transaction
//! as the interpreter, without dispatching, translating again or touching MMIO.
use crate::ExitEdge;
use crate::abi::{CTX, EXCLUSIVE_FN, JitContext, X0_REG, slot};
use crate::emit::x64::{Alu, Cc, Encoder, Reg::*};
use crate::tlb::{EXCLUSIVE, Layout, READ, WRITE};
use fyrun_arm64::atomic::ExclusiveInsn;
use fyrun_types::VmmError;

#[allow(unsafe_code)]
pub(crate) extern "C" fn exclusive(ctx: *mut JitContext, pa: u64, packed: u32) -> u32 {
    // SAFETY: Both trampolines pin the monitor Arc and exclusively lend
    // the current vCPU context to generated code through this call.
    let ctx = unsafe { &mut *ctx };
    // SAFETY: The immutable monitor outlives the call, including under SMP.
    let monitor = unsafe { &*ctx.monitor };
    let id = ctx.vcpu;
    let bytes = packed as u8;
    let reg = ((packed >> 8) & 31) as usize;
    let status = ((packed >> 16) & 31) as usize;
    let ptr = ctx.ram.wrapping_add(pa as usize);
    let result = if bytes == 0 {
        monitor.clear_vcpu(id)
    } else {
        let load = packed >> 24 != 0;
        let dest = if load { reg } else { status };
        let store = (!load).then(|| ctx.x.get(reg).copied().unwrap_or(0));
        // SAFETY: EXCLUSIVE requires aligned, pinned 1/2/4/8-byte RAM.
        // The encoder checks READ for loads, WRITE and non-code for stores.
        unsafe { monitor.native_exclusive(id, pa, ptr, bytes, store) }.map(|value| {
            if dest != 31 {
                ctx.x[dest] = value;
            }
        })
    };
    ctx.refresh_reservations(monitor);
    ctx.exclusive_error = result.err();
    u32::from(ctx.exclusive_error.is_some())
}

impl Encoder {
    pub(crate) fn exclusive_access(
        &mut self,
        pc: u64,
        word: u32,
        insn: Option<ExclusiveInsn>,
        layout: Layout,
    ) -> Result<(), VmmError> {
        let mut misses = crate::exits::Misses::default();
        if let Some(t) = insn {
            self.get(Ax, t.rn, true);
        }
        self.flush_registers();
        let mut packed = 0;
        if let Some(t) = insn {
            self.guard_sp(t.rn, layout, &mut misses);
            self.lookup(
                t.bytes,
                false,
                EXCLUSIVE | if t.load { READ } else { WRITE },
                layout,
                &mut misses.plain,
            );
            self.physical_address(Ax);
            packed = u64::from(t.bytes)
                | (u64::from(t.rt) << 8)
                | (u64::from(t.rs) << 16)
                | (u64::from(t.load) << 24);
        } else {
            self.imm(Ax, 0);
        }
        self.call_monitor(EXCLUSIVE_FN, packed);
        misses
            .plain
            .push(self.jump(Some(Cc::NotEqual)), ExitEdge::DirectSlow);
        self.record_access(misses, pc, word);
        if insn.is_none() {
            self.hits -= 1;
        }
        Ok(())
    }

    // AX holds the PA. Both helpers may read or replace the pinned guest X0.
    pub(super) fn call_monitor(&mut self, function: i32, packed: u64) {
        self.store(CTX, slot(0), X0_REG, 8);
        self.push(CTX);
        self.immediate(Alu::Sub, Sp, 32);
        #[cfg(windows)]
        {
            self.mov(Cx, CTX, true);
            self.mov(Dx, Ax, true);
            self.imm(R8, packed);
        }
        #[cfg(not(windows))]
        {
            self.mov(Di, CTX, true);
            self.mov(Si, Ax, true);
            self.imm(Dx, packed);
        }
        self.load(Ax, CTX, function, 8, false);
        self.call(Ax);
        self.immediate(Alu::Add, Sp, 32);
        self.pop(CTX);
        self.load(X0_REG, CTX, slot(0), 8, false);
        // A poisoned monitor aborts the entry. The trampoline returns
        // the error before the engine can retry a potentially committed CAS.
        self.mov(Ax, Ax, false);
        self.test(Ax, Ax);
    }
}
