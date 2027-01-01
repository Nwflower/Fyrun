use super::emit::x64::{Encoder, Reg, Reg::*};
use super::tlb::{Entry, Layout};
use fyrun_arm64::{CpuState, Instruction, PauthPolicy};
use std::mem::offset_of;
use std::sync::atomic::{AtomicU32, AtomicU64};

#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub(super) struct EncoderFeatures {
    pub check_irq: bool,
    pub check_tlbi: bool,
    pub bmi2: bool,
    pub cmpxchg16b: bool,
    pub lzcnt: bool,
    pub avx2: bool,
    pub ssse3: bool,
    pub fma: bool,
    pub aes: bool,
    pub sha: bool,
    pub sse41: bool,
    pub sse42: bool,
    pub pclmulqdq: bool,
    pub f16c: bool,
}

impl EncoderFeatures {
    pub fn detect(cap: fyrun_types::HostSimdCap) -> Self {
        if cap == fyrun_types::HostSimdCap::Sse2 {
            return Self::default();
        }
        let avx = is_x86_feature_detected!("avx");
        Self {
            check_irq: false,
            check_tlbi: false,
            bmi2: is_x86_feature_detected!("bmi2"),
            cmpxchg16b: is_x86_feature_detected!("cmpxchg16b"),
            lzcnt: is_x86_feature_detected!("lzcnt"),
            avx2: avx && is_x86_feature_detected!("avx2"),
            ssse3: is_x86_feature_detected!("ssse3"),
            fma: avx && is_x86_feature_detected!("fma"),
            aes: is_x86_feature_detected!("aes"),
            sha: is_x86_feature_detected!("sha"),
            sse41: is_x86_feature_detected!("sse4.1"),
            sse42: is_x86_feature_detected!("sse4.2"),
            pclmulqdq: is_x86_feature_detected!("pclmulqdq"),
            f16c: avx && is_x86_feature_detected!("f16c"),
        }
    }
}

#[derive(Clone, Copy, Hash, PartialEq, Eq)]
pub(super) struct IbtcContext {
    pub el: u8,
    pub mmu: bool,
    pub layout: Layout,
    pub policy: u8,
    pub smp: bool,
    pub pan: bool,
    pub uao: bool,
    pub watch: bool,
    pub mode: super::lower::sys::SysMode,
}

/// Conservative predicate: returns `true` for any slow instruction that may read or write `cpu.v`.
pub(super) fn slow_touches_v(insn: Option<Instruction>) -> bool {
    use fyrun_arm64::{IsaExt, MemExt};
    match insn {
        None
        | Some(Instruction::Float(_) | Instruction::Vector { .. } | Instruction::Crypto { .. }) => {
            true
        }
        Some(Instruction::Memory(t)) => t.vector,
        Some(Instruction::MemExt(ext)) => match ext {
            MemExt::IsaExt(
                IsaExt::Pacga { .. }
                | IsaExt::PauthBranch { .. }
                | IsaExt::EretAuth { .. }
                | IsaExt::PauthLoad { .. }
                | IsaExt::AtomicExtrema { .. }
                | IsaExt::SetPan(_)
                | IsaExt::SetUao(_)
                | IsaExt::SetDit(_)
                | IsaExt::SetSsbs(_)
                | IsaExt::DcSetWay,
            ) => false,
            MemExt::IsaExt(IsaExt::RcpcMem { transfer, .. })
            | MemExt::Signed(transfer, _)
            | MemExt::NonTemporal(transfer)
            | MemExt::Literal(transfer, _) => transfer.vector,
            MemExt::IsaExt(IsaExt::FloatCondCompare { .. } | IsaExt::VectorExt { .. })
            | MemExt::Structure { .. } => true,
        },
        _ => false,
    }
}

static ZERO_EXCL_LINES: AtomicU64 = AtomicU64::new(0);
pub(super) static ZERO_IRQ_FLAG: AtomicU32 = AtomicU32::new(0);
pub(super) static ZERO_EPOCH_FLAG: AtomicU64 = AtomicU64::new(0);
pub const IBTC_LEN: usize = 4096;
pub const IBTC_WAYS: usize = 2;
pub const IBTC_SETS: usize = IBTC_LEN / IBTC_WAYS;
pub const IBTC_SET_SHIFT: u8 = 32 - IBTC_SETS.trailing_zeros() as u8;
pub(super) static EMPTY_IBTC: [IbtcEntry; IBTC_LEN] = [IbtcEntry::EMPTY; IBTC_LEN];
pub(super) const IBTC_MULT: u32 = 0x9e37_79b1;
const _: () = assert!(IBTC_SETS.is_power_of_two() && IBTC_WAYS == 2);

#[inline]
pub(crate) fn ibtc_set(pc: u64) -> usize {
    (((pc >> 2) as u32).wrapping_mul(IBTC_MULT) >> IBTC_SET_SHIFT) as usize
}

/// Flat slot index of Way 0, also used to index the per-entry bitmaps.
#[inline]
pub(super) fn ibtc_slot(pc: u64) -> usize {
    ibtc_set(pc) * IBTC_WAYS
}

// R10 stays live across direct jumps and IBTC dispatches.
#[cfg(windows)]
pub const ARG: Reg = Cx;
#[cfg(not(windows))]
pub const ARG: Reg = Di;
pub const CTX: Reg = R10;
pub const BUDGET_REG: Reg = Bp;
// These pins outlive the per-block register map, including across IBTC hits.
pub const SP_REG: Reg = R15;
pub const X0_REG: Reg = R14;

#[repr(C)]
#[derive(Clone, Copy)]
pub struct IbtcEntry {
    pub pc: u64,
    pub target: u64,
}

// Align each bank so a pair never straddles a 64-byte cache line.
#[repr(align(32))]
pub(super) struct IbtcTable {
    pub entries: [IbtcEntry; IBTC_LEN],
}
const _: () = assert!(size_of::<IbtcEntry>() * IBTC_WAYS == 32);
const _: () = assert!(size_of::<IbtcTable>() == 64 * 1024);

impl IbtcEntry {
    pub const EMPTY: Self = Self {
        pc: u64::MAX,
        target: 0,
    };
}

impl Default for IbtcEntry {
    fn default() -> Self {
        Self::EMPTY
    }
}

#[repr(C, align(16))]
pub struct JitContext {
    pub budget_remaining: u64,
    pub retired_base: u64,
    pub pc: u64,
    pub nzcv: [u8; 4],
    pub staged_nzcv: [u8; 4],
    pub fast: *const Entry,
    pub ram: *mut u8,
    pub hits: u64,
    pub blocks: u64,
    pub slow: u64,
    pub x: [u64; 31],
    pub sp: u64,
    pub irq_pending: *const u32,
    pub isr_pending: *const u32,
    pub excl_lines: *const u64,
    pub residents: *const AtomicU32,
    pub monitor: *const fyrun_arm64::atomic::ExclusiveMonitor,
    pub exclusive_fn: *const (),
    pub vcpu: usize,
    pub exclusive_error: Option<fyrun_types::VmmError>,
    pub tlbi_epoch_ptr: *const u64,
    pub tlbi_seen: u64,
    pub irq_enabled: u32,
    pub fp_enabled: u32,
    pub excl_active: u32,
    pub smp: bool,
    pub exit_edge: u8,
    pub eligibility_bias: usize,
    pub pauth_policy: PauthPolicy,
    pub fpsr: u32,
    pub fpcr: u32,
    pub saved_mxcsr: u32,
    pub clean_mxcsr: u32,
    pub status_mxcsr: u32,
    pub sctlr_el1: u64,
    pub pauth_layouts: *const [fyrun_arm64::native::PauthLayout; 4],
    pub pauth_fn: *const (),
    pub crypto_cpu: *mut CpuState,
    pub crypto_fn: *const (),
    pub neon_fn: *const (),
    pub ibtc: *const IbtcEntry,
    pub keys: [u128; 4],
    pub key_ga: u128,
    pub v: [u128; 32],
    pub tpidr_el0: u64,
    pub tpidrro_el0: u64,
    pub tpidr_el1: u64,
    pub cntfrq_el0: u64,
    pub spsr_el1: u64,
    pub elr_el1: u64,
    pub sp_el0: u64,
    pub esr_el1: u64,
    pub far_el1: u64,
    pub vbar_el1: u64,
    pub ttbr0_el1: u64,
    pub ttbr1_el1: u64,
    pub tcr_el1: u64,
    pub mair_el1: u64,
    pub daif_bits: u64,
    pub pan_bit: u64,
    pub timer: Option<std::sync::Arc<dyn fyrun_arm64::CounterSource>>,
    pub cntvct_fn: *const (),
    pub sys_failed: u32,
    pub qarma: *mut fyrun_arm64::pauth_fast::Qarma5Cache,
    pub sys_error: Option<fyrun_types::VmmError>,
    pub fast_traps: *mut std::ffi::c_void,
    pub trap_fn: *const (),
    pub entry: *const u8,
    pub fast_el0: *const Entry,
    // Append to preserve existing offsets in the other store modes.
    pub lse_fn: extern "C" fn(*mut JitContext, u64, u32) -> u32,
    pub sp_el1: u64,
    pub spsel: u32,
    pub keys_dirty: bool,
    pub pac_hvc: Option<std::sync::Arc<dyn fyrun_arm64::native::PacHvcFast>>,
    pub pac_hvc_fn: extern "C" fn(&mut JitContext) -> u32,
}

macro_rules! ctx_off {
    ($($name:ident => $field:ident),* $(,)?) => {
        $(pub const $name: i32 = offset_of!(JitContext, $field) as i32;)*
    };
}

ctx_off!(
    BUDGET => budget_remaining, RETIRED_BASE => retired_base, TPIDR_EL0 => tpidr_el0,
    TPIDRRO_EL0 => tpidrro_el0, TPIDR_EL1 => tpidr_el1, CNTFRQ_EL0 => cntfrq_el0,
    SCTLR_EL1 => sctlr_el1, SPSR_EL1 => spsr_el1, ELR_EL1 => elr_el1, SP_EL0 => sp_el0,
    ESR_EL1 => esr_el1, FAR_EL1 => far_el1, VBAR_EL1 => vbar_el1, TTBR0_EL1 => ttbr0_el1,
    TTBR1_EL1 => ttbr1_el1, TCR_EL1 => tcr_el1, MAIR_EL1 => mair_el1, DAIF_BITS => daif_bits,
    PAN_BIT => pan_bit, CNTVCT_FN => cntvct_fn, SYS_FAILED => sys_failed, PC => pc,
    NZCV => nzcv, STAGED_NZCV => staged_nzcv, FAST => fast, HITS => hits, BLOCKS => blocks,
    SLOW => slow, EXIT_EDGE => exit_edge, IRQ_PENDING => irq_pending, ISR_PENDING => isr_pending, RESIDENTS => residents, EXCL_LINES => excl_lines,
    EXCLUSIVE_FN => exclusive_fn, LSE_FN => lse_fn, TLBI_EPOCH_PTR => tlbi_epoch_ptr, TLBI_SEEN => tlbi_seen,
    IRQ_ENABLED => irq_enabled, FPCR => fpcr, SAVED => saved_mxcsr, CLEAN => clean_mxcsr,
    STATUS => status_mxcsr, FPSR => fpsr, EXCL_ACTIVE => excl_active, ELIGIBILITY_BIAS => eligibility_bias,
    FP_ENABLED => fp_enabled, PAUTH_FN => pauth_fn, CRYPTO_FN => crypto_fn, NEON_FN => neon_fn,
    IBTC => ibtc, TRAP_FN => trap_fn, ENTRY => entry, FAST_EL0 => fast_el0,
    SP_EL1 => sp_el1, SPSEL => spsel, PAC_HVC_FN => pac_hvc_fn,
);

pub(super) fn slot(r: u8) -> i32 {
    if r == 31 {
        offset_of!(JitContext, sp) as i32
    } else {
        offset_of!(JitContext, x) as i32 + 8 * i32::from(r)
    }
}

pub(super) fn vslot(r: u8) -> i32 {
    offset_of!(JitContext, v) as i32 + 16 * i32::from(r)
}

pub(super) fn fp_enabled(cpu: &CpuState) -> bool {
    match (cpu.sys.cpacr_el1 >> 20) & 3 {
        3 => true,
        1 => cpu.pstate.el == 1,
        _ => false,
    }
}

pub(super) fn pauth_layouts_for_tcr(tcr_el1: u64) -> [fyrun_arm64::native::PauthLayout; 4] {
    std::array::from_fn(|i| fyrun_arm64::native::PauthLayout::new(tcr_el1, i & 1 != 0, i & 2 == 0))
}

pub(super) fn irq_mask(daif: u8) -> u32 {
    u32::from(daif & 2 == 0) | (u32::from(daif & 1 == 0) << 1)
}

/// Unpublish the stack-local trap state before it can move or be dropped.
pub(super) struct TrapGuard<'a>(pub &'a mut JitContext);

impl Drop for TrapGuard<'_> {
    fn drop(&mut self) {
        self.0.fast_traps = std::ptr::null_mut();
    }
}

impl JitContext {
    pub(super) fn bind_bank(&mut self, fast: &super::tlb::banks::FastTlbBanks, guarded: bool) {
        self.fast_el0 = fast.el0_entries_ptr();
        self.bind_entries(
            fast.active_tlb().entries_ptr(),
            fast.active_tlb().eligibility.as_ptr(),
        );
        self.ibtc = if guarded {
            fast.guarded_ibtc().as_ptr()
        } else {
            fast.active_ibtc().as_ptr()
        };
    }

    // Sets are aligned to twice the entry size, so pre-subtracting the
    // scaled base here saves a SUB on every atomic, exclusive and IVAU hit.
    pub(super) fn bind_entries(&mut self, fast: *const Entry, eligibility: *const u8) {
        self.fast = fast;
        self.eligibility_bias =
            (eligibility as usize).wrapping_sub(fast as usize / size_of::<Entry>());
    }

    pub fn empty() -> Self {
        Self {
            budget_remaining: 0,
            retired_base: 0,
            pc: 0,
            nzcv: [0; 4],
            staged_nzcv: [0; 4],
            fast: std::ptr::null(),
            fast_el0: std::ptr::null(),
            ram: std::ptr::null_mut(),
            hits: 0,
            blocks: 0,
            slow: 0,
            exit_edge: 0,
            x: [0; 31],
            sp: 0,
            irq_pending: &ZERO_IRQ_FLAG as *const AtomicU32 as *const u32,
            isr_pending: &ZERO_IRQ_FLAG as *const AtomicU32 as *const u32,
            excl_lines: ZERO_EXCL_LINES.as_ptr(),
            residents: std::ptr::null(),
            monitor: std::ptr::null(),
            exclusive_fn: super::lower::excl::exclusive as *const (),
            lse_fn: super::lower::lse::lse_guarded,
            vcpu: 0,
            exclusive_error: None,
            tlbi_epoch_ptr: &ZERO_EPOCH_FLAG as *const AtomicU64 as *const u64,
            tlbi_seen: 0,
            irq_enabled: 0,
            fp_enabled: 0,
            excl_active: 0,
            smp: false,
            eligibility_bias: 0,
            pauth_policy: PauthPolicy::NullCompat,
            fpsr: 0,
            fpcr: 0,
            saved_mxcsr: 0,
            clean_mxcsr: 0x1f80,
            status_mxcsr: 0,
            sctlr_el1: 0,
            pauth_layouts: std::ptr::null(),
            pauth_fn: super::lower::pauth::jit_pauth_helper as *const (),
            crypto_cpu: std::ptr::null_mut(),
            crypto_fn: super::lower::crypto::jit_crypto_helper as *const (),
            neon_fn: super::lower::neon::jit_neon_helper as *const (),
            ibtc: EMPTY_IBTC.as_ptr(),
            keys: [0; 4],
            key_ga: 0,
            v: [0; 32],
            tpidr_el0: 0,
            tpidrro_el0: 0,
            tpidr_el1: 0,
            cntfrq_el0: 0,
            spsr_el1: 0,
            elr_el1: 0,
            sp_el0: 0,
            sp_el1: 0,
            spsel: 0,
            keys_dirty: false,
            pac_hvc: None,
            pac_hvc_fn: super::lower::sys::jit_pac_hvc_helper,
            esr_el1: 0,
            far_el1: 0,
            vbar_el1: 0,
            ttbr0_el1: 0,
            ttbr1_el1: 0,
            tcr_el1: 0,
            mair_el1: 0,
            daif_bits: 0,
            pan_bit: 0,
            timer: None,
            cntvct_fn: super::lower::sys::jit_cntvct_helper as *const (),
            sys_failed: 0,
            qarma: std::ptr::null_mut(),
            sys_error: None,
            fast_traps: std::ptr::null_mut(),
            trap_fn: super::fast_traps::trap as *const (),
            entry: std::ptr::null(),
        }
    }

    #[inline]
    pub(super) fn load_sys(&mut self, cpu: &CpuState) {
        let s = &cpu.sys;
        (self.sctlr_el1, self.tpidr_el0, self.tpidrro_el0) =
            (s.sctlr_el1, s.tpidr_el0, s.tpidrro_el0);
        (self.tpidr_el1, self.cntfrq_el0, self.spsr_el1) = (s.tpidr_el1, s.cntfrq_el0, s.spsr_el1);
        (self.elr_el1, self.esr_el1, self.far_el1) = (s.elr_el1, s.esr_el1, s.far_el1);
        (self.sp_el0, self.sp_el1) = (cpu.sp_el0, cpu.sp_el1);
        self.spsel = u32::from(cpu.pstate.spsel);
        (self.vbar_el1, self.ttbr0_el1, self.ttbr1_el1) = (s.vbar_el1, s.ttbr0_el1, s.ttbr1_el1);
        (self.tcr_el1, self.mair_el1) = (s.tcr_el1, s.mair_el1);
        self.daif_bits = u64::from(cpu.pstate.daif & 15) << 6;
        self.pan_bit = u64::from(cpu.pan) << 22;
    }

    #[cfg(test)]
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        cpu: &CpuState,
        budget: u64,
        fast: &[Entry],
        ram: *mut u8,
        irq_pending: *const u32,
        monitor: *const fyrun_arm64::atomic::ExclusiveMonitor,
        tlbi_epoch_ptr: *const u64,
        tlbi_seen: u64,
        policy: PauthPolicy,
        pauth_fn: *const (),
        neon_fn: *const (),
        ibtc: &[IbtcEntry; IBTC_LEN],
    ) -> Self {
        static TEST_LAYOUTS: std::sync::OnceLock<[fyrun_arm64::native::PauthLayout; 4]> =
            std::sync::OnceLock::new();
        let layouts = TEST_LAYOUTS.get_or_init(|| pauth_layouts_for_tcr(0));
        let mut ctx = Self::empty();
        (ctx.budget_remaining, ctx.pc, ctx.sp) = (budget, cpu.pc, cpu.sp());
        ctx.nzcv = std::array::from_fn(|i| (cpu.pstate.nzcv >> i) & 1);
        ctx.fast_el0 = fast.as_ptr();
        (ctx.fast, ctx.ram, ctx.x, ctx.v) = (fast.as_ptr(), ram, cpu.x, cpu.v);
        (
            ctx.irq_pending,
            ctx.monitor,
            ctx.tlbi_epoch_ptr,
            ctx.tlbi_seen,
        ) = (irq_pending, monitor, tlbi_epoch_ptr, tlbi_seen);
        ctx.irq_enabled = irq_mask(cpu.pstate.daif);
        ctx.fp_enabled = u32::from(fp_enabled(cpu));
        (ctx.pauth_policy, ctx.fpsr, ctx.fpcr) = (policy, cpu.fpsr, cpu.fpcr);
        (ctx.pauth_layouts, ctx.pauth_fn, ctx.neon_fn, ctx.ibtc) =
            (layouts as *const _, pauth_fn, neon_fn, ibtc.as_ptr());
        ctx.keys = [cpu.keys.ia, cpu.keys.ib, cpu.keys.da, cpu.keys.db];
        ctx.key_ga = cpu.keys.ga;
        ctx.load_sys(cpu);
        ctx
    }
    // No other CPU can publish reservations during a UP entry. Helpers
    // refresh this snapshot before returning to generated stores.
    pub fn refresh_reservations(&mut self, monitor: &fyrun_arm64::atomic::ExclusiveMonitor) {
        if !self.smp {
            self.excl_active = monitor
                .active_flag()
                .load(std::sync::atomic::Ordering::SeqCst);
        }
    }

    #[inline]
    pub(super) fn commit_sp(&self, cpu: &mut CpuState) {
        // The pinned SP is authoritative for the active bank, including EL0.
        cpu.sp_el0 = self.sp_el0;
        cpu.sp_el1 = self.sp_el1;
        cpu.pstate.spsel = self.spsel != 0;
        cpu.put(31, true, self.sp);
    }

    #[inline]
    pub fn pauth_keys(&self) -> fyrun_arm64::PauthKeys {
        let [ia, ib, da, db] = self.keys;
        fyrun_arm64::PauthKeys {
            ia,
            ib,
            da,
            db,
            ga: self.key_ga,
        }
    }

    #[inline]
    pub fn commit_no_v(&self, cpu: &mut CpuState) {
        if self.keys_dirty {
            cpu.keys = self.pauth_keys();
        }
        cpu.x = self.x;
        cpu.fpsr = self.fpsr;
        cpu.sys.tpidr_el0 = self.tpidr_el0;
        cpu.sys.tpidrro_el0 = self.tpidrro_el0;
        cpu.sys.tpidr_el1 = self.tpidr_el1;
        cpu.sys.cntfrq_el0 = self.cntfrq_el0;
        cpu.sys.spsr_el1 = self.spsr_el1;
        cpu.sys.elr_el1 = self.elr_el1;
        cpu.sys.esr_el1 = self.esr_el1;
        cpu.sys.far_el1 = self.far_el1;
        self.commit_sp(cpu);
        cpu.pstate.daif = (self.daif_bits >> 6) as u8 & 15;
        cpu.pstate.nzcv = self.nzcv.iter().rev().fold(0, |n, b| (n << 1) | b);
        cpu.pc = self.pc;
    }
}

impl Encoder {
    pub(super) fn get(&mut self, d: Reg, r: u8, sp: bool) {
        if r != 31 {
            let src = self.allocate(r, false);
            self.mov(d, src, true);
        } else if !sp {
            self.imm(d, 0);
        } else {
            self.mov(d, SP_REG, true);
        }
    }
    pub(super) fn put(&mut self, r: u8, sp: bool, s: Reg) {
        if r != 31 {
            let dst = self.allocate(r, true);
            self.mov(dst, s, true);
        } else if sp {
            self.sp_aligned_16 = false;
            self.mov(SP_REG, s, true);
        }
    }
    pub(super) fn set_pc(&mut self, pc: u64) {
        // MOV r/m64,imm32 sign-extends. Use the full constant otherwise.
        if pc as i32 as u64 == pc {
            self.mem(true, &[0xc7], 0, CTX, PC, false);
            self.bytes.extend((pc as i32).to_le_bytes());
        } else {
            self.imm(Ax, pc);
            self.store(CTX, PC, Ax, 8);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    #[test]
    fn ibtc_fibonacci_hash_fits_cross_and_same_page_calls_without_eviction() {
        for base in [0x1_0000u64, 0x4000_0000, 0xffff_8000_0000_0000] {
            let mut cross = [0usize; IBTC_SETS];
            for i in 0..256u64 {
                let page = base.wrapping_add(i * 4096);
                cross[ibtc_set(page)] += 1;
                cross[ibtc_set(page + 12)] += 1;
            }
            assert!(cross.iter().all(|&count| count <= IBTC_WAYS));

            let mut same = HashSet::with_capacity(512);
            for i in 0..512u64 {
                assert!(same.insert(ibtc_set(base.wrapping_add(i * 4))));
            }
            assert_eq!(same.len(), 512);
        }
        let empty = IbtcEntry::default();
        assert_eq!((empty.pc, empty.target), (u64::MAX, 0));
    }
}
