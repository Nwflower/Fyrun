//! Naturally aligned RAM only. Locked x86 operations also order acquire/release forms.
use super::mem::StoreGuard;
use crate::ExitEdge;
use crate::abi::{CTX, EXCL_LINES, JitContext, LSE_FN, RESIDENTS};
use crate::emit::x64::{Alu, Cc, Encoder, Reg::*, Rel32};
use crate::exits::{Misses, Release};
use crate::tlb::{ATOMIC, Layout, WRITE};
use fyrun_arm64::atomic::{AtomicInsn, AtomicOp};
use fyrun_arm64::{Instruction, IsaExt, MemExt, decode};
use fyrun_types::VmmError;

pub(crate) fn supported(t: AtomicInsn) -> bool {
    matches!(t.bytes, 4 | 8) && matches!(t.op, AtomicOp::Cas | AtomicOp::Swp | AtomicOp::LdAdd)
}

fn pack_lse(t: AtomicInsn) -> u32 {
    let op = match t.op {
        AtomicOp::Cas => 0,
        AtomicOp::Swp => 1,
        AtomicOp::LdAdd => 2,
        _ => unreachable!(),
    };
    u32::from_le_bytes([t.bytes, t.rs, t.rt, op])
}

#[allow(unsafe_code)]
pub(crate) extern "C" fn lse_guarded(ctx: *mut JitContext, pa: u64, packed: u32) -> u32 {
    // SAFETY: The trampoline lends this vCPU context exclusively to generated
    // code and pins its shared monitor for the whole native entry.
    let ctx = unsafe { &mut *ctx };
    let monitor = unsafe { &*ctx.monitor };
    let [bytes, rs, rt, op] = packed.to_le_bytes();
    let rs_val = ctx.x.get(rs as usize).copied().unwrap_or(0);
    let rt_val = ctx.x.get(rt as usize).copied().unwrap_or(0);
    let (op, operand, compare, dst) = match op {
        0 => (AtomicOp::Cas, rt_val, rs_val, rs),
        1 => (AtomicOp::Swp, rs_val, 0, rt),
        2 => (AtomicOp::LdAdd, rs_val, 0, rt),
        _ => unreachable!(),
    };
    let ptr = ctx.ram.wrapping_add(pa as usize);
    // SAFETY: ATOMIC | WRITE verified aligned, pinned, non-code RAM for
    // this width. The busy branch dropped the resident before this call.
    match unsafe { monitor.native_lse(pa, ptr, op, operand, compare, bytes) } {
        Ok(old) => {
            if dst != 31 {
                ctx.x[dst as usize] = old;
            }
            ctx.refresh_reservations(monitor);
            0
        }
        Err(err) => {
            ctx.exclusive_error = Some(err);
            1
        }
    }
}

impl Encoder {
    pub(crate) fn lse(
        &mut self,
        pc: u64,
        words: &[u32],
        t: AtomicInsn,
        layout: Layout,
        guard: StoreGuard,
    ) -> Result<usize, VmmError> {
        if guard == StoreGuard::Smp {
            self.materialize();
            self.commit_staged_flags();
            self.flush_registers();
        }
        let (misses, busy) = self.prepare_lse(t.rn, t.bytes, layout, guard)?;
        self.record_access(misses, pc, words[0]);
        self.rmw(t);
        if let Some(busy) = busy {
            self.release_resident();
            // Both paths rejoin with empty caches and the current pinned X0.
            self.flush_registers();
            let done = self.jump(None);

            self.patch(busy, self.label())?;
            // The monitor drains residents, including ours. AX and R8 still
            // hold the original VA and the checked TLB entry on this branch.
            self.release_resident();
            self.physical_address(Ax);
            self.call_monitor(LSE_FN, u64::from(pack_lse(t)));
            self.slow_exit(Some(Cc::NotEqual), pc, words[0]);
            self.patch(done, self.label())?;
            return Ok(1);
        }
        // Reuse the lookup only across consecutive, infallible operations
        // with exactly the same address and width. Other native RMWs can
        // still interleave. A changed base needs a fresh lookup and guard.
        let mut count = 1;
        let mut last = t;
        for &word in &words[1..] {
            let dst = if last.op == AtomicOp::Cas {
                last.rs
            } else {
                last.rt
            };
            if dst == t.rn && dst != 31 {
                break;
            }
            let Ok(Instruction::Atomic(next)) = decode(word) else {
                break;
            };
            if !supported(next) || next.rn != t.rn || next.bytes != t.bytes {
                break;
            }
            if last.op == AtomicOp::Cas {
                self.mov(Ax, R11, true);
            }
            self.rmw(next);
            self.hits += 1;
            last = next;
            count += 1;
        }
        Ok(count)
    }

    fn prepare_lse(
        &mut self,
        rn: u8,
        bytes: u8,
        layout: Layout,
        guard: StoreGuard,
    ) -> Result<(Misses, Option<Rel32>), VmmError> {
        let mut misses = Misses::default();
        self.get(Ax, rn, true);
        self.guard_sp(rn, layout, &mut misses);
        if guard == StoreGuard::Smp {
            self.lookup(bytes, false, ATOMIC | WRITE, layout, &mut misses.plain);
            self.mov(R9, Ax, true);
            self.physical_address(R9);
            self.stripe_offset(R9);
            self.mov(R9, Dx, false);
            self.alu_mem(Alu::Add, Dx, CTX, RESIDENTS, true);
            self.alu_mem(Alu::Add, R9, CTX, EXCL_LINES, true);
            // Only a successful locked operation commits a mutation.
            // The monitor closes the gate then drains all published residents.
            self.imm(Cx, 1);
            self.mem(false, &[0x87], Cx as u8, Dx, 0, false);
            self.test(Cx, Cx);
            misses
                .plain
                .push(self.jump(Some(Cc::NotEqual)), ExitEdge::ResidentBusy);
            self.load(Cx, R9, 8, 4, false);
            self.alu_mem(Alu::Or, Cx, R9, 0, true);
            let busy = self.jump(Some(Cc::NotEqual));
            self.host_address();
            Ok((misses, Some(busy)))
        } else {
            // In lock-free SMP, reservation publication drains this native
            // entry first. Slow hardware RMWs can interleave at host atomics.
            self.fast_address_guarded(bytes, false, ATOMIC | WRITE, layout, guard, &mut misses)?;
            Ok((misses, None))
        }
    }

    fn rmw(&mut self, t: AtomicInsn) {
        let wide = t.bytes == 8;
        if t.op == AtomicOp::Cas {
            self.mov(R11, Ax, true);
            self.get(Ax, t.rs, false);
            self.get(R9, t.rt, false);
            self.locked_cmpxchg(R11, R9, t.bytes);
            // A successful dword CMPXCHG need not write EAX.
            if !wide {
                self.mov(Ax, Ax, false);
            }
            self.put(t.rs, false, Ax);
        } else {
            self.get(R9, t.rs, false);
            if t.op == AtomicOp::Swp {
                self.mem(wide, &[0x87], R9 as u8, Ax, 0, false);
            } else {
                self.bytes.push(0xf0);
                self.mem(wide, &[0x0f, 0xc1], R9 as u8, Ax, 0, false);
            }
            self.put(t.rt, false, R9);
        }
    }
    pub(crate) fn release_resident(&mut self) {
        self.mem(false, &[0xc7], 0, Dx, 0, false);
        self.bytes.extend([0; 4]);
    }
}

enum Update {
    Logic(Alu),
    Extrema(Cc),
}

pub(crate) struct CasLoop {
    rs: u8,
    rt: u8,
    rn: u8,
    bytes: u8,
    update: Update,
}

impl CasLoop {
    pub fn decode(insn: Instruction) -> Option<Self> {
        match insn {
            Instruction::Atomic(t) => {
                let op = match t.op {
                    AtomicOp::LdSet => Alu::Or,
                    AtomicOp::LdEor => Alu::Xor,
                    AtomicOp::LdClr => Alu::And,
                    _ => return None,
                };
                Some(Self {
                    rs: t.rs,
                    rt: t.rt,
                    rn: t.rn,
                    bytes: t.bytes,
                    update: Update::Logic(op),
                })
            }
            Instruction::MemExt(MemExt::IsaExt(IsaExt::AtomicExtrema {
                rs,
                rt,
                rn,
                bytes,
                signed,
                min,
                ..
            })) => {
                let cc = match (signed, min) {
                    (true, true) => Cc::Less,
                    (true, false) => Cc::Greater,
                    (false, true) => Cc::Below,
                    (false, false) => Cc::Above,
                };
                Some(Self {
                    rs,
                    rt,
                    rn,
                    bytes,
                    update: Update::Extrema(cc),
                })
            }
            _ => None,
        }
    }
}

impl Encoder {
    pub(crate) fn cas_loop(
        &mut self,
        pc: u64,
        word: u32,
        t: CasLoop,
        layout: Layout,
        guard: StoreGuard,
    ) -> Result<(), VmmError> {
        // Finish allocating reads before any guard. R11 survives lookup and resident publication.
        self.get(R11, t.rs, false);
        let (mut misses, busy) = self.prepare_lse(t.rn, t.bytes, layout, guard)?;
        self.mov(R9, R11, true);
        if matches!(t.update, Update::Logic(Alu::And)) {
            self.not(R9, true);
        }
        self.mov(R11, Ax, true);
        self.imm(R8, 16);
        // A failed CMPXCHG refreshes only the low operand width of AX. MOVZX
        // ensures all unused high bits stay zero on success and every retry.
        self.load(Ax, R11, 0, t.bytes, false);
        let retry = self.label();
        self.mov(Cx, Ax, true);
        match t.update {
            Update::Logic(op) => self.alu(op, Cx, R9, true),
            Update::Extrema(cc) => {
                self.cmp_width(R9, Ax, t.bytes);
                self.cmov(cc, Cx, R9, true);
            }
        }
        self.locked_cmpxchg(R11, Cx, t.bytes);
        let committed = self.jump(Some(Cc::Equal));
        self.immediate(Alu::Sub, R8, 1);
        let more = self.jump(Some(Cc::NotEqual));
        self.patch(more, retry)?;
        let failed = self.jump(None);
        if let Some(busy) = busy {
            misses.release = Some(Release::Resident {
                busy,
                exhausted: Some(failed),
            });
        } else {
            misses.plain.push(failed, ExitEdge::CasExhausted);
        }
        self.patch(committed, self.label())?;
        if guard == StoreGuard::Smp {
            self.release_resident();
        }
        self.record_access(misses, pc, word);
        self.put(t.rt, false, Ax);
        Ok(())
    }
}
