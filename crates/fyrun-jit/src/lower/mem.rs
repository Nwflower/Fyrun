use crate::ExitEdge;
use crate::abi::{CTX, EXCL_ACTIVE, EXCL_LINES, FAST, FAST_EL0, SP_REG};
use crate::emit::sse::Xmm::X0;
use crate::emit::x64::{Alu::*, Cc, Encoder, Reg, Reg::*, Shift::*};
use crate::exits::{ExitAction, Misses, Release, UpStore};
use crate::tlb::{ATOMIC, EXCLUSIVE, Entry, Layout, READ, WRITE};
use fyrun_arm64::{Index, Instruction, MemExt, Operand, Transfer};
use fyrun_types::VmmError;
use std::mem::offset_of;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum StoreGuard {
    Up,
    Smp,
    None,
}
impl StoreGuard {
    pub(crate) fn from_mode(smp: bool, lockfree: bool) -> Self {
        match (smp, lockfree) {
            (false, _) => Self::Up,
            (true, true) => Self::None,
            (true, false) => Self::Smp,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) struct AddrPolicy {
    pub table: i32,
    pub allow_unaligned: bool,
}

impl AddrPolicy {
    pub(crate) const PLAIN: Self = Self {
        table: FAST,
        allow_unaligned: true,
    };
    pub(crate) const ALIGNED: Self = Self {
        table: FAST,
        allow_unaligned: false,
    };
    pub(crate) fn unprivileged(el0: bool) -> Self {
        Self {
            table: if el0 { FAST_EL0 } else { FAST },
            allow_unaligned: true,
        }
    }
}

/// Shared by compilation and pre-step refill. Literal encodings have no Rn.
#[derive(Clone, Copy)]
pub(crate) struct Access {
    pub transfer: Transfer,
    pub literal: Option<u64>,
    pub(crate) narrow: bool,
}

impl Access {
    pub fn decode(insn: Instruction, pc: u64) -> Option<Self> {
        let (transfer, literal, narrow) = match insn {
            Instruction::Memory(t) | Instruction::MemExt(MemExt::NonTemporal(t)) => {
                (t, None, false)
            }
            Instruction::MemExt(MemExt::Signed(t, narrow)) => (t, None, narrow),
            Instruction::MemExt(MemExt::Literal(t, offset)) => {
                (t, Some(pc.wrapping_add(offset)), false)
            }
            _ => return None,
        };
        // LDTR/STTR require an unprivileged translation even on an EL1 hit.
        if transfer.index == Index::Unprivileged {
            return None;
        }
        Some(Self {
            transfer,
            literal,
            narrow,
        })
    }

    pub(crate) fn permission(self) -> u32 {
        if self.transfer.load { READ } else { WRITE }
    }

    // Called after guarding SP. A naturally aligned power-of-two span of at
    // most 16 bytes can neither straddle a translation granule nor wrap.
    fn proven_no_page_cross(self, layout: Layout) -> bool {
        let t = self.transfer;
        let total = u64::from(t.bytes) * if t.second.is_some() { 2 } else { 1 };
        if let Some(va) = self.literal {
            let shift = layout.shift(va);
            return (!layout.check_alignment || va.is_multiple_of(u64::from(t.bytes)))
                && va
                    .checked_add(total - 1)
                    .is_some_and(|end| end >> shift == va >> shift);
        }
        t.rn == 31
            && layout.check_sp
            && total <= 16
            && match (t.index, t.offset) {
                (Index::Post, _) => true,
                (Index::Offset | Index::Pre, Operand::Immediate(off)) => off.is_multiple_of(total),
                _ => false,
            }
    }

    pub(crate) fn fixed(self) -> Option<i32> {
        let t = self.transfer;
        if self.literal.is_some() || t.vector || t.index != Index::Offset {
            return None;
        }
        match t.offset {
            Operand::Immediate(n) if n.is_multiple_of(u64::from(t.bytes)) => Some(n as i32),
            _ => None,
        }
    }
}

impl Encoder {
    /// AX holds the base. Only the fall-through path can reuse this proof.
    pub(super) fn guard_sp(&mut self, rn: u8, layout: Layout, misses: &mut Misses) {
        if rn == 31 && layout.check_sp && !self.sp_aligned_16 {
            self.test_al(15);
            misses
                .plain
                .push(self.jump(Some(Cc::NotEqual)), ExitEdge::SpUnaligned);
            self.sp_aligned_16 = true;
        }
    }

    pub(super) fn writeback(&mut self, t: Transfer) {
        if t.index != Index::Offset {
            let aligned =
                self.sp_aligned_16 && matches!(t.offset, Operand::Immediate(off) if off & 15 == 0);
            self.put(t.rn, true, R11);
            if t.rn == 31 {
                self.sp_aligned_16 = aligned;
            }
        }
    }

    pub(crate) fn grouped_memory(
        &mut self,
        node: &crate::ir::IrNode,
        access: Access,
        span: &crate::ir::Span,
        layout: Layout,
        guard: StoreGuard,
    ) -> Result<(), VmmError> {
        let t = access.transfer;
        let rn = t.rn;
        let index = self.prefix as usize;
        let off = access
            .fixed()
            .ok_or(VmmError::Unsupported("non-fixed memory group"))?;
        if index == span.first {
            self.check_group(node, access, span, layout, guard, off)?;
        } else {
            // HITS counts completed transfers, independent of lookup count.
            self.hits += 1;
        }
        let base = if span.adjacent {
            // fixed() excludes vectors. Scalar transfers and allocation leave AX live.
            Ax
        } else if index == span.first {
            self.save_base(rn)
        } else {
            self.saved_base(rn)
        };
        self.transfer_at(access, base, off - span.min, guard);
        if !span.adjacent && index == span.last {
            self.release_base(rn);
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn check_group(
        &mut self,
        node: &crate::ir::IrNode,
        a: Access,
        span: &crate::ir::Span,
        layout: Layout,
        guard: StoreGuard,
        off: i32,
    ) -> Result<(), VmmError> {
        let t = a.transfer;
        let mut misses = Misses::default();
        let mut first_only = crate::exits::Sites::default();
        let sp = t.rn == 31 && layout.check_sp;
        if sp && self.sp_aligned_16 && off != 0 {
            self.lea(Ax, SP_REG, off);
        } else {
            self.get(Ax, t.rn, true);
            if sp {
                self.guard_sp(t.rn, layout, &mut misses);
            } else if layout.check_alignment && span.align > 1 {
                self.test_al(span.align - 1);
                misses
                    .plain
                    .push(self.jump(Some(Cc::NotEqual)), ExitEdge::TlbTagOrAlign);
            }
            if off != 0 {
                self.lea(Ax, Ax, off);
            }
        }
        // Validate the first transfer itself before any exit can retire it.
        // In particular a pair or legal unaligned access may straddle a page.
        let size = t.bytes * if t.second.is_some() { 2 } else { 1 };
        let last = if a.proven_no_page_cross(layout) {
            None
        } else if !sp && !layout.check_alignment && size > 1 {
            Some(size - 1)
        } else {
            t.second.map(|_| t.bytes)
        };
        self.lookup_span(FAST, 1, last, span.permission, layout, &mut misses.plain);
        debug_assert!(span.permission != WRITE || guard != StoreGuard::Smp);
        if span.permission == WRITE && guard == StoreGuard::Up {
            // Guard before FirstOnly, which can still commit the first write.
            // No helper can publish another reservation inside the group.
            self.up_store_guard(
                UpStore::Virtual {
                    offset: span.min - off,
                    len: span.end - span.min,
                },
                &mut misses,
            );
        }
        // With alignment checks off, a Normal RAM hit covers even unaligned
        // scalar transfers as long as both edges stay on the matched page.
        // CX is the matched page tag. Mixed layouts leave the VA[55]-selected
        // mask in R9. Compare both extremes against CX, including VA wrap.
        for edge in [span.min, span.end - 1] {
            if (off..off + i32::from(size)).contains(&edge) {
                continue;
            }
            self.lea(Dx, Ax, edge - off);
            if layout.lower == layout.upper {
                self.immediate(And, Dx, -1 << layout.lower);
            } else {
                self.alu(And, Dx, R9, true);
            }
            self.alu(Cmp, Dx, Cx, true);
            first_only.push(self.jump(Some(Cc::NotEqual)), ExitEdge::Unknown);
        }
        self.record_access(misses, node.pc, node.word);
        if !first_only.is_empty() {
            // Retire the validated transfer and redispatch at the next instruction.
            self.defer(
                Misses::plain(first_only),
                node.pc.wrapping_add(4),
                ExitAction::FirstOnly(a, guard),
                1,
            );
        }
        self.host_address();
        if off != span.min {
            self.lea(Ax, Ax, span.min - off);
        }
        Ok(())
    }

    pub(crate) fn memory(
        &mut self,
        pc: u64,
        word: u32,
        access: Access,
        layout: Layout,
        guard: StoreGuard,
    ) -> Result<(), VmmError> {
        self.memory_with(pc, word, access, layout, guard, AddrPolicy::PLAIN)
    }

    pub(crate) fn memory_with(
        &mut self,
        pc: u64,
        word: u32,
        access: Access,
        layout: Layout,
        guard: StoreGuard,
        policy: AddrPolicy,
    ) -> Result<(), VmmError> {
        let t = access.transfer;
        if t.vector {
            self.guard_fp(pc, word)?;
        }
        let mut misses = Misses::default();
        if let Some(va) = access.literal {
            self.imm(Ax, va);
        } else if let Operand::Immediate(off) = t.offset
            && t.index == Index::Offset
            && (t.rn != 31 || !layout.check_sp || self.sp_aligned_16)
            && off != 0
        {
            let base = if t.rn == 31 {
                SP_REG
            } else {
                self.allocate(t.rn, false)
            };
            self.lea(Ax, base, off as i32);
        } else {
            self.get(Ax, t.rn, true);
            // Finish any allocating reads before the first guard.
            if !matches!(t.offset, Operand::Immediate(_)) {
                self.operand(t.offset, true);
            }
            self.guard_sp(t.rn, layout, &mut misses);
            match t.offset {
                Operand::Immediate(off) => match t.index {
                    Index::Offset if off == 0 => {}
                    Index::Offset => self.lea(Ax, Ax, off as i32),
                    Index::Pre => {
                        self.lea(Ax, Ax, off as i32);
                        self.mov(R11, Ax, true);
                    }
                    Index::Unprivileged => return Err(VmmError::Unsupported("native LDTR/STTR")),
                    Index::Post => self.lea(R11, Ax, off as i32),
                },
                _ => self.alu(Add, Ax, Dx, true),
            }
        }
        self.fast_address_with(
            t.bytes,
            t.second.is_some(),
            access.permission(),
            layout,
            guard,
            policy,
            access.proven_no_page_cross(layout),
            &mut misses,
        )?;
        self.record_access(misses, pc, word);
        self.transfer_data(access, 0, guard);
        self.writeback(t);
        Ok(())
    }

    pub(crate) fn transfer_data(&mut self, access: Access, offset: i32, guard: StoreGuard) {
        self.transfer_at(access, Ax, offset, guard);
    }

    fn transfer_at(&mut self, access: Access, base: Reg, offset: i32, guard: StoreGuard) {
        let t = access.transfer;
        for (i, r) in [Some(t.rt), t.second].into_iter().flatten().enumerate() {
            let disp = offset + i as i32 * i32::from(t.bytes);
            if t.vector {
                self.vector_transfer(base, disp, r, t.bytes, t.load);
            } else if t.load {
                let dst = if r == 31 { R9 } else { self.allocate(r, true) };
                self.load(dst, base, disp, t.bytes, t.signed);
                if access.narrow {
                    self.mov(dst, dst, false);
                }
            } else {
                let src = if r == 31 {
                    self.imm(R9, 0);
                    R9
                } else {
                    self.allocate(r, false)
                };
                self.store(base, disp, src, t.bytes);
            }
        }
        // UP already checked EXCL_ACTIVE before the transfer or helper-free span.
        if !t.load && guard == StoreGuard::Smp {
            self.unlock_line();
        }
    }

    pub(crate) fn fast_address_guarded(
        &mut self,
        bytes: u8,
        pair: bool,
        permission: u32,
        layout: Layout,
        guard: StoreGuard,
        misses: &mut Misses,
    ) -> Result<(), VmmError> {
        self.fast_address_with(
            bytes,
            pair,
            permission,
            layout,
            guard,
            AddrPolicy::ALIGNED,
            false,
            misses,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn fast_address_with(
        &mut self,
        bytes: u8,
        pair: bool,
        permission: u32,
        layout: Layout,
        guard: StoreGuard,
        policy: AddrPolicy,
        proven_no_page_cross: bool,
        misses: &mut Misses,
    ) -> Result<(), VmmError> {
        let total = bytes * if pair { 2 } else { 1 };
        let unaligned = policy.allow_unaligned
            && !layout.check_alignment
            && permission & (ATOMIC | EXCLUSIVE) == 0
            && !(permission & WRITE != 0 && guard == StoreGuard::Smp)
            && total > 1;
        let (align, last) = if proven_no_page_cross {
            (1, None)
        } else if unaligned {
            (1, Some(total - 1))
        } else {
            (bytes, pair.then_some(bytes))
        };
        self.lookup_span(
            policy.table,
            align,
            last,
            permission,
            layout,
            &mut misses.plain,
        );
        if permission & WRITE != 0 {
            self.store_guard(total, pair.then_some(bytes), guard, misses);
        }
        self.host_address();
        Ok(())
    }
    pub(crate) fn physical_address(&mut self, reg: Reg) {
        self.alu_mem(Add, reg, R8, offset_of!(Entry, pa_delta) as i32, true);
    }
    pub(crate) fn host_address(&mut self) {
        self.alu_mem(Add, Ax, R8, offset_of!(Entry, host_delta) as i32, true);
    }
    fn check_write(&mut self, tag: Reg, misses: &mut Misses) {
        self.alu_mem(Cmp, tag, R8, offset_of!(Entry, wr_tag) as i32, true);
        misses
            .plain
            .push(self.jump(Some(Cc::NotEqual)), ExitEdge::TlbTagOrAlign);
    }

    // R8 and the resolved pointer survive the intervening loop ALU.
    pub(crate) fn reuse_store(
        &mut self,
        pc: u64,
        word: u32,
        access: Access,
        guard: StoreGuard,
    ) -> Result<(), VmmError> {
        let mut misses = Misses::default();
        self.check_write(Cx, &mut misses);
        let t = access.transfer;
        if guard == StoreGuard::Up {
            // The load already converted AX to a host pointer. R8 still
            // names its entry, but R11 need not hold the guest base.
            self.up_store_guard(UpStore::Host { len: t.bytes }, &mut misses);
        } else if guard == StoreGuard::Smp {
            self.get(R11, t.rn, true);
            if t.bytes > 1 {
                self.mov(Dx, R11, false);
                self.immediate(And, Dx, i32::from(t.bytes - 1));
                misses
                    .plain
                    .push(self.jump(Some(Cc::NotEqual)), ExitEdge::TlbTagOrAlign);
            }
            let off = access
                .fixed()
                .ok_or(VmmError::Unsupported("non-fixed loop store"))?;
            self.smp_store_guard(R11, off, None, &mut misses);
        }
        self.record_access(misses, pc, word);
        self.transfer_data(access, 0, guard);
        Ok(())
    }

    pub(crate) fn store_guard(
        &mut self,
        total: u8,
        second: Option<u8>,
        guard: StoreGuard,
        misses: &mut Misses,
    ) {
        match guard {
            StoreGuard::None => {}
            StoreGuard::Up => self.up_store_guard(
                UpStore::Virtual {
                    offset: 0,
                    len: i32::from(total),
                },
                misses,
            ),
            StoreGuard::Smp => self.smp_store_guard(Ax, 0, second, misses),
        }
    }

    fn up_store_guard(&mut self, store: UpStore, misses: &mut Misses) {
        self.memory_imm32(Cmp, CTX, EXCL_ACTIVE, 0);
        misses.up = Some((self.jump(Some(Cc::NotEqual)), store));
    }

    fn smp_store_guard(&mut self, base: Reg, off: i32, second: Option<u8>, misses: &mut Misses) {
        // Hash the physical line, never the host or virtual address.
        self.lea(R9, base, off);
        self.physical_address(R9);
        if let Some(bytes) = second {
            self.mov(Cx, R9, false);
            self.immediate(And, Cx, 63);
            self.immediate(Cmp, Cx, 64 - i32::from(bytes));
            misses
                .plain
                .push(self.jump(Some(Cc::Equal)), ExitEdge::DirectSlow);
        }
        self.stripe_offset(R9);
        self.alu_mem(Add, Dx, CTX, EXCL_LINES, true);
        self.imm(Cx, 1);
        self.mem(false, &[0x87], Cx as u8, Dx, 8, false);
        self.test(Cx, Cx);
        misses
            .plain
            .push(self.jump(Some(Cc::NotEqual)), ExitEdge::StoreLineBusy);
        // The acquire must precede the stripe poll, even on a warm TLB.
        self.memory_imm(Cmp, Dx, 0, 0);
        misses.release = Some(Release::Line(self.jump(Some(Cc::NotEqual))));
    }

    pub(crate) fn stripe_offset(&mut self, pa: Reg) {
        self.mov(Dx, pa, false);
        self.shift(Shr, Dx, 3, false);
        self.immediate(And, Dx, 0xe00);
        self.alu(Add, Dx, pa, false);
        self.immediate(And, Dx, 0xfc0);
    }

    pub(crate) fn unlock_line(&mut self) {
        self.mem(false, &[0xc7], 0, Dx, 8, false);
        self.bytes.extend([0; 4]);
    }

    pub(super) fn vector_transfer(&mut self, base: Reg, disp: i32, reg: u8, bytes: u8, load: bool) {
        if load {
            match bytes {
                16 => self.movdqu_load(X0, base, disp),
                8 => self.movq_load(X0, base, disp),
                _ => {
                    self.load(R9, base, disp, bytes, false);
                    self.movd_to_xmm(X0, R9);
                }
            }
            self.write_vector(reg);
        } else {
            self.read_vector(X0, reg);
            if bytes == 16 {
                self.movdqu_store(base, disp, X0);
            } else if bytes == 8 {
                self.movq_store(base, disp, X0);
            } else {
                self.movq_from_xmm(R9, X0);
                self.store(base, disp, R9, bytes);
            }
        }
    }
}
