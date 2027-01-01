//! Snapshot native state at each guard. Emit cleanup and writeback only
//! after all hot instructions, when the register map may have changed.
use super::ExitEdge;
use super::abi::{BLOCKS, CTX, EXCL_LINES, EXIT_EDGE, NZCV, SLOW};
use super::emit::x64::{
    Alu::{Add, And, Cmp, Sub},
    Cc, Encoder, Reg,
    Reg::{Ax, Cx, Dx, R8},
    Rel32,
};
use super::lower::mem::{Access, StoreGuard};

#[derive(Clone, Copy)]
pub(super) struct Countdown {
    pub result: Reg,
    pub amount: i32,
    pub wide: bool,
}

// Only edges taken after acquisition own a line or resident slot.
// DX still holds its address on arrival at the cold cleanup.
#[derive(Default)]
pub(super) struct Misses {
    pub plain: Sites,
    pub release: Option<Release>,
    pub up: Option<(Rel32, UpStore)>,
}

pub(super) enum UpStore {
    Virtual { offset: i32, len: i32 },
    Host { len: u8 },
}

pub(super) enum Release {
    Line(Rel32),
    Resident(Rel32),
}

pub(super) enum ExitAction {
    Retry(u32),
    Redispatch,
    FirstOnly(Access, StoreGuard),
}

pub(super) struct DeferredExit {
    pub countdown: Option<Countdown>,
    misses: Misses,
    pc: u64,
    action: ExitAction,
    state: ExitState,
}

// Per access: up to two address guards, three lookup guards, two
// store guards and a retry. Release edges are tracked separately.
#[derive(Default)]
pub(super) struct Sites {
    slots: [(Rel32, ExitEdge); 8],
    len: u8,
    // Index of the lookup guard (other guards can share its exit edge)
    // and the read/write tag displacement within an entry.
    way1: Option<(u8, u8)>,
}

impl Sites {
    pub fn push(&mut self, site: Rel32, edge: ExitEdge) {
        self.slots[usize::from(self.len)] = (site, edge);
        self.len += 1;
    }
    pub fn probe_way1(&mut self, site: Rel32, tag: u8) {
        debug_assert!(self.way1.is_none());
        self.way1 = Some((self.len, tag));
        self.push(site, ExitEdge::TlbTagOrAlign);
    }
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }
}

impl Misses {
    fn single(site: Rel32, edge: ExitEdge) -> Self {
        let mut result = Self::default();
        result.plain.push(site, edge);
        result
    }

    pub(super) fn plain(plain: Sites) -> Self {
        Self {
            plain,
            ..Self::default()
        }
    }
}

/// Value copies only. No generated allocation or pointer to compiler state.
/// A delayed stub must see the mapping at its guard, not at block end.
#[derive(Clone, Copy)]
struct ExitState {
    regs: super::regalloc::Registers,
    vectors: super::xmm_cache::Vectors,
    pending: Option<bool>,
    staged: bool,
    prefix: i8,
    hits: i8,
    loop_blocks: i8,
}

impl Encoder {
    // A reusable short prefix may stop between any two guest instructions.
    // Save live flags before CMP and use the usual precise exit snapshot.
    pub(super) fn prefix_guard(&mut self, pc: u64) {
        self.materialize();
        self.immediate(
            super::emit::x64::Alu::Cmp,
            super::abi::BUDGET_REG,
            i32::from(self.prefix),
        );
        let done = self.jump(Some(Cc::BelowEqual));
        self.redispatch(done, pc, 0);
    }

    fn exit_state(&self) -> ExitState {
        ExitState {
            regs: self.regs,
            vectors: self.vectors,
            pending: self.pending,
            staged: self.staged,
            prefix: self.prefix,
            hits: self.hits,
            loop_blocks: self.loop_blocks,
        }
    }

    fn commit_exit(&mut self, state: ExitState) {
        state.regs.spill(self);
        self.spill_vectors(state.vectors);
        self.write_flags(state.pending, NZCV);
        if state.staged {
            self.copy_staged_flags();
        }
        self.add_stat(BLOCKS, state.loop_blocks);
        self.commit_prefix(state.prefix, state.hits);
    }

    // All guards precede this snapshot. Allocation of a transfer destination,
    // any resulting eviction, and base writeback belong only to the hit path.
    pub(super) fn record_access(&mut self, misses: Misses, pc: u64, word: u32) {
        if !misses.plain.is_empty() || misses.release.is_some() || misses.up.is_some() {
            self.defer(misses, pc, ExitAction::Retry(word), 0);
        }
        self.hits += 1;
    }

    pub(super) fn slow_exit(&mut self, cc: Option<Cc>, pc: u64, word: u32) {
        let site = self.jump(cc);
        self.defer(
            Misses::single(site, ExitEdge::DirectSlow),
            pc,
            ExitAction::Retry(word),
            0,
        );
    }

    pub(super) fn redispatch(&mut self, site: Rel32, pc: u64, extra: i8) {
        self.defer(
            Misses::single(site, ExitEdge::Unknown),
            pc,
            ExitAction::Redispatch,
            extra,
        );
    }

    pub(super) fn defer(&mut self, misses: Misses, pc: u64, action: ExitAction, extra: i8) {
        let mut state = self.exit_state();
        state.prefix += extra;
        self.exits.push(DeferredExit {
            countdown: None,
            misses,
            pc,
            action,
            state,
        });
    }

    // MOV r/m8, imm8 preserves every live register (including DX) and NZCV.
    fn stamp(&mut self, edge: ExitEdge) {
        self.mem(false, &[0xc6], 0, CTX, EXIT_EDGE, false);
        self.bytes.push(edge as u8);
    }

    fn skip_stamp(&mut self) -> usize {
        self.bytes.extend([0xeb, 0]);
        self.label() - 1
    }

    fn land_skip(&mut self, site: usize) {
        // At most eight 8-byte stamps with short jumps, plus one cleanup.
        let distance = self.label() - site - 1;
        debug_assert!(i8::try_from(distance).is_ok());
        self.bytes[site] = distance as u8;
    }

    // Shared leaf for the cold UP checks. CX is the first VA, DX the last
    // byte offset, R8 the matched entry. Return ZF set iff all stripes are
    // empty. No peer can publish a reservation during a UP native entry.
    pub(super) fn up_probe_leaf(&mut self) -> Result<(), fyrun_types::VmmError> {
        self.push(Ax);
        self.physical_address(Cx);
        self.mov(Ax, Cx, true);
        self.alu(Add, Ax, Dx, true);
        self.immediate(And, Ax, -64);
        self.immediate(And, Cx, -64);
        let next = self.label();
        self.stripe_offset(Cx);
        self.alu_mem(Add, Dx, CTX, EXCL_LINES, true);
        self.memory_imm(Cmp, Dx, 0, 0);
        let reserved = self.jump(Some(Cc::NotEqual));
        // Equality also handles wrap before a group's page checks. Only
        // the first transfer can retire if either page check fails.
        self.alu(Cmp, Cx, Ax, true);
        self.lea(Cx, Cx, 64); // preserve ZF
        let more = self.jump(Some(Cc::NotEqual));
        self.patch(more, next)?;
        self.patch(reserved, self.label())?;
        self.pop(Ax);
        self.ret();
        Ok(())
    }

    fn probe_up_store(&mut self, site: Rel32, store: UpStore, sites: &mut Sites) {
        self.cold_target(site);
        // Group bounds still need CX (tag) and R9 (mask). R9/R11 may
        // also be cached guest registers or carry pending writeback.
        self.push(Cx);
        let len = match store {
            UpStore::Virtual { offset, len } => {
                self.lea(Cx, Ax, offset);
                len
            }
            UpStore::Host { len } => {
                self.mov(Cx, Ax, true);
                self.alu_mem(
                    Sub,
                    Cx,
                    R8,
                    std::mem::offset_of!(crate::tlb::Entry, host_delta) as i32,
                    true,
                );
                i32::from(len)
            }
        };
        self.imm(Dx, (len - 1) as u64);
        self.bytes.push(0xe8); // CALL rel32, internal leaf preserves all but CX/DX and flags.
        self.up_probe_sites.push(Rel32(self.label()));
        self.bytes.extend([0; 4]);
        self.pop(Cx);
        let resume = self.jump(Some(Cc::Equal));
        self.cold_sites.push((resume, site.0 + 4));
        sites.push(self.jump(None), ExitEdge::UpExclActive);
    }

    fn emit_misses(&mut self, mut misses: Misses) {
        if let Some((index, tag)) = misses.plain.way1 {
            // The hot JNE ends at the resume point. Only R8 and host flags
            // change on a hit. A miss shares the original snapshot and stamp.
            let site = &mut misses.plain.slots[usize::from(index)].0;
            let resume = site.0 + 4;
            self.cold_target(*site);
            let stride = size_of::<crate::tlb::Entry>() as i32;
            self.alu_mem(
                super::emit::x64::Alu::Cmp,
                Reg::Cx,
                Reg::R8,
                stride + i32::from(tag),
                true,
            );
            *site = self.jump(Some(Cc::NotEqual));
            self.immediate(Add, Reg::R8, stride);
            let hit = self.jump(None);
            self.cold_sites.push((hit, resume));
        }
        if let Some((site, store)) = misses.up {
            self.probe_up_store(site, store, &mut misses.plain);
        }
        let sites = &misses.plain.slots[..usize::from(misses.plain.len)];
        let mut skips = [0; 8];
        let mut n = 0;
        for (i, &(_, edge)) in sites.iter().enumerate() {
            if sites[..i].iter().any(|&(_, e)| e == edge) {
                continue;
            }
            if i != 0 {
                skips[n] = self.skip_stamp();
                n += 1;
            }
            for &(site, e) in &sites[i..] {
                if e == edge {
                    self.cold_target(site);
                }
            }
            if edge != ExitEdge::Unknown {
                self.stamp(edge);
            }
        }
        // Plain misses own nothing. Only acquired edges run their cleanup.
        if !sites.is_empty() && misses.release.is_some() {
            skips[n] = self.skip_stamp();
            n += 1;
        }
        match misses.release {
            Some(Release::Line(site)) => {
                self.cold_target(site);
                self.stamp(ExitEdge::StoreLineReserved);
                self.unlock_line();
            }
            Some(Release::Resident(exhausted)) => {
                self.cold_target(exhausted);
                self.stamp(ExitEdge::CasExhausted);
                self.release_resident();
            }
            None => {}
        }
        for &skip in &skips[..n] {
            self.land_skip(skip);
        }
    }

    pub(super) fn emit_exits(&mut self) {
        let mut exits = std::mem::take(&mut self.exits);
        for mut exit in exits.drain(..) {
            self.emit_misses(exit.misses);
            if let Some(flags) = exit.countdown {
                // Undo then replay the subtraction at its original width to
                // recover carry and signed overflow, even across wraparound.
                self.mov(Ax, flags.result, flags.wide);
                self.alu_immediate(Add, Ax, flags.amount, flags.wide);
                self.alu_immediate(Sub, Ax, flags.amount, flags.wide);
                self.write_flags(Some(true), NZCV);
            }
            if let ExitAction::FirstOnly(access, guard) = exit.action {
                // Groups contain only scalar offset transfers. Recreate the
                // guard's register map before allocating the first result.
                self.regs = exit.state.regs;
                self.host_address();
                self.transfer_data(access, 0, guard);
                exit.state.regs = self.regs;
            }
            self.commit_exit(exit.state);
            let retry = match exit.action {
                ExitAction::Retry(word) => Some(word),
                _ => None,
            };
            if self.shared_leave {
                self.jump_shared_leave(exit.pc, retry);
            } else {
                // Standalone emitter fixtures have no arena stubs.
                self.set_pc(exit.pc);
                if let Some(word) = retry {
                    self.imm(Ax, u64::from(word) + 1);
                    self.store(CTX, SLOW, Ax, 8);
                }
                self.leave();
            }
        }
        self.exits = exits;
    }
}

#[cfg(test)]
mod edge_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{compile::compile, tlb::Layout};
    use fyrun_types::VmmError;

    #[test]
    fn arena_churn_multi_exit_size() -> Result<(), VmmError> {
        let layout = Layout::new(&fyrun_arm64::CpuState::default(), 1024);
        for (name, words, expected) in [
            (
                "access",
                [0xf940_0024, 0xf940_0045, 0xf940_0066, 0xf940_0087],
                40,
            ),
            (
                "fp",
                [0x1e62_2820, 0x1e62_2823, 0x1e62_2824, 0x1e62_2825],
                56,
            ),
        ] {
            let block = compile(
                0xffff_fe00_1234_0000,
                &words,
                layout,
                fyrun_arm64::PauthPolicy::NullCompat,
                false,
                Default::default(),
            )?;
            assert_eq!(block.lowered_insns, 4);
            let code = block.code;
            let mut saved = 0;
            for &(Rel32(at), retry) in &code.pc_leave_sites {
                assert!(at > block.hot_len);
                assert_eq!(code.bytes[at - 1], 0xe9);
                // The baseline stored PC locally and, for retries, SLOW.
                let mut old = Encoder {
                    shared_leave: true,
                    ..Default::default()
                };
                old.set_pc(0xffff_fe00_1234_0000);
                if retry {
                    old.imm(Ax, u64::from(words[0]) + 1);
                    old.store(CTX, SLOW, Ax, 8);
                }
                old.leave();
                let len = 10 + 5 * usize::from(retry) + 5;
                assert_eq!(code.bytes[at + 4 - len..at + 6 - len], [0x48, 0xb8]);
                saved += old.bytes.len() - len;
            }
            assert_eq!(saved, expected);
            let cold = code.bytes.len() - block.hot_len;
            println!(
                "{name} hot={} cold={cold} saved={saved} exits={}",
                block.hot_len,
                code.pc_leave_sites.len()
            );
        }
        let mut enc = Encoder::default();
        enc.leave();
        println!("inline epilogue={}", enc.bytes.len());
        Ok(())
    }
}
