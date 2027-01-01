//! Naturally aligned RAM only. Locked x86 operations also order acquire/release forms.
use super::mem::StoreGuard;
use crate::ExitEdge;
use crate::abi::{CTX, EXCL_LINES, JitContext, LSE_FN, RESIDENTS};
use crate::emit::x64::{Alu, Cc, Encoder, Reg, Reg::*, Rel32, Shift};
use crate::exits::{Misses, Release};
use crate::tlb::{ATOMIC, Layout, WRITE};
use fyrun_arm64::atomic::{AtomicInsn, AtomicOp};
use fyrun_arm64::{Instruction, IsaExt, MemExt, Pair, PairKind, decode};
use fyrun_types::VmmError;

pub(crate) fn supported(t: AtomicInsn) -> bool {
    matches!(t.bytes, 1 | 2 | 4 | 8)
        && matches!(t.op, AtomicOp::Cas | AtomicOp::Swp | AtomicOp::LdAdd)
}

#[allow(unsafe_code)]
pub(crate) extern "C" fn lse_guarded(ctx: *mut JitContext, pa: u64, word: u32) -> u32 {
    // SAFETY: The trampoline lends this vCPU context exclusively to generated
    // code and pins its shared monitor for the whole native entry.
    let ctx = unsafe { &mut *ctx };
    let monitor = unsafe { &*ctx.monitor };
    let ptr = ctx.ram.wrapping_add(pa as usize);
    let reg = |r: u8| ctx.x.get(r as usize).copied().unwrap_or(0);
    // Use the original instruction so the helper agrees with the lowerer on
    // register pairs, widths and operation without a second opcode mapping.
    // SAFETY: prepare_lse checked aligned, pinned, non-code ATOMIC | WRITE
    // RAM for this instruction. CASP also checked host alignment and CX16.
    // The busy branch dropped its resident before entering the monitor.
    let result = match decode(word) {
        Ok(Instruction::Atomic(t)) => {
            let (operand, compare, dst) = if t.op == AtomicOp::Cas {
                (reg(t.rt), reg(t.rs), t.rs)
            } else {
                (reg(t.rs), 0, t.rt)
            };
            unsafe { monitor.native_lse(pa, ptr, t.op, operand, compare, t.bytes) }
                .map(|old| (dst, old, None))
        }
        Ok(Instruction::MemExt(MemExt::IsaExt(IsaExt::AtomicExtrema {
            rs,
            rt,
            bytes,
            signed,
            min,
            ..
        }))) => unsafe { monitor.native_extrema(pa, ptr, reg(rs), bytes, signed, min) }
            .map(|old| (rt, old, None)),
        Ok(Instruction::AtomicPair(p)) if p.kind == PairKind::Cas => {
            let bits = p.bytes * 4;
            let mask = fyrun_arm64::native::ones(bits);
            let pair = |r| u128::from(reg(r) & mask) | (u128::from(reg(r + 1) & mask) << bits);
            unsafe { monitor.native_casp(pa, ptr, pair(p.rs), pair(p.rt), p.bytes) }
                .map(|old| (p.rs, old as u64 & mask, Some((old >> bits) as u64)))
        }
        _ => unreachable!(),
    };
    match result {
        Ok((dst, old, high)) => {
            if dst != 31 {
                ctx.x[dst as usize] = old;
            }
            if let Some(value) = high
                && dst + 1 != 31
            {
                ctx.x[dst as usize + 1] = value;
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
    fn begin_lse(&mut self, guard: StoreGuard) {
        if guard == StoreGuard::Smp {
            self.materialize();
            self.flush_vectors();
            // The flush reset the allocator, including prepare_gprs' scratch mask.
            self.reserve_gprs(crate::regalloc::VOLATILE);
        }
    }

    fn finish_guarded_lse(&mut self, busy: Rel32, pc: u64, word: u32) -> Result<(), VmmError> {
        self.release_resident();
        // Both paths rejoin with empty caches and the current pinned X0.
        self.flush_registers();
        let done = self.jump(None);
        self.patch(busy, self.label())?;
        // The monitor drains residents, including ours. AX and R8 still
        // hold the original VA and the checked TLB entry on this branch.
        self.release_resident();
        self.physical_address(Ax);
        self.call_monitor(LSE_FN, u64::from(word));
        self.slow_exit(Some(Cc::NotEqual), pc, word);
        self.patch(done, self.label())
    }

    pub(crate) fn lse(
        &mut self,
        pc: u64,
        words: &[u32],
        t: AtomicInsn,
        layout: Layout,
        guard: StoreGuard,
    ) -> Result<usize, VmmError> {
        self.begin_lse(guard);
        let (misses, busy) = self.prepare_lse(t.rn, t.bytes, layout, guard)?;
        self.record_access(misses, pc, words[0]);
        self.rmw(t);
        if let Some(busy) = busy {
            self.finish_guarded_lse(busy, pc, words[0])?;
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
        if t.op == AtomicOp::Cas {
            self.mov(R11, Ax, true);
            self.get(Ax, t.rs, false);
            self.get(R9, t.rt, false);
            self.locked_cmpxchg(R11, R9, t.bytes);
            // On success even a dword CMPXCHG need not write EAX.
            self.zero_extend(Ax, t.bytes);
            self.put(t.rs, false, Ax);
        } else {
            self.get(R9, t.rs, false);
            self.exchange(Ax, R9, t.bytes, t.op == AtomicOp::LdAdd);
            if t.bytes < 4 {
                self.zero_extend(R9, t.bytes);
            }
            self.put(t.rt, false, R9);
        }
    }

    fn pack_words(&mut self, dst: Reg, first: u8) {
        self.get(dst, first, false);
        self.mov(dst, dst, false);
        self.get(Cx, first + 1, false);
        self.shift(Shift::Shl, Cx, 32, true);
        self.alu(Alu::Or, dst, Cx, true);
    }

    pub(crate) fn casp(
        &mut self,
        pc: u64,
        word: u32,
        p: Pair,
        layout: Layout,
        guard: StoreGuard,
    ) -> Result<(), VmmError> {
        self.begin_lse(guard);
        let (misses, busy) = self.prepare_lse(p.rn, p.bytes, layout, guard)?;
        self.record_access(misses, pc, word);
        self.mov(R11, Ax, true);
        if p.bytes == 8 {
            self.pack_words(Ax, p.rs);
            self.pack_words(R9, p.rt);
            self.locked_cmpxchg(R11, R9, 8);
            self.mov(Cx, Ax, false);
            self.shift(Shift::Shr, Ax, 32, true);
            self.put(p.rs, false, Cx);
            self.put(p.rs + 1, false, Ax);
        } else {
            // RDX:RAX = expected/old, RCX:RBX = desired. Preserve the resident
            // in R8 and borrow the cache's RBX only after all allocating reads.
            if busy.is_some() {
                self.mov(R8, Dx, true);
            }
            self.get(Ax, p.rs, false);
            self.get(Dx, p.rs + 1, false);
            self.get(R9, p.rt, false);
            self.get(Cx, p.rt2, false);
            self.push(Bx);
            self.mov(Bx, R9, true);
            self.locked_cmpxchg16b(R11);
            self.pop(Bx);
            self.put(p.rs, false, Ax);
            self.put(p.rs + 1, false, Dx);
            if busy.is_some() {
                self.mov(Dx, R8, true);
            }
        }
        if let Some(busy) = busy {
            self.finish_guarded_lse(busy, pc, word)?;
        }
        Ok(())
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
        self.begin_lse(guard);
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
        if busy.is_some() {
            misses.release = Some(Release::Resident(failed));
        } else {
            misses.plain.push(failed, ExitEdge::CasExhausted);
        }
        self.patch(committed, self.label())?;
        self.record_access(misses, pc, word);
        self.put(t.rt, false, Ax);
        if let Some(busy) = busy {
            self.finish_guarded_lse(busy, pc, word)?;
        }
        Ok(())
    }
}
