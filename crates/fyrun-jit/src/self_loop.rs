//! Unroll helper-free loops whose entire working set fits.
//! The ordinary translation remains the exact tail and FP-disabled path.
use super::abi::{BLOCKS, BUDGET_REG, CTX, FP_ENABLED, HITS, NZCV};
use super::compile::Block;
use super::emit::x64::{Alu, Cc, Encoder, Reg::*, Rel32};
use super::lower::mem::{Access, StoreGuard};
use super::tlb::Layout;
use fyrun_arm64::{Branch, Instruction, IntegerOp, Operand, PauthPolicy, VectorOp, decode};
use fyrun_types::VmmError;

#[derive(Clone, Copy)]
struct Reuse {
    load: usize,
    store: usize,
    save_scratch: bool,
}

struct Plan<'a> {
    gpr: u32,
    xmm: u32,
    accesses: i8,
    body: &'a mut Vec<Instruction>,
    reuse: Option<Reuse>,
}

impl<'a> Plan<'a> {
    fn analyze(
        body: &'a mut Vec<Instruction>,
        words: &[u32],
        policy: PauthPolicy,
    ) -> Option<(Self, Branch)> {
        let mut plan = Self {
            body,
            gpr: 0,
            xmm: 0,
            accesses: 0,
            reuse: None,
        };
        let mut writes_flags = false;
        for (i, &word) in words.iter().enumerate() {
            let insn = decode(word).ok()?;
            match insn {
                Instruction::Branch { kind, offset } => {
                    if offset.wrapping_add(4 * i as u64) != 0 || i >= 63 {
                        return None;
                    }
                    match kind {
                        Branch::Test { rt, .. } => plan.gpr |= 1 << rt,
                        Branch::Direct { link: false } | Branch::Condition(_) => {}
                        _ => return None,
                    }
                    plan.gpr &= 0x7fff_fffe; // X0 and SP never need dynamic slots.
                    plan.reuse = plan.reuse_pair();
                    return (plan.gpr.count_ones() as usize <= super::regalloc::HOST.len()
                        && plan.xmm.count_ones() as usize <= super::xmm_cache::HOST.len())
                    .then_some((plan, kind));
                }
                // The final ALU may define NZCV. No instruction in the body
                // may consume incoming flags or clobber that last definition.
                _ if writes_flags => return None,
                Instruction::Integer { op, rd, rn, .. } => {
                    plan.gpr |= (1 << rd) | (1 << rn);
                    let rhs = match op {
                        IntegerOp::Add { rhs, flags, .. } => {
                            writes_flags = flags;
                            rhs
                        }
                        IntegerOp::Logical { rhs, opc, .. } => {
                            writes_flags = opc == 3;
                            rhs
                        }
                        IntegerOp::Multiply { rm, ra, .. } => {
                            plan.gpr |= (1 << rm) | (1 << ra);
                            Operand::Immediate(0)
                        }
                        IntegerOp::Select { .. } => return None,
                        _ => Operand::Immediate(0),
                    };
                    if let Operand::Shifted { reg, .. } | Operand::Extended { reg, .. } = rhs {
                        plan.gpr |= 1 << reg;
                    }
                }
                Instruction::IntExt(i) if matches!(i.op, fyrun_arm64::ExtOp::Extract(_)) => {
                    plan.gpr |= (1 << i.rd) | (1 << i.rn) | (1 << i.rm);
                }
                Instruction::Memory(t)
                    if !t.vector
                        && matches!(t.offset, Operand::Immediate(_))
                        && t.index != fyrun_arm64::Index::Unprivileged
                        && plan.accesses < 2 =>
                {
                    plan.accesses += 1;
                    plan.gpr |= (1 << t.rn) | (1 << t.rt);
                    if let Some(second) = t.second {
                        plan.gpr |= 1 << second;
                    }
                }
                Instruction::Vector { rd, rn, rm, op }
                    if rd == rn
                        && matches!(
                            op,
                            VectorOp::Add { q: true, .. }
                                | VectorOp::Sub { q: true, .. }
                                | VectorOp::And { q: true }
                                | VectorOp::Orr { q: true }
                                | VectorOp::Eor { q: true }
                        ) =>
                {
                    plan.xmm |= (1 << rd) | (1 << rm);
                }
                Instruction::Nop => {}
                Instruction::Pauth { op: 0..=15, .. } if policy == PauthPolicy::NullCompat => {}
                _ => return None,
            }
            plan.body.push(insn);
        }
        None
    }

    // A stationary load followed only by a test or comparison polls a
    // shared word. Give the producer a chance to run on an SMT sibling.
    fn polls_word(&self, branch: Branch) -> bool {
        let Some((Instruction::Memory(t), rest)) = self.body.split_first() else {
            return false;
        };
        if !t.load || t.index != fyrun_arm64::Index::Offset || t.rt == t.rn || t.second.is_some() {
            return false;
        }
        match branch {
            Branch::Test { rt, .. } => rest.is_empty() && rt == t.rt,
            Branch::Condition(_) => rest.split_last().is_some_and(|(last, setup)| {
                matches!(last, Instruction::Integer { op: IntegerOp::Add { flags: true, .. }, rd: 31, rn, .. } if *rn == t.rt)
                    && setup.iter().all(|op| matches!(op,
                        Instruction::Integer { op: IntegerOp::Move { .. }, rd, .. } if *rd != t.rn && *rd != t.rt))
            }),
            _ => false,
        }
    }

    fn reuse_pair(&self) -> Option<Reuse> {
        if self.accesses != 2 {
            return None;
        }
        let mut memory = self
            .body
            .iter()
            .enumerate()
            .filter_map(|(i, &op)| Some((i, Access::decode(op, 0)?)));
        let (i, load) = memory.next()?;
        let (k, store) = memory.next()?;
        let (a, b) = (load.transfer, store.transfer);
        if !a.load
            || b.load
            || a.second.is_some()
            || b.second.is_some()
            || a.rn != b.rn
            || a.rt == a.rn
            || a.bytes != b.bytes
            || load.fixed()? != store.fixed()?
        {
            return None;
        }
        // With a fully pinned working set, integer() updates in-place
        // immediate adds directly. Other non-select ALUs may use AX/CX/DX
        // but preserve R8/R9/R11. Reject any possible write to the base.
        let mut save_scratch = false;
        for &insn in &self.body[i + 1..k] {
            match insn {
                Instruction::Nop => {}
                Instruction::Integer { rd, rn, op, .. } if rd != a.rn => {
                    save_scratch |= rd == 31
                        || rd != rn
                        || !matches!(op,
                            IntegerOp::Add { rhs: Operand::Immediate(n), .. } if i32::try_from(n).is_ok()
                        );
                }
                _ => return None,
            }
        }
        Some(Reuse {
            load: i,
            store: k,
            save_scratch,
        })
    }

    // For an in-place countdown whose result survives until every guard,
    // recover the previous SUBS in a miss stub instead of four SETcc stores.
    fn countdown(&self, code: &Encoder) -> Option<super::exits::Countdown> {
        let (&last, prefix) = self.body.split_last()?;
        let Instruction::Integer {
            rd,
            rn,
            width,
            op:
                IntegerOp::Add {
                    flags: true,
                    subtract: true,
                    rhs: Operand::Immediate(n),
                },
        } = last
        else {
            return None;
        };
        if rd != rn
            || rd == 31
            || prefix.iter().any(|op| match op {
                Instruction::Integer { rd: dst, .. } => *dst == rd,
                Instruction::IntExt(i) => i.rd == rd,
                Instruction::Memory(t) => {
                    (t.load && (t.rt == rd || t.second == Some(rd)))
                        || (t.rn == rd && t.index != fyrun_arm64::Index::Offset)
                }
                _ => false,
            })
        {
            return None;
        }
        Some(super::exits::Countdown {
            result: code.regs.cached(rd)?,
            amount: i32::try_from(n).ok()?,
            wide: width == 64,
        })
    }

    fn emit(
        &self,
        code: &mut Encoder,
        pc: u64,
        words: &[u32],
        layout: Layout,
        guard: StoreGuard,
    ) -> Result<(), VmmError> {
        for (i, &insn) in self.body.iter().enumerate() {
            match insn {
                Instruction::Integer { op, rd, rn, width } => {
                    code.integer(pc.wrapping_add(i as u64 * 4), op, rd, rn, width);
                }
                Instruction::IntExt(i) => code.int_ext(i)?,
                Instruction::Memory(_) => {
                    let addr = pc.wrapping_add(i as u64 * 4);
                    let access =
                        Access::decode(insn, addr).ok_or(VmmError::Unsupported("loop transfer"))?;
                    if let Some(pair) = self.reuse.filter(|pair| pair.store == i) {
                        if pair.save_scratch {
                            code.mov(Ax, R11, true);
                            code.mov(Cx, R9, true);
                        }
                        code.reuse_store(addr, words[i], access, guard)?;
                    } else {
                        code.memory(addr, words[i], access, layout, guard)?;
                        if self.reuse.is_some_and(|p| p.load == i && p.save_scratch) {
                            code.mov(R11, Ax, true);
                            code.mov(R9, Cx, true);
                        }
                    }
                }
                Instruction::Vector { rd, rm, op, .. } => {
                    let (dst, src) = code
                        .vector_pair(rd, rm)
                        .ok_or(VmmError::Unsupported("unmapped loop vector"))?;
                    match op {
                        VectorOp::Add { bits, .. } => code.padd(bits, dst, src),
                        VectorOp::Sub { bits, .. } => code.psub(bits, dst, src),
                        VectorOp::And { .. } => code.pand(dst, src),
                        VectorOp::Orr { .. } => code.por(dst, src),
                        VectorOp::Eor { .. } => code.pxor(dst, src),
                        _ => return Err(VmmError::Unsupported("unexpected loop vector")),
                    }
                }
                Instruction::Nop | Instruction::Pauth { .. } => {}
                _ => return Err(VmmError::Unsupported("unexpected loop instruction")),
            }
            code.prefix += 1;
        }
        Ok(())
    }
}

impl Encoder {
    fn loop_exit(&mut self, branch: Branch) -> Option<Rel32> {
        let cc = match branch {
            // Each repeated body kills the incoming definition before any
            // observer. Keep EFLAGS live all the way to the shared exit.
            Branch::Condition(0) if self.pending.is_some() => Cc::NotEqual,
            Branch::Condition(1) if self.pending.is_some() => Cc::Equal,
            Branch::Condition(cond) if cond < 14 => self.condition(cond ^ 1),
            Branch::Test { rt, mask, nonzero } => {
                self.materialize();
                self.get(Ax, rt, false);
                self.imm(Dx, mask);
                self.test(Ax, Dx);
                if nonzero { Cc::Equal } else { Cc::NotEqual }
            }
            _ => return None,
        };
        Some(self.jump(Some(cc)))
    }

    fn spill_loop(&mut self) {
        self.regs.spill(self);
        self.spill_vectors(self.vectors);
    }
}

impl Block {
    pub(super) fn self_loop(
        &mut self,
        pc: u64,
        words: &[u32],
        policy: PauthPolicy,
        layout: Layout,
        smp: bool,
        guard: StoreGuard,
    ) -> Result<(), VmmError> {
        let Some((plan, branch)) = Plan::analyze(&mut self.loop_body, words, policy) else {
            return Ok(());
        };
        // One mapping must survive the entire batch, including the poll.
        // Memory loops can reuse all three temporaries between load/store.
        let mut scratch = 0u16;
        for op in plan.body.iter() {
            if let Instruction::Memory(t) = op {
                scratch |= Encoder::transfer_scratch(*t, layout, guard);
            }
        }
        if plan
            .reuse
            .is_some_and(|pair| pair.save_scratch || guard == StoreGuard::Smp)
        {
            scratch |= super::regalloc::VOLATILE;
        }
        if self.code.simd.check_irq || self.code.simd.check_tlbi {
            scratch |= 1 << R11 as u8;
        }
        if matches!(branch, Branch::Condition(8..=13)) {
            scratch |= 1 << R8 as u8;
        }
        if (plan.gpr.count_ones() + scratch.count_ones()) as usize > super::regalloc::HOST.len() {
            return Ok(());
        }
        self.code.reserve_gprs(scratch);
        let len = plan.body.len() as i8 + 1;
        // Preserve the original JIT v2 maximum native polling interval.
        let copies = (64 / len).min(if plan.accesses == 0 {
            12
        } else if plan.reuse.is_some() && guard != StoreGuard::Smp {
            8
        } else {
            4
        });
        let batch = copies * len;
        let code = &mut self.code;
        code.immediate(Alu::Cmp, BUDGET_REG, i32::from(batch));
        let short = code.jump(Some(Cc::Below));
        let disabled = (plan.xmm != 0).then(|| {
            code.memory_imm32(Alu::Cmp, CTX, FP_ENABLED, 0);
            code.jump(Some(Cc::Equal))
        });
        for r in 0..32 {
            if plan.gpr & (1 << r) != 0 {
                code.allocate(r, false);
                // A miss in the first copy can observe values carried from
                // the previous batch, before this copy rewrites them.
                if plan.accesses != 0 {
                    code.allocate(r, true);
                }
            }
            if plan.xmm & (1 << r) != 0 {
                code.pin_vector(r, plan.accesses != 0);
            }
        }
        let countdown = if plan.accesses != 0 && matches!(branch, Branch::Condition(0 | 1)) {
            plan.countdown(code)
        } else {
            None
        };
        let head = code.label();
        code.sp_aligned_16 = false;
        let mut exits = [None; 12];
        for n in 1..=copies {
            code.pending = None;
            code.loop_blocks = n;
            let first_miss = code.exits.len();
            plan.emit(code, pc, words, layout, guard)?;
            if n > 1
                && let Some(flags) = countdown
            {
                for exit in &mut code.exits[first_miss..] {
                    exit.countdown = Some(flags);
                }
            }
            code.prefix += 1;
            if let Some(exit) = code.loop_exit(branch) {
                exits[(n - 1) as usize] = Some(exit);
            }
            // A miss before the next definition observes this copy's NZCV.
            // Leave the last definition live for both shared exit paths.
            if plan.accesses != 0 && n < copies && countdown.is_none() {
                code.materialize();
            }
        }
        code.write_flags(code.pending, NZCV);
        code.immediate(Alu::Sub, BUDGET_REG, i32::from(batch));
        code.add_stat(BLOCKS, copies);
        code.add_stat(HITS, code.hits);
        if smp && plan.polls_word(branch) {
            code.bytes.extend([0xf3, 0x90]); // PAUSE once per completed polling batch.
        }
        let stop = code.poll()?;
        code.immediate(Alu::Cmp, BUDGET_REG, i32::from(batch));
        let again = code.jump(Some(Cc::AboveEqual));
        code.patch(again, head)?;
        for edge in stop {
            code.patch(edge, code.label())?;
        }
        code.spill_loop();
        // Recheck even the single-iteration budget before entering the tail.
        let recheck = code.jump(None);
        code.patch(recheck, self.body)?;

        if exits[0].is_some() {
            for (i, edge) in exits.iter_mut().enumerate() {
                let Some(site) = *edge else { break };
                let n = (i + 1) as i8;
                code.patch(site, code.label())?;
                if code.collect_stats {
                    code.imm(Ax, n as u64);
                }
                code.imm(Dx, (n * len) as u64);
                if code.collect_stats && plan.accesses != 0 {
                    code.imm(Cx, (plan.accesses * n) as u64);
                }
                *edge = Some(code.jump(None));
            }
            for edge in exits.into_iter().flatten() {
                code.patch(edge, code.label())?;
            }
            code.write_flags(code.pending, NZCV);
            code.spill_loop();
            if code.collect_stats {
                code.mem(true, &[0x01], Ax as u8, CTX, BLOCKS, false);
            }
            code.alu(Alu::Sub, BUDGET_REG, Dx, true);
            if code.collect_stats && plan.accesses != 0 {
                code.mem(true, &[0x01], Cx as u8, CTX, HITS, false);
            }
            self.direct(pc.wrapping_add(4 * len as u64));
        }
        let code = &mut self.code;
        code.prefix = 0;
        // The short-budget entry bypasses the whole batch, including its guards.
        code.sp_aligned_16 = false;
        code.loop_blocks = 0;
        code.hits = 0;
        code.regs = Default::default();
        code.vectors = Default::default();
        code.pending = None;
        for edge in [Some(short), disabled].into_iter().flatten() {
            code.patch(edge, code.label())?;
        }
        Ok(())
    }
}

#[test]
fn emitted_loop_counter_updates_follow_build_mode() -> Result<(), VmmError> {
    // LDR X4,[X1]; SUBS X2,X2,#1; B.NE back. Exercise both batch and early exits.
    let code = super::emit::x64::inspect_block(&[0xf940_0024, 0xf100_0442, 0x54ff_ffc1], false)?;
    let enabled = cfg!(any(debug_assertions, feature = "jit-stats"));
    for (offset, reg) in [(BLOCKS, Ax), (HITS, Cx)] {
        let disp = offset as u8;
        let imm_add = [0x49, 0x83, 0x42, disp];
        let reg_add = [0x49, 0x01, 0x42 | ((reg as u8) << 3), disp];
        assert_eq!(code.windows(4).any(|w| w == imm_add), enabled);
        assert_eq!(code.windows(4).any(|w| w == reg_add), enabled);
    }
    Ok(())
}

#[test]
fn rotated_countdown_preserves_flags_on_second_copy_miss() -> Result<(), VmmError> {
    use crate::fast_traps::tests::{check, pair, setup};
    use fyrun_machine_arm64::platform::RAM_BASE;
    use fyrun_types::{Gpa, GuestMemory};

    let words = [
        0xf940_003f, // LDR XZR,[X1] warms the last word of the mapped page.
        0x93c2_0442, // ROR X2,X2,#1
        0xf840_8424, // LDR X4,[X1],#8
        0xf100_0442, // SUBS X2,X2,#1
        0x54ff_ffa1, // B.NE back to ROR
    ];
    let (m, mut s) = setup(&words, &[])?;
    let value = 0x0123_4567_89ab_cdefu64;
    m.memory()
        .write_gpa(Gpa(RAM_BASE + 12 * 4096 - 8), &value.to_le_bytes())?;
    s.x[1] = 0x5ff8;
    s.x[2] = 4;
    let load_pc = s.pc + 8;
    let (mut j, mut v) = pair(&m, s, PauthPolicy::FullQarma5)?;
    check(&mut j, &mut v, 1)?;

    // Admit a full four-copy batch. Stop before retrying the unmapped
    // second load so an exception handler cannot obscure the exit state.
    assert_eq!(j.run_one_block_checking_xmm(16)?, (5, true));
    assert_eq!(v.run(5)?.retired, 5);
    let expected = v.state();
    assert_eq!(expected.pstate.nzcv, 0b0010);
    assert_eq!(
        (expected.x[2], expected.x[4], expected.pc),
        (1 << 63, value, load_pc)
    );
    assert_eq!(j.state().pstate.nzcv, expected.pstate.nzcv);
    assert_eq!(j.state(), expected);
    Ok(())
}

#[test]
fn resident_rotates_match_short_budgets_and_polled_backedges() -> Result<(), VmmError> {
    use crate::fast_traps::tests::{check, pair, setup};
    for count in [6, 7, 8] {
        let mut words: Vec<u32> = (1..=count)
            .map(|r| 0x1380_1800 | r << 16 | r << 5 | r)
            .collect();
        words.push(0x1800_0000 - count); // B back to first rotate
        let block = super::compile::compile(
            0,
            &words,
            Layout::new(&fyrun_arm64::CpuState::default(), 256),
            PauthPolicy::NullCompat,
            false,
            Default::default(),
        )?;
        // Full unroll plus the original one-iteration tail.
        let mut rotate = Encoder::default();
        rotate.shift(super::emit::x64::Shift::Ror, R13, 6, false);
        assert_eq!(
            block
                .code
                .bytes
                .windows(rotate.bytes.len())
                .filter(|b| *b == rotate.bytes)
                .count(),
            64 / words.len() + 1
        );
        let (m, mut s) = setup(&words, &[])?;
        s.x = std::array::from_fn(|i| 0xffff_ffff_1234_0000 | i as u64);
        let (mut j, mut v) = pair(&m, s, PauthPolicy::FullQarma5)?;
        for budget in [63, 64, 65, 257] {
            assert_eq!(check(&mut j, &mut v, budget)?, 0);
        }
    }
    Ok(())
}
