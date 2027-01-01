use super::abi::*;
use super::emit::x64::{Alu, Cc, Encoder, Reg::*, Rel32};
use super::ir::{Ir, IrNode};
use super::lower::mem::StoreGuard;
use super::lower::neon_fp_idx::IndexedFp;
use super::tlb::Layout;
use fyrun_arm64::{
    Branch, ExtOp, FloatOp, Instruction, IntExt, IntegerOp, IsaExt, MemExt, PauthPolicy,
};
use fyrun_types::VmmError;

#[derive(Default)]
pub struct Block {
    pub code: Encoder,
    pub body: usize,
    pub hot_len: usize,
    pub start_pc: u64,
    pub chain_shift: u8,
    pub edges: Vec<(Rel32, u64)>,
    pub loop_body: Vec<Instruction>,
    pub lowered_insns: u32,
    pub terminal: bool,
    pub variable: bool,
    pub head_exclusive: bool,
    pub store_mode_independent: bool,
}

#[derive(Default)]
pub(super) struct CompileScratch {
    ir: Ir,
    pub block: Block,
    pub telemetry_enabled: bool,
}

impl CompileScratch {
    pub fn for_engine() -> Self {
        // Pay for the common buffers once per vCPU. Span and horizon storage
        // stays lazy for engines that only see short scalar blocks.
        let mut scratch = Self::default();
        scratch.ir.nodes.reserve(64);
        let block = &mut scratch.block;
        block.loop_body.reserve(64);
        block.edges.reserve(3);
        block.code.bytes.reserve(64 * 1024);
        block.code.exits.reserve(128);
        block.code.cold_sites.reserve(512);
        block.code.ibtc_miss_sites.reserve(6);
        block.code.up_probe_sites.reserve(64);
        block.code.pc_leave_sites.reserve(132);
        scratch
    }
}

fn reuse<T>(buf: &mut Vec<T>) -> Vec<T> {
    buf.clear();
    std::mem::take(buf)
}

impl Block {
    // Reinitialize every piece of emitter state, including after a failed
    // lowering or a one-instruction retry for a small arena.
    fn reset(&mut self, collect_stats: bool) {
        let code = &mut self.code;
        *self = Self {
            code: Encoder {
                bytes: reuse(&mut code.bytes),
                exits: reuse(&mut code.exits),
                cold_sites: reuse(&mut code.cold_sites),
                ibtc_miss_sites: reuse(&mut code.ibtc_miss_sites),
                up_probe_sites: reuse(&mut code.up_probe_sites),
                leave_sites: reuse(&mut code.leave_sites),
                pc_leave_sites: reuse(&mut code.pc_leave_sites),
                collect_stats,
                ..Default::default()
            },
            edges: reuse(&mut self.edges),
            loop_body: reuse(&mut self.loop_body),
            ..Default::default()
        };
    }
}

impl Encoder {
    fn try_indexed_fp_batch(&mut self, nodes: &[IrNode], smp: bool) -> Result<usize, VmmError> {
        const MAX_BATCH_DESTS: usize = 8;
        const _: () = assert!(MAX_BATCH_DESTS <= super::xmm_cache::FP_BATCH_SLOTS);

        let Some(first) = IndexedFp::batch_op(&nodes[0], self.simd.fma) else {
            return Ok(0);
        };
        let mut ops = [(0, first); MAX_BATCH_DESTS];
        let mut len = 1;
        let mut dests = 1 << first.insn.rd;
        for (offset, node) in nodes.iter().enumerate().skip(1) {
            if len == MAX_BATCH_DESTS {
                break;
            }
            if matches!(node.insn, Ok(Instruction::Nop)) {
                if smp && matches!(node.word, 0xd503_205f | 0xd503_203f) {
                    break; // WFE and YIELD emit PAUSE in SMP mode.
                }
                continue;
            }
            let Some(op) = IndexedFp::batch_op(node, self.simd.fma) else {
                break;
            };
            let i = op.insn;
            let dest = 1 << i.rd;
            let mut sources = (1 << i.rn) | (1 << i.rm);
            if let FloatOp::Fused { ra, .. } = i.op {
                sources |= 1 << ra;
            }
            if (i.bits, i.lanes) != (first.insn.bits, first.insn.lanes)
                || dests & (dest | sources) != 0
            {
                break;
            }
            ops[len] = (offset, op);
            len += 1;
            dests |= dest;
        }
        if len < 2 {
            return Ok(0);
        }
        self.lower_indexed_fp_batch(&nodes[0], &ops[..len], dests)?;
        Ok(ops[len - 1].0 + 1)
    }

    pub(super) fn copy_staged_flags(&mut self) {
        self.load(Ax, CTX, STAGED_NZCV, 4, false);
        self.store(CTX, NZCV, Ax, 4);
    }

    pub(super) fn commit_staged_flags(&mut self) {
        if std::mem::take(&mut self.staged) {
            self.copy_staged_flags();
        }
    }

    fn guard(&mut self) -> Result<(usize, impl Iterator<Item = Rel32> + use<>), VmmError> {
        self.immediate(Alu::Cmp, BUDGET_REG, 0);
        let count = self.label() - 1;
        let short = self.jump(Some(Cc::Below));
        Ok((count, self.poll()?.chain([short])))
    }

    fn compare_epoch(&mut self) {
        self.load(R11, CTX, TLBI_EPOCH_PTR, 8, false);
        self.load(Ax, R11, 0, 8, false);
        self.alu_mem(Alu::Cmp, Ax, CTX, TLBI_SEEN, true);
    }

    pub(super) fn barrier_poll(&mut self, next_pc: u64) -> Result<(), VmmError> {
        self.stage_flags();
        self.compare_epoch();
        self.exit_if_nonzero(next_pc)
    }
    pub(super) fn exit_if_nonzero(&mut self, next_pc: u64) -> Result<(), VmmError> {
        // Retire through the barrier or unmask. Leave SLOW empty for redispatch.
        let changed = self.jump(Some(Cc::NotEqual));
        self.redispatch(changed, next_pc, 1);
        Ok(())
    }

    pub(super) fn poll(&mut self) -> Result<impl Iterator<Item = Rel32> + use<>, VmmError> {
        let changed = self.simd.check_tlbi.then(|| {
            self.compare_epoch();
            self.jump(Some(Cc::NotEqual))
        });
        let irq = self.simd.check_irq.then(|| {
            self.test_pending_irq();
            self.jump(Some(Cc::NotEqual))
        });
        Ok([changed, irq].into_iter().flatten())
    }

    pub(super) fn retire(&mut self) {
        self.commit_prefix(self.prefix, self.hits);
    }

    pub(super) fn add_stat(&mut self, offset: i32, count: i8) {
        if self.collect_stats && count != 0 {
            self.memory_imm(Alu::Add, CTX, offset, count);
        }
    }

    pub(super) fn commit_prefix(&mut self, prefix: i8, hits: i8) {
        // These are path-local compile-time constants. A side exit or the
        // other branch arm must not consume the fall-through's counters.
        self.add_stat(HITS, hits);
        if prefix != 0 {
            self.immediate(Alu::Sub, BUDGET_REG, i32::from(prefix));
        }
    }
}

pub fn compile(
    pc: u64,
    words: &[u32],
    layout: Layout,
    policy: PauthPolicy,
    smp_mode: bool,
    options: (super::probe::Simd, super::lower::sys::SysMode),
) -> Result<Block, VmmError> {
    let mut scratch = CompileScratch::default();
    compile_until(
        &mut scratch,
        BlockInput {
            pc,
            words,
            trace: None,
            page: None,
            variable: false,
        },
        CompileConfig {
            layout,
            chain_shift: layout.shift(pc),
            policy,
            simd: options.0,
            sys: options.1,
            physical_page: u64::MAX,
        },
        smp_mode,
    )?;
    Ok(scratch.block)
}

pub(super) struct CompileConfig {
    pub layout: Layout,
    pub chain_shift: u8,
    pub policy: PauthPolicy,
    pub simd: super::probe::Simd,
    pub sys: super::lower::sys::SysMode,
    pub physical_page: u64,
}

/// Fetched words before truncation at the first observation point.
pub(super) struct BlockInput<'a> {
    pub pc: u64,
    pub words: &'a [u32],
    pub trace: Option<&'a fyrun_arm64::El0Trace>,
    pub page: Option<&'a [u32]>,
    pub variable: bool,
}

pub(super) fn compile_until(
    scratch: &mut CompileScratch,
    input: BlockInput<'_>,
    config: CompileConfig,
    smp_mode: bool,
) -> Result<(), VmmError> {
    let BlockInput {
        pc,
        words,
        trace,
        page,
        variable,
    } = input;
    // Cut before loop recognition, flag lookahead and fused memory runs.
    let stop = trace
        .filter(|t| t.has_watch_pcs())
        .and_then(|t| (0..words.len()).find(|&i| t.is_watched_pc(pc.wrapping_add(4 * i as u64))));
    let watched = stop.map(|i| words[i]);
    let words = &words[..stop.unwrap_or(words.len())];
    let store_guard = StoreGuard::from_mode(smp_mode, config.sys.lockfree_smp_store);
    scratch.ir.build(pc, words, page, store_guard);
    scratch.ir.optimize_fixed_path(variable);
    scratch
        .block
        .reset(cfg!(any(debug_assertions, feature = "jit-stats")) || scratch.telemetry_enabled);
    scratch.block.variable = variable;
    let source = Source {
        pc,
        words,
        page,
        tracing: trace.is_some(),
        watched,
    };
    lower(&mut scratch.block, &scratch.ir, source, config, store_guard)
}

pub(super) struct Source<'a> {
    pub pc: u64,
    pub words: &'a [u32],
    pub page: Option<&'a [u32]>,
    pub tracing: bool,
    pub watched: Option<u32>,
}

pub(super) fn lower(
    block: &mut Block,
    ir: &Ir,
    source: Source<'_>,
    config: CompileConfig,
    store_guard: StoreGuard,
) -> Result<(), VmmError> {
    let CompileConfig {
        layout,
        chain_shift,
        policy,
        simd,
        sys,
        physical_page,
    } = config;
    let Source {
        mut pc,
        words,
        page,
        tracing,
        watched,
    } = source;
    let smp_mode = store_guard != StoreGuard::Up;
    let start_pc = pc;
    block.start_pc = start_pc;
    block.chain_shift = chain_shift;
    block.code.dynamic_gprs = ir.dynamic_gprs;
    block.code.simd = super::abi::EncoderFeatures {
        check_irq: sys.check_irq,
        check_tlbi: sys.check_tlbi,
        ..simd
    };
    block.code.shared_leave = true;
    block.body = 0;
    let (count, guard_exits) = block.code.guard()?;
    if let Some(branch) = ir
        .nodes
        .iter()
        .find(|n| matches!(n.insn, Ok(Instruction::Branch { .. })))
        && let Ok(Instruction::Branch { offset, .. }) = branch.insn
        && branch.pc.wrapping_add(offset) == start_pc
        && !block.variable
    {
        block.self_loop(pc, words, policy, layout, smp_mode, store_guard)?;
    }
    block.code.add_stat(BLOCKS, 1);

    while let Some(node) = ir.nodes.get(block.code.prefix as usize) {
        let code = &mut block.code;
        let index = code.prefix as usize;
        code.prepare_gprs(node, layout, store_guard);
        code.regs.next_use = ir.next_use.get(index).copied();
        pc = node.pc;
        if block.variable && index != 0 {
            code.prefix_guard(pc);
        }
        // Fixed blocks check the whole retirement count on entry. Reusable
        // variable prefixes must still be able to stop at every boundary.
        if !block.variable
            && let n @ 1.. = code.try_indexed_fp_batch(&ir.nodes[index..], smp_mode)?
        {
            code.prefix += n as i8;
            pc = pc.wrapping_add(4 * n as u64);
            continue;
        }
        let (word, insn, access, extended) = (node.word, node.insn, node.access, node.extended);
        let native_ext = match insn {
            Ok(Instruction::IntExt(IntExt {
                op: ExtOp::Crc { castagnoli, .. },
                ..
            })) => castagnoli && code.simd.sse42,
            Ok(Instruction::IntExt(_)) => true,
            _ => false,
        };
        let cas_loop = insn.ok().and_then(super::lower::lse::CasLoop::decode);
        let cache_zero =
            matches!(insn, Ok(Instruction::CacheZero { .. })) && sys.allow_cache_zero();
        let guarded = access.is_some()
            || extended.is_some()
            || cas_loop.is_some()
            || cache_zero
            || matches!(
                insn,
                Ok(
                    Instruction::MemExt(MemExt::IsaExt(IsaExt::VectorExt { .. }))
                        | Instruction::Exclusive(_)
                        | Instruction::Clrex
                        | Instruction::Atomic(_)
                        | Instruction::AtomicPair(_)
                        | Instruction::Crypto { .. }
                        | Instruction::Vector { .. }
                        | Instruction::Float(_)
                )
            );
        if guarded {
            code.stage_flags();
        }
        let needs_flags = native_ext
            || matches!(
                insn,
                Ok(Instruction::Integer { .. }
                    | Instruction::Branch { .. }
                    | Instruction::Pauth { .. }
                    | Instruction::MemExt(MemExt::IsaExt(
                        IsaExt::PauthBranch { .. } | IsaExt::Pacga { .. }
                    )))
            );
        if needs_flags
            || matches!(
                insn,
                Ok(Instruction::Float(fyrun_arm64::FloatInsn {
                    op: fyrun_arm64::FloatOp::Select(_),
                    ..
                }))
            )
        {
            code.commit_staged_flags();
        }
        if needs_flags
            && code.pending.is_some()
            && !matches!(
                insn,
                Ok(Instruction::Integer {
                    op: IntegerOp::Select { op: 0, .. },
                    ..
                } | Instruction::IntExt(IntExt {
                    // These consume live flags and replace NZCV. Non-setting
                    // ADC/SBC must preserve the old NZCV across the ALU op.
                    op: ExtOp::Carry { flags: true, .. } | ExtOp::Compare { .. },
                    ..
                }) | Instruction::Branch {
                    kind: Branch::Condition(_),
                    ..
                })
            )
        {
            if node.kills_flags(ir.flags_dead(index)) {
                code.pending = None;
            } else {
                code.materialize();
            }
        }
        match insn {
            Ok(Instruction::Float(i)) if code.supports_float(i, word) => {
                code.float(pc, word, i)?;
                if matches!(i.op, fyrun_arm64::FloatOp::Compare { .. }) {
                    // Successful FCMP supplied NZCV. Its bail used the old flags.
                    code.staged = false;
                }
            }
            Ok(Instruction::Integer { op, rd, rn, width }) => {
                code.integer(pc, op, rd, rn, width);
            }
            Ok(Instruction::IntExt(i)) if native_ext => {
                code.int_ext(i)?;
            }
            Ok(Instruction::Branch { kind, offset }) => {
                if let Some(next) = node.redirect {
                    code.sp_aligned_16 = false;
                    if matches!(kind, Branch::Direct { link: true }) {
                        code.imm(Dx, pc.wrapping_add(4));
                        code.put(30, false, Dx);
                    }
                    code.prefix += 1;
                    pc = next;
                    continue;
                }
                code.prefix += 1;
                block.branch(pc, kind, offset)?;
                block.terminal = true;
                break;
            }
            Ok(Instruction::MemExt(MemExt::IsaExt(IsaExt::PauthBranch {
                rn,
                modifier,
                link,
                key_b,
            }))) => {
                code.prefix += 1;
                code.retire();
                if policy == PauthPolicy::NullCompat {
                    code.get(Ax, rn, false);
                } else {
                    code.auth_call(4 + u8::from(key_b), rn, false, modifier);
                }
                block.indirect(link, pc.wrapping_add(4));
                block.terminal = true;
                break;
            }
            Ok(Instruction::MemExt(MemExt::IsaExt(IsaExt::Pacga { rd, rn, rm }))) => {
                code.pacga(rd, rn, rm)
            }
            Ok(Instruction::Crypto { op, rd, rn, rm }) => code.crypto(pc, word, op, rd, rn, rm)?,
            // decode_ext reserves the CE major opcode for SHA-512 and SHA-3.
            Ok(Instruction::MemExt(MemExt::IsaExt(IsaExt::VectorExt { rd, rn, rm, .. })))
                if word >> 24 == 0xce =>
            {
                code.crypto_ext(pc, word, rd, rn, rm)?
            }
            Ok(Instruction::MemExt(MemExt::IsaExt(IsaExt::VectorExt { rd, rn, rm, .. })))
                if code.neon_ext(pc, word, rd, rn, rm)? => {}
            Ok(_) if let Some(ext) = extended => {
                code.memory_ext(pc, word, ext, layout, (smp_mode, sys), store_guard, policy)?
            }
            Ok(_) if let Some(t) = cas_loop => code.cas_loop(pc, word, t, layout, store_guard)?,
            Ok(Instruction::Exclusive(t)) if word & (1 << 23) == 0 => {
                if sys.lockfree_smp_store {
                    if code.prefix > 0 {
                        // Exit cleanly before LDXR/STXR so dispatch drops FastNativeGuard
                        // and executes the exclusive block natively without a slow step.
                        let exit = code.jump(None);
                        code.redispatch(exit, pc, 0);
                    } else {
                        code.slow_exit(None, pc, word);
                    }
                    block.terminal = true;
                    break;
                }
                code.exclusive_access(pc, word, Some(t), layout)?;
            }
            Ok(Instruction::Clrex) => code.exclusive_access(pc, word, None, layout)?,
            Ok(Instruction::AtomicPair(p))
                if p.kind == fyrun_arm64::PairKind::Cas
                    && (p.bytes == 8 || code.simd.cmpxchg16b) =>
            {
                code.casp(pc, word, p, layout, store_guard)?;
            }
            Ok(Instruction::Atomic(t)) if super::lower::lse::supported(t) => {
                let from = page.map_or(index, |_| (pc as usize & 4095) / 4);
                let input = &page.unwrap_or(words)[from..];
                let remaining = ir.nodes.len() - index;
                let limit = if block.variable { 1 } else { remaining };
                let rest = &input[..input.len().min(limit)];
                let n = code.lse(pc, rest, t, layout, store_guard)?;
                code.prefix += n as i8;
                pc = pc.wrapping_add(4 * n as u64);
                continue;
            }
            Ok(_) if let Some(access) = access => {
                if let Some(span) = node
                    .group
                    .map(|id| &ir.spans[id])
                    .filter(|s| !block.variable && s.first != s.last)
                {
                    code.grouped_memory(node, access, span, layout, store_guard)?;
                } else {
                    code.memory(pc, word, access, layout, store_guard)?;
                }
            }
            Ok(Instruction::Vector { op, rd, rn, rm }) => code.neon(pc, word, op, rd, rn, rm)?,
            Ok(Instruction::Pauth { op, rd, rn }) => {
                code.pauth(policy, op, rd, rn);
            }
            Ok(op) if !tracing && super::lower::branch::supports_trap(op, sys, word) => {
                code.trap_call(pc, word, physical_page);
                if !matches!(
                    op,
                    Instruction::System { .. }
                        | Instruction::MemExt(MemExt::IsaExt(IsaExt::SetPan(_)))
                ) {
                    code.prefix += 1;
                    code.retire();
                    block.indirect(false, pc.wrapping_add(4));
                    block.terminal = true;
                    break;
                }
            }
            Ok(Instruction::Hvc(0)) if !sys.user && sys.fast_pac_hvc => code.pac_hvc(pc, word),
            Ok(Instruction::Barrier) => code.barrier(pc, word, smp_mode)?,
            Ok(Instruction::Dc {
                rt,
                invalidate_only,
            }) if sys.allow_data_cache(invalidate_only) => {
                code.data_cache(pc, word, rt, invalidate_only, layout)
            }
            // The per-engine IC_CLEAN permission gates broadcast elision.
            Ok(Instruction::Ic {
                kind: fyrun_arm64::IcKind::Va,
                rt,
                shareable: true,
            }) => code.ic_ivau(pc, word, rt, layout),
            Ok(Instruction::Daif { set, mask }) if !sys.user || sys.uma => {
                code.daif_immediate(pc, set, mask)?;
            }
            Ok(Instruction::SelectSp(value)) if !sys.user => code.select_sp(value)?,
            Ok(Instruction::CacheZero { rt }) if sys.allow_cache_zero() => {
                code.cache_zero(pc, word, rt, layout, store_guard)?;
            }
            Ok(Instruction::System { read, register, rt })
                if code.system(sys, pc, word, read, register, rt)? => {}
            Ok(Instruction::Nop) => {
                if smp_mode && matches!(word, 0xd503_205f | 0xd503_203f) {
                    code.bytes.extend([0xf3, 0x90]); // WFE / YIELD -> x86 PAUSE
                }
            }
            _ => {
                code.slow_exit(None, pc, word);
                block.terminal = true;
                break;
            }
        }
        code.prefix += 1;
        pc = pc.wrapping_add(4);
    }
    if !block.terminal
        && let Some(word) = watched
    {
        block.code.slow_exit(None, pc, word);
        block.terminal = true;
    }
    if !block.terminal {
        block.code.flush_registers();
        block.code.commit_staged_flags();
        block.code.materialize();
        block.code.retire();
        block.direct(pc);
    }
    block.hot_len = block.code.label();
    for edge in guard_exits {
        block.code.cold_target(edge);
    }
    block.code.jump_shared_leave(start_pc, None);
    for &(edge, target) in &block.edges {
        block.code.cold_target(edge);
        block.code.jump_shared_leave(target, None);
    }
    block.code.emit_exits();
    block.lowered_insns = block.code.prefix as u32;
    let required = if block.variable { 1 } else { block.code.prefix };
    block.code.bytes[count] = required.max(1) as u8;
    block.store_mode_independent =
        smp_mode && block.edges.is_empty() && super::probe::store_mode_independent(ir);
    Ok(())
}

#[cfg(test)]
mod tests;
