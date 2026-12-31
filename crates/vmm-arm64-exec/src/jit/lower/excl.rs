//! Width-exact RAM-only exclusives. Use the same native monitor transaction
//! as the interpreter, without dispatching, translating again or touching MMIO.
use crate::atomic::ExclusiveInsn;
use crate::jit::abi::{CTX, EXCLUSIVE_FN, JitContext, X0_REG, slot};
use crate::jit::emit::x64::{Alu, Cc, Encoder, Reg::*};
use crate::jit::tlb::{EXCLUSIVE, Layout, READ, WRITE};
use vmm_contracts::VmmError;

#[allow(unsafe_code)]
pub(in crate::jit) extern "C" fn exclusive(ctx: *mut JitContext, pa: u64, packed: u32) -> u32 {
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
    } else if packed >> 24 != 0 {
        monitor
            .record_with(id, pa, bytes.into(), || {
                let mut buf = [0; 8];
                // SAFETY: EXCLUSIVE requires an aligned, pinned RAM subpage.
                // The encoder allows only aligned 1/2/4/8-byte scalar accesses.
                unsafe { crate::atomic_ops::load_aligned(ptr, &mut buf[..usize::from(bytes)]) };
                Ok::<_, VmmError>(u64::from_le_bytes(buf))
            })
            .and_then(|v| v)
            .map(|value| {
                if reg != 31 {
                    ctx.x[reg] = value;
                }
            })
    } else {
        let desired = ctx.x.get(reg).copied().unwrap_or(0);
        monitor
            .try_store(id, pa, bytes.into(), |expected| {
                // SAFETY: Same aligned RAM bounds as the load. EXCLUSIVE also
                // requires WRITE, excludes code pages and holds the physical gate.
                let old = unsafe { crate::atomic_ops::cas(ptr, expected, desired, bytes) };
                Ok::<_, VmmError>(old == expected)
            })
            .and_then(|v| v)
            .map(|success| {
                if status != 31 {
                    ctx.x[status] = u64::from(!success);
                }
            })
    };
    ctx.refresh_reservations(monitor);
    ctx.exclusive_error = result.err();
    u32::from(ctx.exclusive_error.is_some())
}

impl Encoder {
    pub(in crate::jit) fn exclusive_access(
        &mut self,
        pc: u64,
        word: u32,
        insn: Option<ExclusiveInsn>,
        layout: Layout,
    ) -> Result<(), VmmError> {
        let mut misses = crate::jit::exits::Misses::default();
        if let Some(t) = insn {
            self.get(Ax, t.rn, true);
        }
        self.flush_registers();
        let mut packed = 0;
        if let Some(t) = insn {
            if t.rn == 31 && layout.check_sp {
                self.test_al(15);
                misses.plain.push(self.jump(Some(Cc::NotEqual)));
            }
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
        self.load(Ax, CTX, EXCLUSIVE_FN, 8, false);
        self.call(Ax);
        self.immediate(Alu::Add, Sp, 32);
        self.pop(CTX);
        self.load(X0_REG, CTX, slot(0), 8, false);
        // A poisoned monitor aborts the entry. The trampoline returns
        // the error before the engine can retry a potentially committed CAS.
        self.mov(Ax, Ax, false);
        self.test(Ax, Ax);
        misses.plain.push(self.jump(Some(Cc::NotEqual)));
        self.record_access(misses, pc, word);
        if insn.is_none() {
            self.hits -= 1;
        }
        Ok(())
    }
}
