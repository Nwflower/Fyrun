pub use crate::platform_trait::Platform;
use crate::softtlb::SoftTlb;
use crate::{
    Arm64CpuProfile, Arm64ExecConfig, CpuState, DecodeFault, Instruction, PauthPolicy, Pstate,
    decode,
};
use fyrun_types::VmmError;
mod types;
pub use types::*;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum LocalIc {
    #[default]
    None,
    All,
    Page(u64),
}

pub struct Interpreter<P> {
    pub(crate) el0_trace: Option<std::sync::Arc<crate::El0Trace>>,
    pub(crate) cpu: CpuState,
    pub(crate) writes: crate::exec::WritePages,
    pub(crate) cpu_profile: Arm64CpuProfile,
    pub(crate) os_lock: bool,
    pub(crate) debug: crate::DebugRegisters,
    pub(crate) unprivileged_access: bool,
    pub(crate) pair_high: u64,
    pub(crate) platform: P,
    pub(crate) vcpu: u16,
    pub(crate) stats: ExecutionStats,
    pub(crate) cache: Option<SoftTlb>,
    pub(crate) policy: PauthPolicy,
    pub(crate) local_monitor: std::sync::Arc<crate::atomic::ExclusiveMonitor>,
    pub(crate) local_ic: LocalIc,
    pub(crate) tlbi_epoch: u64,
}

impl<P: Platform> Interpreter<P> {
    pub fn new(
        config: Arm64ExecConfig,
        mode: TranslationMode,
        platform: P,
        vcpu: u16,
    ) -> Result<Self, VmmError> {
        config.validate()?;
        if !matches!(
            config.pauth_policy,
            PauthPolicy::FullQarma5 | PauthPolicy::ImpdefFast | PauthPolicy::NullCompat
        ) {
            return Err(VmmError::Unsupported("PAuth policy"));
        }
        let cache = match mode {
            TranslationMode::Uncached => None,
            TranslationMode::SoftTlb => Some(SoftTlb::new(config.tlb_entries_per_vcpu)?),
        };
        let tlbi_epoch = platform.tlbi_sync().map_or(0, |b| b.epoch());
        Ok(Self {
            el0_trace: None,
            cpu: CpuState::default(),
            writes: Default::default(),
            cpu_profile: platform.tlbi_sync().map_or_default(|h| h.cpu_profile()),
            os_lock: false,
            debug: Default::default(),
            unprivileged_access: false,
            pair_high: 0,
            platform,
            vcpu,
            stats: ExecutionStats::default(),
            cache,
            policy: config.pauth_policy,
            local_monitor: crate::atomic::ExclusiveMonitor::shared(1),
            local_ic: LocalIc::None,
            tlbi_epoch,
        })
    }
    pub fn with_cpu_profile(mut self, profile: Arm64CpuProfile) -> Self {
        self.set_cpu_profile(profile);
        self
    }
    pub fn set_cpu_profile(&mut self, profile: Arm64CpuProfile) {
        self.cpu_profile = profile;
    }
    pub(crate) fn set_pan(&mut self, value: bool) {
        if self.cpu.pan != value {
            self.cpu.pan = value;
            self.invalidate_all();
            self.stats.tlb_invalidations += 1;
        }
    }
    pub fn state(&self) -> &CpuState {
        &self.cpu
    }
    pub fn platform(&self) -> &P {
        &self.platform
    }
    pub fn platform_mut(&mut self) -> &mut P {
        &mut self.platform
    }
    pub fn stats(&self) -> ExecutionStats {
        self.stats
    }
    pub fn replace_state(&mut self, state: CpuState) -> Result<(), VmmError> {
        if state.pstate.el > 1 || (state.pstate.el == 0 && state.pstate.spsel) {
            return Err(VmmError::InvalidConfig(
                "expected EL0t, EL1t or EL1h".into(),
            ));
        }
        self.invalidate_all();
        self.clear_exclusive()?;
        self.cpu = state;
        self.os_lock = false;
        self.debug = Default::default();
        Ok(())
    }
    pub fn invalidate_all(&mut self) {
        self.invalidate(crate::Invalidate::All, 0);
    }
    pub fn monitor(&self) -> std::sync::Arc<crate::atomic::ExclusiveMonitor> {
        self.platform
            .exclusive_monitor()
            .cloned()
            .unwrap_or_else(|| self.local_monitor.clone())
    }
    pub fn clear_exclusive(&mut self) -> Result<(), VmmError> {
        self.monitor().clear_vcpu(usize::from(self.vcpu))
    }
    pub fn clear_all_exclusive(&mut self) -> Result<(), VmmError> {
        self.monitor().clear_all()
    }

    /// Drains any pending cross-vCPU `TLBI *IS` / `IC` broadcasts.
    /// Returns `true` if any TLB or IC invalidation was observed.
    pub fn sync_remote_tlbi(&mut self) -> bool {
        let Some(b) = self.platform.tlbi_sync() else {
            return false;
        };
        if b.epoch() == self.tlbi_epoch {
            return false;
        }
        let Some(events) = b.clone().poll(&mut self.tlbi_epoch) else {
            return false;
        };
        match events {
            crate::coherence::TlbiEvents::FlushAll => self.invalidate(crate::Invalidate::All, 0),
            crate::coherence::TlbiEvents::List(items) => {
                for ev in items {
                    if let crate::coherence::CoherenceEvent::Tlbi(k, op) = ev {
                        self.invalidate(k, op);
                    }
                }
            }
        }
        true
    }

    pub(crate) fn run_loop<const WATCH: bool>(
        &mut self,
        budget: u64,
    ) -> Result<RunOutcome, VmmError> {
        let (start, mut steps, mut reason) = (self.stats.retired, budget, ExitReason::Budget);
        for i in 0..budget {
            if let StepOutcome::Exit(r) = self.step_inner::<WATCH>()? {
                (steps, reason) = (i + 1, r);
                break;
            }
        }
        Ok(RunOutcome {
            reason,
            steps,
            retired: self.stats.retired.wrapping_sub(start),
        })
    }

    /// Shared interpreter/JIT exception boundary. DAIF is an unshifted nibble.
    pub fn take_irq(&mut self) -> Result<bool, VmmError> {
        let old = self.cpu.pstate;
        let vector = if old.daif & 1 == 0 && self.platform.pending_fiq(self.vcpu)?.is_some() {
            0x100
        } else if old.daif & 2 == 0 && self.platform.pending_irq(self.vcpu)?.is_some() {
            0x080
        } else {
            return Ok(false);
        };
        if let Some(t) = &self.el0_trace {
            t.record_interrupt(vector == 0x100);
        }
        self.enter_el1(vector, self.cpu.pc);
        Ok(true)
    }

    fn enter_el1(&mut self, vector: u64, return_pc: u64) {
        let cpu = &mut self.cpu;
        let old = cpu.pstate;
        let offset = vector
            + match (old.el, old.spsel) {
                (0, _) => 0x400,
                (_, true) => 0x200,
                _ => 0,
            };
        cpu.sys.spsr_el1 = cpu.saved_pstate();
        cpu.sys.elr_el1 = return_pc;
        cpu.uao = false;
        cpu.ssbs = cpu.sys.sctlr_el1 & (1 << 44) != 0;
        cpu.pstate = Pstate {
            nzcv: old.nzcv,
            ..Pstate::default()
        };
        cpu.pc = (cpu.sys.vbar_el1 & !2047) | offset;
        if cpu.sys.sctlr_el1 & (1 << 23) == 0 {
            self.set_pan(true);
        }
        self.stats.exceptions += 1;
    }

    pub(crate) fn step_inner<const WATCH: bool>(&mut self) -> Result<StepOutcome, VmmError> {
        self.step_inner_with::<WATCH>(|_, _, _| {})
    }

    /// Execute one fallback step. After a successful fetch the native backend
    /// can restore lazily cached registers before the interpreter reads them.
    pub fn step_inner_with<const WATCH: bool>(
        &mut self,
        pre_exec: impl FnMut(&mut CpuState, u32, Option<Instruction>),
    ) -> Result<StepOutcome, VmmError> {
        self.writes = Default::default();
        self.local_ic = LocalIc::None;
        self.sync_remote_tlbi();
        if self.take_irq()? {
            return Ok(StepOutcome::Exception);
        }
        match self.execute::<WATCH>(pre_exec) {
            Ok(out) => {
                self.stats.retired = self.stats.retired.wrapping_add(1);
                Ok(out)
            }
            Err(Trap::Host(err)) => Err(err),
            Err(Trap::Unsupported(w)) => Ok(StepOutcome::Exit(ExitReason::Unimplemented(w))),
            Err(Trap::Sync { mut ec, iss, far }) => {
                let cpu = &mut self.cpu;
                if cpu.pstate.el == 1 && matches!(ec, 0x20 | 0x24) {
                    ec += 1;
                }
                let return_pc = cpu.pc.wrapping_add(if ec == 0x15 { 4 } else { 0 });
                if let Some(addr) = far {
                    cpu.sys.far_el1 = addr;
                }
                cpu.sys.esr_el1 = (u64::from(ec) << 26) | (1 << 25) | u64::from(iss);
                if let Some(t) = &self.el0_trace {
                    t.record_sync(self.vcpu, cpu, return_pc, ec, iss);
                }
                self.enter_el1(0, return_pc);
                Ok(StepOutcome::Exception)
            }
        }
    }

    fn handle_hvc_outcome(&mut self, imm: u16, outcome: HvcOutcome) -> Result<StepOutcome, Trap> {
        Ok(match outcome {
            HvcOutcome::Continue => StepOutcome::Retired,
            HvcOutcome::Exit => StepOutcome::Exit(ExitReason::Hvc(imm)),
            HvcOutcome::SystemOff => {
                self.clear_all_exclusive()?;
                StepOutcome::Exit(ExitReason::SystemOff)
            }
            HvcOutcome::SystemReset => {
                self.clear_all_exclusive()?;
                StepOutcome::Exit(ExitReason::SystemReset)
            }
            HvcOutcome::CpuOff => {
                self.clear_exclusive()?;
                StepOutcome::Exit(ExitReason::CpuOff)
            }
            HvcOutcome::Wfi => {
                if self.platform.wfi(self.vcpu)? {
                    StepOutcome::Retired
                } else {
                    StepOutcome::Exit(ExitReason::Wfi)
                }
            }
        })
    }

    pub(crate) fn check_fp(&self) -> Result<(), Trap> {
        match (self.cpu.sys.cpacr_el1 >> 20) & 3 {
            3 => Ok(()),
            1 if self.cpu.pstate.el == 1 => Ok(()),
            _ => Err(Trap::sync(7)),
        }
    }

    fn execute<const WATCH: bool>(
        &mut self,
        mut pre_exec: impl FnMut(&mut CpuState, u32, Option<Instruction>),
    ) -> Result<StepOutcome, Trap> {
        use Instruction::*;
        let sync = |ec, iss, far| Err(Trap::Sync { ec, iss, far });
        let pc = self.cpu.pc;
        if pc & 3 != 0 {
            return sync(0x22, 0, Some(pc));
        }
        let mut bytes = [0; 4];
        self.access(pc, AccessKind::Fetch, &mut bytes)?;
        if WATCH && let Some(t) = &self.el0_trace {
            t.record_pc(&self.cpu);
        }
        let word = u32::from_le_bytes(bytes);
        // BRK always takes a synchronous exception at the faulting PC.
        if word & 0xffe0_001f == 0xd420_0000 {
            return sync(0x3c, (word >> 5) & 0xffff, None);
        }
        let decoded = decode(word);
        pre_exec(&mut self.cpu, word, decoded.ok());
        let insn = decoded.map_err(|f| match f {
            DecodeFault::Undefined => Trap::sync(0),
            DecodeFault::Unimplemented => Trap::Unsupported(word),
        })?;
        let mut next = pc.wrapping_add(4);
        let mut out = StepOutcome::Retired;
        match insn {
            Integer { op, rd, rn, width } => self.cpu.integer(op, rd, rn, width),
            Branch { kind, offset } => next = self.cpu.branch(kind, offset, next),
            Vector { op, rd, rn, rm } => {
                self.check_fp()?;
                self.cpu.vector(op, rd, rn, rm);
            }
            IntExt(i) => self.cpu.int_ext(i),
            Float(i) => {
                self.check_fp()?;
                self.cpu.float(i);
            }
            Crypto { op, rd, rn, rm } => {
                self.check_fp()?;
                self.cpu.crypto(op, rd, rn, rm);
            }
            AtomicPair(p) => self.atomic_pair(p)?,
            MemExt(m) => self.mem_ext(m, &mut next)?,
            CacheZero { rt } => self.cache_zero(rt, word)?,
            Memory(t) => self.transfer(t)?,
            Exclusive(ex) if word & (1 << 23) != 0 => self.ordered(ex)?,
            Exclusive(ex) => self.exclusive(ex)?,
            Atomic(at) => self.atomic(at)?,
            Clrex => self.clear_exclusive()?,
            Pauth { op, rd, rn } => self.cpu.pauth(self.policy, op, rd, rn),
            Nop | Barrier => {}
            Dc {
                rt,
                invalidate_only: inv,
            } => self.data_cache(rt, inv, word)?,
            Ic {
                kind,
                rt,
                shareable: sh,
            } => self.instruction_cache(kind, rt, sh)?,
            Wfi if self.cpu.pstate.el == 0 && self.cpu.sys.sctlr_el1 & (1 << 16) == 0 => {
                // SCTLR_EL1.nTWI clear. A64 WFI has CV=1, COND=AL, RV=0 and TI=0.
                return sync(0x01, (1 << 24) | (0xe << 20), None);
            }
            Wfi => {
                if let Some(t) = &self.el0_trace {
                    t.record_wfi();
                }
                if !self.platform.wfi(self.vcpu)? {
                    out = StepOutcome::Exit(ExitReason::Wfi);
                }
            }
            Svc(imm) => return sync(0x15, imm.into(), None),
            System { read, register, rt } => self.system(read, register, rt, word)?,
            Daif { set, mask } => {
                if self.cpu.pstate.el == 0 && self.cpu.sys.sctlr_el1 & (1 << 9) == 0 {
                    return Err(Self::reg_trap(word));
                }
                if set {
                    self.cpu.pstate.daif |= mask;
                } else {
                    self.cpu.pstate.daif &= !mask;
                }
            }
            _ if self.cpu.pstate.el == 0 => return Err(Trap::sync(0)),
            AtTranslate { op, rt } => self.at_translate(op, rt)?,
            SelectSp(value) => self.cpu.pstate.spsel = value,
            Hvc(imm) | Smc(imm) => {
                let outcome = if matches!(insn, Hvc(_)) {
                    self.platform.hvc_with_pauth(
                        self.vcpu,
                        imm,
                        &mut self.cpu.x,
                        &mut self.cpu.keys,
                    )?
                } else {
                    self.platform
                        .smc_with_pauth(self.vcpu, imm, &mut self.cpu.x, &self.cpu.keys)?
                };
                out = self.handle_hvc_outcome(imm, outcome)?;
            }
            Eret => next = self.exception_return(None)?,
            Tlbi {
                kind,
                rt,
                shareable: sh,
            } => {
                let operand = self.cpu.reg(rt, false);
                self.invalidate(kind, operand);
                if sh {
                    self.platform.tlbi_broadcast(kind, operand);
                }
            }
        }
        self.cpu.pc = next;
        Ok(out)
    }

    fn exception_return(&mut self, auth: Option<bool>) -> Result<u64, Trap> {
        let saved = self.cpu.sys.spsr_el1;
        let restored = Pstate::restore(saved).ok_or(Trap::sync(0x0e))?;
        let mut next = self.cpu.sys.elr_el1;
        if let Some(key_b) = auth {
            next = self
                .cpu
                .pauth_value(self.policy, 4 + u8::from(key_b), next, self.cpu.sp());
            // ERETAA/B need the same native context flush as plain ERET.
            self.stats.tlb_invalidations += 1;
        }
        self.clear_exclusive()?;
        self.cpu.pstate = restored;
        self.set_pan(saved & (1 << 22) != 0);
        self.cpu.uao = saved & (1 << 23) != 0;
        self.cpu.dit = saved & (1 << 24) != 0;
        self.cpu.ssbs = saved & (1 << 12) != 0;
        if let Some(t) = &self.el0_trace {
            t.record_eret_el0(self.vcpu, &self.cpu, next);
        }
        Ok(next)
    }

    pub(crate) fn isa_ext(&mut self, op: crate::IsaExt, next: &mut u64) -> Result<(), Trap> {
        use crate::IsaExt::*;
        match op {
            VectorExt { op, rd, rn, rm } => {
                self.check_fp()?;
                self.cpu.vector_ext(op, rd, rn, rm);
            }
            FloatCondCompare { cmp, cond, nzcv } => {
                self.check_fp()?;
                self.cpu.float_cond_compare(cmp, cond, nzcv);
            }
            AtomicExtrema {
                rs,
                rt,
                rn,
                bytes: b,
                signed: s,
                min: m,
                acquire: a,
                release: r,
            } => self.atomic_extrema([rs, rt, rn], b, s, m, a, r)?,
            RcpcMem { transfer, narrow } => self.rcpc(transfer, narrow)?,
            PauthLoad {
                rt,
                rn,
                offset: o,
                writeback: w,
                key_b: k,
            } => self.pauth_load(rt, rn, o, w, k)?,
            Pacga { rd, rn, rm } => self.cpu.put(rd, false, self.cpu.pacga(self.policy, rn, rm)),
            PauthBranch {
                rn,
                modifier,
                link,
                key_b,
            } => {
                let ptr = self.cpu.reg(rn, false);
                let m = modifier.map_or(0, |r| self.cpu.reg(r, true));
                let target = self
                    .cpu
                    .pauth_value(self.policy, 4 + u8::from(key_b), ptr, m);
                if link {
                    self.cpu.x[30] = *next;
                }
                *next = target;
            }
            SetDit(value) => self.cpu.dit = value,
            SetSsbs(value) => self.cpu.ssbs = value,
            _ if self.cpu.pstate.el == 0 => return Err(Trap::sync(0)),
            SetUao(value) => self.cpu.uao = value,
            SetPan(value) => self.set_pan(value),
            DcSetWay => {}
            EretAuth { key_b } => *next = self.exception_return(Some(key_b))?,
        }
        Ok(())
    }
}
