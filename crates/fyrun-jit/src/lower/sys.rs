//! Only bypass exec_sys for explicit platform contracts. Denied accesses
//! leave before retirement, allowing the interpreter to build the syndrome.
use super::mem::{Access, StoreGuard};
use crate::CntvctFastPath;
use crate::abi::*;
use crate::emit::sse::Xmm::X0;
use crate::emit::x64::{Alu, Cc, Encoder, Reg::*};
use crate::tlb::{IC_CLEAN, Layout, READ, WRITE};
use fyrun_arm64::arch as timer;
use fyrun_arm64::{CpuState, Index, Instruction, Operand, Transfer};
use fyrun_types::VmmError;
use std::sync::Arc;

const CNTVCT: u16 = 0xdf02;
const DCZ_BYTES: usize = 4 << fyrun_arm64::native::DCZ_BS;
const _: () = assert!(DCZ_BYTES == 64);

pub(crate) fn fp_sysreg_offset(read: bool, id: u16) -> Option<i32> {
    match id {
        // MSR FPCR must leave the block to invalidate checked_fpcr.
        0xda20 if read => Some(FPCR),
        0xda21 => Some(FPSR),
        _ => None,
    }
}

#[derive(Clone, Copy, Default, PartialEq, Eq, Hash)]
enum Source {
    #[default]
    Slow,
    Retired,
    Timer,
}

#[derive(Clone, Copy, Default, PartialEq, Eq, Hash)]
pub(crate) struct SysMode {
    source: Source,
    pub(crate) user: bool,
    pub(crate) fast_pac_hvc: bool,
    pub(crate) uao: bool,
    pub(crate) core_regs: bool,
    pub(crate) uma: bool,
    uci: bool,
    pub(crate) check_irq: bool,
    pub(crate) check_isr: bool,
    pub(crate) check_tlbi: bool,
    counters: u8,
    no_dze: bool,
    pub(crate) lockfree_smp_store: bool,
}

impl SysMode {
    pub fn new(
        cpu: &CpuState,
        path: CntvctFastPath,
        lockfree_smp_store: bool,
        (irq, check_tlbi, core_regs, check_isr): (bool, bool, bool, bool),
    ) -> (Self, Option<Arc<dyn fyrun_arm64::CounterSource>>) {
        let (source, timer) = match path {
            CntvctFastPath::Slow => (Source::Slow, None),
            CntvctFastPath::Retired => (Source::Retired, None),
            CntvctFastPath::Timer(timer) => (Source::Timer, Some(timer)),
        };
        let mode = Self {
            source,
            core_regs,
            lockfree_smp_store,
            check_isr,
            check_tlbi,
            ..Default::default()
        };
        (mode.for_state(cpu, cpu.pstate, irq), timer)
    }

    pub(crate) fn for_state(mut self, cpu: &CpuState, p: fyrun_arm64::Pstate, irq: bool) -> Self {
        self.user = p.el == 0;
        self.uao = cpu.uao;
        self.uma = cpu.sys.sctlr_el1 & (1 << 9) != 0;
        self.uci = cpu.sys.sctlr_el1 & (1 << 26) != 0;
        let counters = cpu.sys.cntkctl_el1 as u8 & 3;
        self.counters = if self.user { counters } else { 3 };
        self.no_dze = self.user && cpu.sys.sctlr_el1 & (1 << 14) == 0;
        self.check_irq = irq;
        self
    }

    pub(crate) fn allow_cache_zero(self) -> bool {
        !self.no_dze
    }

    pub(crate) fn allow_data_cache(self, invalidate_only: bool) -> bool {
        !self.user || (!invalidate_only && self.uci)
    }
}

#[derive(Default)]
pub(crate) struct SlowDecode {
    pub insn: Option<Instruction>,
    pub access: Option<(Transfer, u64)>,
    pub atomic: Option<(u8, u64, bool, bool)>,
    pub tlbi_op: Option<(fyrun_arm64::Invalidate, u64)>,
}

pub(crate) fn decode_slow_insn(
    cpu: &CpuState,
    policy: fyrun_arm64::PauthPolicy,
    word: Option<u32>,
    insn: Option<Instruction>,
) -> (SlowDecode, bool) {
    use fyrun_arm64::{IsaExt, MemExt};
    let mut is_miss = false;
    let access = insn
        .and_then(|i| super::mem::Access::decode(i, cpu.pc).or_else(|| cache_zero_refill(i, cpu)))
        .or_else(|| Some(super::mem_ext::Extended::decode(insn?, word?)?.refill(cpu, policy)))
        .map(|a| {
            let t = a.transfer;
            // MMU-off LDTR/STTR have no separate EL0 translation to count.
            let unprivileged = t.index == Index::Unprivileged;
            is_miss =
                (!unprivileged || cpu.sys.sctlr_el1 & 1 != 0) && (!t.vector || fp_enabled(cpu));
            let va = a.literal.unwrap_or_else(|| {
                let base = cpu.reg(t.rn, true);
                if t.index == Index::Post {
                    base
                } else {
                    base.wrapping_add(cpu.operand(t.offset, 64))
                }
            });
            (t, va)
        });
    let atomic = match insn {
        Some(Instruction::MemExt(MemExt::IsaExt(IsaExt::AtomicExtrema { rn, bytes, .. }))) => {
            Some((bytes, cpu.reg(rn, true), false, false))
        }
        Some(Instruction::Atomic(a)) => Some((a.bytes, cpu.reg(a.rn, true), false, false)),
        Some(Instruction::AtomicPair(p)) if p.kind == fyrun_arm64::PairKind::Cas => {
            Some((p.bytes, cpu.reg(p.rn, true), false, false))
        }
        Some(Instruction::Exclusive(t)) if word.is_some_and(|w| w & (1 << 23) == 0) => {
            Some((t.bytes, cpu.reg(t.rn, true), t.load, true))
        }
        _ => None,
    };
    let tlbi_op = match insn {
        Some(Instruction::Tlbi { kind, rt, .. }) => Some((kind, cpu.reg(rt, false))),
        _ => None,
    };
    (
        SlowDecode {
            insn,
            access,
            atomic,
            tlbi_op,
        },
        is_miss,
    )
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn make_exec_ctx(
    cpu: &CpuState,
    layout: crate::tlb::Layout,
    policy: fyrun_arm64::PauthPolicy,
    smp: bool,
    cntvct: CntvctFastPath,
    fast_pac_hvc: bool,
    lockfree_smp_store: bool,
    watch: bool,
    polls: (bool, bool, bool, bool),
) -> (IbtcContext, Option<Arc<dyn fyrun_arm64::CounterSource>>) {
    let (mut mode, timer) = SysMode::new(cpu, cntvct, lockfree_smp_store, polls);
    mode.fast_pac_hvc = fast_pac_hvc;
    let ctx = IbtcContext {
        el: cpu.pstate.el,
        mmu: cpu.sys.sctlr_el1 & 1 != 0,
        layout,
        policy: policy as u8,
        smp,
        pan: cpu.pstate.el == 1 && cpu.pan,
        uao: cpu.uao,
        watch,
        mode,
    };
    (ctx, timer)
}

pub(crate) fn cache_zero_refill(insn: Instruction, cpu: &CpuState) -> Option<Access> {
    let Instruction::CacheZero { rt } = insn else {
        return None;
    };
    if cpu.pstate.el == 0 && cpu.sys.sctlr_el1 & (1 << 14) == 0 {
        return None;
    }
    Some(Access {
        transfer: Transfer {
            rt,
            rn: 0,
            bytes: DCZ_BYTES as u8,
            load: false,
            signed: false,
            vector: false,
            second: None,
            index: Index::Offset,
            offset: Operand::Immediate(0),
        },
        literal: Some(cpu.reg(rt, false) & !(DCZ_BYTES as u64 - 1)),
        narrow: false,
    })
}

// The live context owns the timer Arc for the whole native entry. CNTPCT
// and CNTFRQ use read_sysreg, including its vCPU validation, just like MRS.
pub(crate) extern "C" fn jit_cntvct_helper(ctx: &mut JitContext, id: u32) -> u64 {
    #[cfg(test)]
    tests::mid_block_rendezvous();
    let result = match &ctx.timer {
        Some(t) if id == u32::from(CNTVCT) => t.now(),
        Some(t) => t
            .read_sysreg(ctx.vcpu as u16, id as u16)
            .and_then(|value| value.ok_or(VmmError::Unsupported("unhandled JIT timer register"))),
        None => Err(VmmError::Unsupported("missing JIT timer")),
    };
    match result {
        Ok(value) => value,
        Err(error) => {
            ctx.sys_error = Some(error);
            ctx.sys_failed = 1;
            0
        }
    }
}

pub(crate) extern "C" fn jit_pac_hvc_helper(ctx: &mut JitContext) -> u32 {
    if !fyrun_arm64::native::is_pac_hvc_fn(ctx.x[0]) {
        return 0;
    }
    let Some(handler) = &ctx.pac_hvc else {
        return 0;
    };
    let mut keys = ctx.pauth_keys();
    match handler.handle_pac_hvc(ctx.vcpu as u16, &mut ctx.x, &mut keys) {
        Ok(true) => {
            ctx.keys = [keys.ia, keys.ib, keys.da, keys.db];
            ctx.key_ga = keys.ga;
            ctx.keys_dirty = true;
            1
        }
        Ok(false) => 0,
        Err(error) => {
            ctx.sys_error = Some(error);
            ctx.sys_failed = 1;
            0
        }
    }
}

impl Encoder {
    pub(crate) fn ic_ivau(&mut self, pc: u64, word: u32, rt: u8, layout: Layout) {
        self.cache_probe(pc, word, rt, IC_CLEAN, layout);
    }

    pub(crate) fn data_cache(
        &mut self,
        pc: u64,
        word: u32,
        rt: u8,
        invalidate_only: bool,
        layout: Layout,
    ) {
        // IVAC checks write permission but never stores or breaks a reservation.
        let perm = if invalidate_only { WRITE } else { READ };
        self.cache_probe(pc, word, rt, perm, layout);
    }

    fn cache_probe(&mut self, pc: u64, word: u32, rt: u8, perm: u32, layout: Layout) {
        // Preserve NZCV across the lookup and in the precise interpreter exit.
        self.stage_flags();
        self.get(Ax, rt, false);
        let mut sites = crate::exits::Sites::default();
        self.lookup(1, false, perm, layout, &mut sites);
        self.defer(
            crate::exits::Misses::plain(sites),
            pc,
            crate::exits::ExitAction::Retry(word),
            0,
        );
    }

    pub(crate) fn cache_zero(
        &mut self,
        pc: u64,
        word: u32,
        rt: u8,
        layout: Layout,
        guard: StoreGuard,
    ) -> Result<(), VmmError> {
        let mut misses = crate::exits::Misses::default();
        self.get(Ax, rt, false);
        self.immediate(Alu::And, Ax, -(DCZ_BYTES as i32));
        self.fast_address_guarded(DCZ_BYTES as u8, false, WRITE, layout, guard, &mut misses)?;
        self.record_access(misses, pc, word);
        if self.simd.avx2 {
            // VEX.128 VPXOR clears YMM0[255:128]; VMOVDQU stores 64 bytes in
            // two 32-byte writes, followed by VZEROUPPER for SSE cleanliness.
            self.vpxor(X0, X0, X0);
            self.bytes.extend([
                0xc5, 0xfe, 0x7f, 0x00, 0xc5, 0xfe, 0x7f, 0x40, 0x20, 0xc5, 0xf8, 0x77,
            ]);
        } else {
            self.pxor(X0, X0);
            for disp in [0, 16, 32, 48] {
                self.movdqu_store(Ax, disp, X0);
            }
        }
        if guard == StoreGuard::Smp {
            self.unlock_line();
        }
        Ok(())
    }

    pub(crate) fn barrier(&mut self, pc: u64, word: u32, smp: bool) -> Result<(), VmmError> {
        if !smp {
            return Ok(());
        }
        // On x86-64 TSO, load-only (LD/OSHLD/NSHLD/ISHLD, crm&3==1) and store-only
        // (ST/OSHST/NSHST/ISHST, crm&3==2) DMB barriers do not need MFENCE.
        let needs_mfence = if word & 0xffff_f0ff == 0xd503_30bf {
            !matches!((word >> 8) & 3, 1 | 2)
        } else {
            word & 0xff != 0xdf
        };
        if needs_mfence {
            self.bytes.extend([0x0f, 0xae, 0xf0]); // Full DMB / DSB: MFENCE
        }
        self.barrier_poll(pc.wrapping_add(4))
    }

    // Only the inactive bank is current in memory. Re-selecting the live
    // bank must leave SP_REG untouched, even after SP arithmetic.
    fn switch_sp(&mut self, value: bool) {
        let (save, load) = if value {
            (SP_EL0, SP_EL1)
        } else {
            (SP_EL1, SP_EL0)
        };
        self.store(CTX, save, SP_REG, 8);
        self.load(SP_REG, CTX, load, 8, false);
        self.mem(false, &[0xc7], 0, CTX, SPSEL, false);
        self.bytes.extend(u32::from(value).to_le_bytes());
    }

    pub(crate) fn select_sp(&mut self, value: bool) -> Result<(), VmmError> {
        self.stage_flags();
        self.sp_aligned_16 = false;
        self.memory_imm32(Alu::Cmp, CTX, SPSEL, i8::from(value));
        let done = self.jump(Some(Cc::Equal));
        self.switch_sp(value);
        self.patch(done, self.label())
    }

    fn select_sp_register(&mut self, rt: u8) -> Result<(), VmmError> {
        if rt == 31 {
            return self.select_sp(false);
        }
        self.stage_flags();
        self.sp_aligned_16 = false;
        self.get(Ax, rt, false);
        self.alu_immediate(Alu::And, Ax, 1, false);
        self.alu_mem(Alu::Cmp, Ax, CTX, SPSEL, false);
        let same = self.jump(Some(Cc::Equal));
        let to_el0 = self.jump(Some(Cc::Below)); // new < old iff 1 -> 0
        self.switch_sp(true);
        let done = self.jump(None);
        self.patch(to_el0, self.label())?;
        self.switch_sp(false);
        self.patch(same, self.label())?;
        self.patch(done, self.label())
    }

    pub(crate) fn system(
        &mut self,
        mode: SysMode,
        pc: u64,
        word: u32,
        read: bool,
        id: u16,
        rt: u8,
    ) -> Result<bool, VmmError> {
        let el1_core = !mode.user && mode.core_regs;
        let daif = mode.core_regs && (!mode.user || mode.uma);
        if mode.core_regs
            && let Some(offset) = fp_sysreg_offset(read, id)
        {
            self.stage_flags();
            self.guard_fp(pc, word)?;
            if !read {
                self.get(Ax, rt, false);
                if rt != 31 {
                    self.alu_immediate(Alu::And, Ax, 0xf800_009f_u32 as i32, false);
                }
                self.store(CTX, FPSR, Ax, 4);
            } else if rt != 31 {
                let reg = self.allocate(rt, true);
                self.load(reg, CTX, offset, 4, false);
            }
            return Ok(true);
        }
        if id == timer::ISR_EL1 && read && !mode.user && mode.check_isr {
            self.stage_flags();
            self.load(R11, CTX, ISR_PENDING, 8, false);
            self.load(Ax, R11, 0, 4, false);
            self.alu_immediate(Alu::And, Ax, 7, false);
            self.slow_exit(Some(Cc::NotEqual), pc, word);
            self.put(rt, false, Ax);
            return Ok(true);
        }
        if id == 0xc212 && read && el1_core {
            if rt != 31 {
                let reg = self.allocate(rt, true);
                self.imm(reg, 4);
            }
            return Ok(true);
        }
        let offset = match id {
            0xde82 if mode.source != Source::Slow => TPIDR_EL0,
            0xde83 if mode.source != Source::Slow && (read || !mode.user) => TPIDRRO_EL0,
            0xc684 if mode.source != Source::Slow && !mode.user => TPIDR_EL1,
            0xc200 if el1_core => SPSR_EL1,
            0xc201 if el1_core => ELR_EL1,
            // Only EL1h can access the inactive bank. EL1t must trap.
            0xc208 if el1_core => {
                self.stage_flags();
                self.memory_imm32(Alu::Cmp, CTX, SPSEL, 0);
                self.slow_exit(Some(Cc::Equal), pc, word);
                SP_EL0
            }
            0xc210 if el1_core => {
                if !read {
                    self.select_sp_register(rt)?;
                } else if rt != 31 {
                    let reg = self.allocate(rt, true);
                    self.load(reg, CTX, SPSEL, 4, false);
                }
                return Ok(true);
            }
            0xc290 if el1_core => ESR_EL1,
            0xc300 if el1_core => FAR_EL1,
            0xc600 if read && el1_core => VBAR_EL1,
            0xc080 if read && el1_core => SCTLR_EL1,
            0xc100 if read && el1_core => TTBR0_EL1,
            0xc101 if read && el1_core => TTBR1_EL1,
            0xc102 if read && el1_core => TCR_EL1,
            0xc510 if read && el1_core => MAIR_EL1,
            0xc213 if read && el1_core => PAN_BIT,
            0xda11 if daif && read => DAIF_BITS,
            0xda11 if daif => return self.daif_register(pc, rt),
            timer::CNTFRQ_EL0
                if mode.source == Source::Retired
                    && (!mode.user || (read && mode.counters != 0)) =>
            {
                CNTFRQ_EL0
            }
            timer::CNTPCT_EL0 | CNTVCT | timer::CNTFRQ_EL0 | timer::CNTV_CTL_EL0
                if read && mode.source != Source::Slow =>
            {
                let allowed = match id {
                    CNTVCT => mode.counters & 2 != 0,
                    timer::CNTPCT_EL0 => mode.counters & 1 != 0,
                    timer::CNTFRQ_EL0 => mode.counters != 0,
                    _ => !mode.user && mode.source == Source::Timer,
                };
                if !allowed {
                    return Ok(false);
                }
                if mode.source == Source::Timer {
                    self.timer_read(pc, word, id)?;
                } else {
                    // retired_base is pre-offset by initial_budget; subtract live BUDGET_REG.
                    self.stage_flags();
                    self.load(Ax, CTX, RETIRED_BASE, 8, false);
                    self.alu(Alu::Sub, Ax, BUDGET_REG, true);
                    if self.prefix != 0 {
                        self.immediate(Alu::Add, Ax, i32::from(self.prefix));
                    }
                }
                self.put(rt, false, Ax);
                return Ok(true);
            }
            _ => return Ok(false),
        };
        // MOV and register allocation preserve a pending EFLAGS definition.
        if rt != 31 {
            let reg = self.allocate(rt, read);
            if read {
                self.load(reg, CTX, offset, 8, false);
            } else {
                self.store(CTX, offset, reg, 8);
            }
        } else if !read {
            self.imm(Ax, 0);
            self.store(CTX, offset, Ax, 8);
        }
        Ok(true)
    }

    fn evict_volatile_vectors(&mut self) {
        let volatile = if cfg!(windows) {
            3
        } else {
            crate::xmm_cache::HOST.len()
        };
        for &xmm in &crate::xmm_cache::HOST[..volatile] {
            self.borrow_scratch(xmm);
        }
    }

    pub(crate) fn pac_hvc(&mut self, pc: u64, word: u32) {
        self.stage_flags();
        self.evict_volatile_vectors();
        // The handler sees the complete GPR file and may replace X0, X2 and X3.
        std::mem::take(&mut self.regs).spill(self);
        self.store(CTX, slot(0), X0_REG, 8);
        self.push(CTX); // align RSP
        #[cfg(windows)]
        self.immediate(Alu::Sub, Sp, 32);
        self.mov(ARG, CTX, true);
        self.load(Ax, CTX, PAC_HVC_FN, 8, false);
        self.call(Ax);
        #[cfg(windows)]
        self.immediate(Alu::Add, Sp, 32);
        self.pop(CTX);
        self.test_zero(Ax, false);
        self.slow_exit(Some(Cc::Equal), pc, word);
        self.load(X0_REG, CTX, slot(0), 8, false);
    }

    fn timer_read(&mut self, pc: u64, word: u32, id: u16) -> Result<(), VmmError> {
        self.stage_flags();
        self.evict_volatile_vectors();
        // SysV also clobbers two guest GPR mappings (RSI and RDI).
        self.push(CTX); // align RSP
        #[cfg(windows)]
        {
            self.immediate(Alu::Sub, Sp, 32); // shadow space
            self.imm(Dx, u64::from(id));
        }
        #[cfg(not(windows))]
        {
            self.push(Si);
            self.push(Di);
            self.imm(Si, u64::from(id));
        }
        self.mov(ARG, CTX, true);
        self.load(Ax, CTX, CNTVCT_FN, 8, false);
        self.call(Ax);
        #[cfg(windows)]
        self.immediate(Alu::Add, Sp, 32);
        #[cfg(not(windows))]
        {
            self.pop(Di);
            self.pop(Si);
        }
        self.pop(CTX);
        // On error commit the prefix only. The engine accounts for it and
        // propagates the host error without retrying the read or writing Rt.
        self.memory_imm32(Alu::Cmp, CTX, SYS_FAILED, 0);
        self.slow_exit(Some(Cc::NotEqual), pc, word);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    mod fp;
    mod pac_hvc;
    mod spsel;

    use crate::Tier1JitEngine;
    use fyrun_arm64::Invalidate;
    use fyrun_machine_arm64::{Arm64Machine, Arm64MachineConfig, platform::RAM_BASE};
    use fyrun_types::{Gpa, GuestMemory, VmmError};
    use std::sync::mpsc::{Receiver, Sender, channel};
    use std::time::Duration;

    fn machine(code: &[u32], vcpus: u16) -> Result<Arm64Machine, VmmError> {
        let m = Arm64Machine::new(Arm64MachineConfig::new(RAM_BASE, 4 << 20).with_vcpus(vcpus))?;
        let bytes: Vec<_> = code.iter().flat_map(|w| w.to_le_bytes()).collect();
        m.memory()
            .write_gpa(Gpa(m.initial_cpu_state().pc), &bytes)?;
        Ok(m)
    }

    type Rendezvous = (Sender<()>, Receiver<()>);
    thread_local! {
        static TIMER_READ: std::cell::Cell<Option<Rendezvous>> = const { std::cell::Cell::new(None) };
    }

    // The timer helper runs after the entry guard, inside the native block.
    // Bound both waits and keep assertion failures outside the C ABI.
    pub(crate) fn mid_block_rendezvous() {
        if let Some((start, done)) = TIMER_READ.take()
            && start.send(()).is_ok()
            && done.recv_timeout(Duration::from_secs(5)).is_err()
        {
            eprintln!("remote invalidation timed out");
        }
    }

    #[test]
    fn remote_epoch_after_entry_refetches_barrier_successor() -> Result<(), VmmError> {
        for barrier in [0xd503_3f9f, 0xd503_3fdf, 0xd503_3fbf] {
            let m = Arm64Machine::new(Arm64MachineConfig::new(RAM_BASE, 4 << 20).with_vcpus(2))?;
            let cpu = m.initial_cpu_state();
            let pc = cpu.pc;
            // MRS CNTVCT, MOV X1,#1, SUBS X2,X1,#1, barrier, MOV X3,#1
            let code = [
                0xd53b_e040u32,
                0xd280_0021,
                0xf100_0422,
                barrier,
                0xd280_0023,
            ];
            m.memory()
                .write_gpa(Gpa(pc), code.map(u32::to_le_bytes).as_flattened())?;
            let mut jit = Tier1JitEngine::new(m.config().exec_config, m.vcpu_platform(0)?, 0)?;
            jit.replace_state(cpu)?;
            let ((start, ready), (done, completed)) = (channel(), channel());
            TIMER_READ.set(Some((start, completed)));
            std::thread::scope(|scope| {
                let remote = scope.spawn(move || {
                    ready.recv_timeout(Duration::from_secs(5)).unwrap();
                    m.memory()
                        .write_gpa(Gpa(pc + 16), &0xd280_0543u32.to_le_bytes())
                        .unwrap();
                    m.tlbi_broadcast_hub().broadcast_tlbi(Invalidate::All, 0);
                    m.tlbi_broadcast_hub().broadcast_ic(None);
                    done.send(()).unwrap();
                });
                assert_eq!(jit.run(5).unwrap().retired, 5);
                remote.join().unwrap();
            });
            assert_eq!((jit.stats().native_retired, jit.state().pc), (5, pc + 20));
            assert_eq!(
                (jit.state().pstate.nzcv, &jit.state().x[1..4]),
                (6, &[1, 0, 42][..])
            );
        }
        Ok(())
    }

    #[test]
    fn native_core_sysregs_el1_and_traps() -> Result<(), VmmError> {
        use fyrun_arm64::{Interpreter, TranslationMode};
        let mrs = |id: u16, rt: u32| 0xd520_0000 | (u32::from(id) << 5) | rt;
        let msr = |id: u16, rt: u32| 0xd500_0000 | (u32::from(id) << 5) | rt;
        let m = Arm64Machine::new(Arm64MachineConfig::new(RAM_BASE, 4 << 20))?;
        let (mut s, cfg) = (m.initial_cpu_state(), m.config().exec_config);
        let pc = s.pc;
        (s.sys.esr_el1, s.sys.far_el1, s.sys.elr_el1) = (0x5600_0042, 0xdead_beef, 0x1234_5678);
        (s.sys.spsr_el1, s.sp_el0, s.sp_el1) = (0x6000_0000, 0x7000, 0x8000);
        (s.sys.vbar_el1, s.sys.sctlr_el1) = (RAM_BASE + 0x2000, 1 << 9);
        (s.sys.ttbr0_el1, s.sys.ttbr1_el1) = (0x1_0000_4000, 0x2_0000_8000);
        (s.sys.tcr_el1, s.sys.mair_el1, s.pstate.daif, s.pan) = (0x19_0019, 0x44ff, 0xa, true);
        (s.x[15], s.x[16], s.x[17], s.x[18], s.x[19]) = (0x1111, 0x2222, 0x3333, 0x4444, 0x5555);
        let rd = [
            0xc290, 0xc300, 0xc201, 0xc200, 0xc208, 0xc212, 0xda11, 0xc213, 0xc600, 0xc080, 0xc100,
            0xc101, 0xc102, 0xc510,
        ];
        let wr = [0xc201, 0xc200, 0xc208, 0xc290, 0xc300];
        let mut code: Vec<u32> = rd
            .iter()
            .enumerate()
            .map(|(i, &id)| mrs(id, i as u32))
            .collect();
        code.push(mrs(0xc290, 31));
        code.extend(wr.iter().enumerate().map(|(i, &id)| msr(id, 15 + i as u32)));
        code.extend([msr(0xc300, 31), mrs(0xc300, 14)]);
        let bytes: Vec<u8> = code.iter().flat_map(|w| w.to_le_bytes()).collect();
        m.memory().write_gpa(Gpa(pc), &bytes)?;
        let mut jit = Tier1JitEngine::new(cfg, m.vcpu_platform(0)?, 0)?;
        let mut vm = Interpreter::new(cfg, TranslationMode::SoftTlb, m.vcpu_platform(0)?, 0)?;
        jit.replace_state(s.clone())?;
        vm.replace_state(s)?;
        assert_eq!(jit.run(code.len() as u64)?, vm.run(code.len() as u64)?);
        assert_eq!((jit.state(), jit.stats().slow_steps), (vm.state(), 0));
        assert_eq!((jit.state().x[5], jit.state().x[14]), (4, 0));
        Ok(())
    }
}
