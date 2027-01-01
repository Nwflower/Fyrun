use super::abi::{IbtcContext, JitContext, ZERO_EPOCH_FLAG, ZERO_IRQ_FLAG, fp_enabled};
use super::cache::{Cache, EntryPoint};
use super::ram::{Ram, RamExt};
use super::tlb::banks::FastTlbBanks;
use fyrun_arm64::{CpuState, PauthPolicy};
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, AtomicU64};

// SAFETY: `JitContext` is exclusively owned by a single `Tier1JitEngine` (`!Sync`). Outside an
// active synchronous `trampoline::enter` call, no raw pointer field is ever dereferenced, all
// transient raw pointers are refreshed before native entry,
// function pointers target `'static` `extern "C"` items, and all owned fields (`timer`, errors,
// register snapshots) are `Send`.
unsafe impl Send for JitContext {}

/// Reference TSC ticks during engine runs, excluding SMP parking.
pub(super) fn host_ticks() -> u64 {
    // SAFETY: RDTSC reads the user-mode x86-64 time stamp counter only.
    unsafe { core::arch::x86_64::_rdtsc() }
}

pub(super) struct Return {
    pub error: Option<fyrun_types::VmmError>,
    pub retired: u64,
    pub steps: u64,
    pub slow: Option<u32>,
}

pub(super) struct TrampolineArgs<'a> {
    pub timer: Option<Arc<dyn fyrun_arm64::CounterSource>>,
    pub stats: &'a mut fyrun_arm64::ExecutionStats,
    pub soft: Option<&'a fyrun_arm64::native::SoftTlb>,
    pub traced: bool,
    pub core_regs: bool,
    pub budget: u64,
    pub vcpu: u16,
    pub fast: &'a mut FastTlbBanks,
    pub smp: bool,
    pub excl_active: u32,
    pub ram: Ram<'a>,
    pub irq_pending: &'a Option<Arc<AtomicU32>>,
    pub isr_pending: &'a Option<Arc<AtomicU32>>,
    pub monitor: &'a fyrun_arm64::atomic::ExclusiveMonitor,
    pub tlbi_epoch: Option<(&'a AtomicU64, u64)>,
    pub policy: PauthPolicy,
    pub context: IbtcContext,
    pub pauth_layouts: &'a [fyrun_arm64::native::PauthLayout; 4],
}

impl TrampolineArgs<'_> {
    fn prepare(&mut self, ctx: &mut JitContext, cpu: &mut CpuState, sync_v: bool) {
        let irq = self.irq_pending.as_deref().unwrap_or(&ZERO_IRQ_FLAG);
        let isr = self.isr_pending.as_deref().unwrap_or(&ZERO_IRQ_FLAG);
        let (tlbi_ptr, tlbi_seen) = self.tlbi_epoch.unwrap_or((&ZERO_EPOCH_FLAG, 0));
        ctx.budget_remaining = self.budget;
        ctx.retired_base = self.stats.retired.wrapping_add(self.budget);
        ctx.pc = cpu.pc;
        ctx.nzcv = std::array::from_fn(|i| (cpu.pstate.nzcv >> i) & 1);
        ctx.staged_nzcv = [0; 4];
        ctx.fast_traps = std::ptr::null_mut();
        ctx.ram = self
            .ram
            .pointer()
            .wrapping_sub(self.ram.window().base as usize);
        ctx.slow = 0;
        ctx.exit_edge = 0;
        ctx.x = cpu.x;
        ctx.sp = cpu.sp();
        ctx.irq_pending = irq.as_ptr();
        ctx.isr_pending = isr.as_ptr();
        ctx.excl_lines = self.monitor.reserved_lines_ptr().cast();
        ctx.vcpu = usize::from(self.vcpu);
        ctx.residents = self.monitor.resident_ptr(ctx.vcpu);
        ctx.monitor = self.monitor as *const _;
        ctx.exclusive_error = None;
        ctx.tlbi_epoch_ptr = tlbi_ptr.as_ptr();
        ctx.tlbi_seen = tlbi_seen;
        // Match the platform level mask: IRQ in bit 0, FIQ in bit 1.
        ctx.irq_enabled = super::abi::irq_mask(cpu.pstate.daif);
        ctx.fp_enabled = u32::from(fp_enabled(cpu));
        ctx.excl_active = if self.smp { 0 } else { self.excl_active };
        ctx.smp = self.smp;
        ctx.pauth_policy = self.policy;
        ctx.fpsr = cpu.fpsr;
        ctx.fpcr = cpu.fpcr;
        ctx.pauth_layouts = self.pauth_layouts as *const _;
        ctx.crypto_cpu = cpu;
        ctx.keys = [cpu.keys.ia, cpu.keys.ib, cpu.keys.da, cpu.keys.db];
        ctx.key_ga = cpu.keys.ga;
        ctx.keys_dirty = false;
        if sync_v {
            ctx.v = cpu.v;
        }
        ctx.load_sys(cpu);
        ctx.timer = self.timer.take();
        ctx.sys_failed = 0;
        ctx.sys_error = None;
    }
}

pub(super) fn enter(
    cache: &Cache,
    entry: EntryPoint,
    ctx: &mut JitContext,
    v_in_jit: &mut bool,
    cpu: &mut CpuState,
    qarma: &mut fyrun_arm64::pauth_fast::Qarma5Cache,
    mut args: TrampolineArgs<'_>,
) -> Return {
    let initial_budget = args.budget;
    args.prepare(ctx, cpu, !*v_in_jit);
    *v_in_jit = true;
    ctx.qarma = qarma;
    let before = args.stats.exceptions;
    let guarded = args.smp && !args.context.mode.lockfree_smp_store;
    let fast_ptr = std::ptr::from_mut(args.fast);
    let mut traps = super::fast_traps::FastTrapState::new(&mut args, fast_ptr);
    // FastTrapState::new rejects guarded SMP. A trap must leave RX before
    // changing banks or context, so the single guarded table stays bound.
    debug_assert!(!guarded || traps.is_none());
    // SAFETY: use one provenance for RX reads and synchronous bank switches.
    ctx.bind_bank(unsafe { &*fast_ptr }, guarded);
    ctx.entry = cache.arena.rx_ptr().wrapping_add(entry.body);
    let guard = super::abi::TrapGuard(ctx);
    if let Some(state) = &mut traps {
        guard.0.fast_traps = std::ptr::from_mut(state).cast();
    }
    let rx = cache.arena.rx_ptr().wrapping_add(cache.shared_enter);
    // SAFETY: the caller's private borrow or shared read guard excludes patch/reset
    // through return. The cache publishes complete compiler-produced C leaves,
    // in-generation rel32 edges and same-context IBTC entries. Code uses volatile GPRs, saved RBX/RBP,
    // RSI/RDI and R12..R15, and XMM0..15, preserves RSP and all ABI nonvolatile
    // registers, touches only fixed repr(C) context fields and checked RAM inside
    // this live slice or region lease. Structure MOVQ/MOVDQU allow unaligned
    // operands after verifying page containment (and single-line containment
    // for SMP stores) and the guest element alignment rule. Helper calls align RSP to 16 bytes with Win64 32-byte shadow space and
    // receive the live exclusive JitContext pointer. All shared flag pointers
    // reference live Arc-owned atomics or static ZERO_* sentinels and are read
    // only with aligned loads. `monitor` borrows a live ExclusiveMonitor pinning
    // 64 aligned gate words for locked exchange and release stores through return.
    // Exclusive and guarded LSE helpers use that same monitor and the PA-biased
    // RAM pointer above. Both report monitor errors through exclusive_error.
    unsafe {
        let native: unsafe extern "C" fn(*mut JitContext) = std::mem::transmute(rx);
        native(guard.0);
    }
    drop(guard);
    let mut result = finish_persistent(ctx, initial_budget, cpu);
    result.retired -= args.stats.exceptions.wrapping_sub(before);
    result
}

fn finish_persistent(ctx: &mut JitContext, initial_budget: u64, cpu: &mut CpuState) -> Return {
    ctx.commit_no_v(cpu);
    ctx.timer = None;
    Return {
        error: ctx.exclusive_error.take().or_else(|| ctx.sys_error.take()),
        steps: initial_budget - ctx.budget_remaining,
        retired: initial_budget - ctx.budget_remaining,
        slow: ctx.slow.checked_sub(1).map(|w| w as u32),
    }
}

/// Probe native register preservation independently of compiler register
/// assignment. RSI/RDI are caller-saved on SysV, where RDI carries the context.
pub(super) fn enter_and_verify_xmm(
    cache: &Cache,
    entry: EntryPoint,
    ctx: &mut JitContext,
    cpu: &mut CpuState,
    mut args: TrampolineArgs<'_>,
) -> (Return, bool) {
    let initial_budget = args.budget;
    args.prepare(ctx, cpu, true);
    ctx.bind_bank(args.fast, args.smp && !args.context.mode.lockfree_smp_store);
    ctx.qarma = std::ptr::null_mut();
    ctx.entry = cache.arena.rx_ptr().wrapping_add(entry.body);
    let rx = cache.arena.rx_ptr().wrapping_add(cache.shared_enter);
    let sentinels: [[u8; 16]; 10] = core::array::from_fn(|i| {
        let lo = 0x1111_2222_3333_4400u64 ^ (i as u64).wrapping_mul(0x9e37_79b9_7f4a_7c15);
        let hi = 0xaa55_cc33_ee77_0011u64 ^ (i as u64).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        (u128::from(lo) | (u128::from(hi) << 64)).to_le_bytes()
    });
    let mut saved = [[0u8; 16]; 10];
    let mut after = [[0u8; 16]; 10];
    let ctx_ptr: *mut JitContext = ctx as *mut JitContext;
    let mut gprs = [0u64; 8];
    let expected = std::array::from_fn::<_, 8, _>(|i| 0x3141_5926_5358_9700u64 + i as u64);
    // SAFETY: Single self-contained inline-asm wrapper saves and restores all caller
    // GPR sentinels (including the frame pointer) and all probed
    // `XMM6..XMM15` registers around the generated RX entry call with 16-byte stack
    // alignment and 32-byte Win64 shadow space. The caller's private borrow or
    // shared read guard pins `rx` and the leaf. `ctx_ptr` is exclusive and live.
    unsafe {
        core::arch::asm!(
            "movdqu [r8 + 0x00], xmm6",
            "movdqu [r8 + 0x10], xmm7",
            "movdqu [r8 + 0x20], xmm8",
            "movdqu [r8 + 0x30], xmm9",
            "movdqu [r8 + 0x40], xmm10",
            "movdqu [r8 + 0x50], xmm11",
            "movdqu [r8 + 0x60], xmm12",
            "movdqu [r8 + 0x70], xmm13",
            "movdqu [r8 + 0x80], xmm14",
            "movdqu [r8 + 0x90], xmm15",
            "movdqu xmm6,  [r9 + 0x00]",
            "movdqu xmm7,  [r9 + 0x10]",
            "movdqu xmm8,  [r9 + 0x20]",
            "movdqu xmm9,  [r9 + 0x30]",
            "movdqu xmm10, [r9 + 0x40]",
            "movdqu xmm11, [r9 + 0x50]",
            "movdqu xmm12, [r9 + 0x60]",
            "movdqu xmm13, [r9 + 0x70]",
            "movdqu xmm14, [r9 + 0x80]",
            "movdqu xmm15, [r9 + 0x90]",
            "push rbx",
            "push rbp",
            "push r12",
            "push r13",
            "push r14",
            "push r15",
            "push rsi",
            "push rdi",
            "sub rsp, 64",
            "mov [rsp + 32], r10",
            "mov [rsp + 40], r8",
            "mov [rsp + 48], rdx",
            "mov rbx, [rax + 0]",
            "mov rbp, [rax + 8]",
            "mov r12, [rax + 16]",
            "mov r13, [rax + 24]",
            "mov r14, [rax + 32]",
            "mov r15, [rax + 40]",
            "mov rsi, [rax + 48]",
            "mov rdi, [rax + 56]",
            ".if {sysv}",
            "mov rdi, rcx",
            ".endif",
            "call r11",
            "mov rax, [rsp + 48]",
            "mov [rax + 0], rbx",
            "mov [rax + 8], rbp",
            "mov [rax + 16], r12",
            "mov [rax + 24], r13",
            "mov [rax + 32], r14",
            "mov [rax + 40], r15",
            "mov [rax + 48], rsi",
            "mov [rax + 56], rdi",
            "mov rax, [rsp + 32]",
            "mov rdx, [rsp + 40]",
            "add rsp, 64",
            "pop rdi",
            "pop rsi",
            "pop r15",
            "pop r14",
            "pop r13",
            "pop r12",
            "pop rbp",
            "pop rbx",
            "movdqu [rax + 0x00], xmm6",
            "movdqu [rax + 0x10], xmm7",
            "movdqu [rax + 0x20], xmm8",
            "movdqu [rax + 0x30], xmm9",
            "movdqu [rax + 0x40], xmm10",
            "movdqu [rax + 0x50], xmm11",
            "movdqu [rax + 0x60], xmm12",
            "movdqu [rax + 0x70], xmm13",
            "movdqu [rax + 0x80], xmm14",
            "movdqu [rax + 0x90], xmm15",
            "movdqu xmm6,  [rdx + 0x00]",
            "movdqu xmm7,  [rdx + 0x10]",
            "movdqu xmm8,  [rdx + 0x20]",
            "movdqu xmm9,  [rdx + 0x30]",
            "movdqu xmm10, [rdx + 0x40]",
            "movdqu xmm11, [rdx + 0x50]",
            "movdqu xmm12, [rdx + 0x60]",
            "movdqu xmm13, [rdx + 0x70]",
            "movdqu xmm14, [rdx + 0x80]",
            "movdqu xmm15, [rdx + 0x90]",
            sysv = const (!cfg!(windows)) as usize,
            in("r8") saved.as_mut_ptr(),
            in("r9") sentinels.as_ptr(),
            in("r10") after.as_mut_ptr(),
            in("r11") rx,
            in("rcx") ctx_ptr,
            in("rdx") gprs.as_mut_ptr(),
            in("rax") expected.as_ptr(),
            clobber_abi("C"),
        );
    }
    let ret = finish_persistent(ctx, initial_budget, cpu);
    cpu.v = ctx.v;
    (
        ret,
        (!cfg!(windows) || after == sentinels)
            && gprs[..6] == expected[..6]
            && (!cfg!(windows) || gprs[6..] == expected[6..]),
    )
}

#[cfg(test)]
mod tests {
    use crate::Tier1JitEngine;
    use fyrun_arm64::{Interpreter, TranslationMode};
    use fyrun_machine_arm64::platform::RAM_BASE;
    use fyrun_machine_arm64::{Arm64Machine, Arm64MachineConfig};
    use fyrun_types::{Gpa, GuestMemory, VmmError};

    fn write_words(m: &Arm64Machine, pa: u64, words: &[u32]) -> Result<(), VmmError> {
        let bytes: Vec<u8> = words.iter().flat_map(|w| w.to_le_bytes()).collect();
        m.memory().write_gpa(Gpa(pa), &bytes)
    }

    /// Regression 3: Lazy `v[0..32]` sync soundness across native NEON, non-FP slow step (`SVC`),
    /// FP slow step (`FRINTN`), and BOTH `Ok` and `Err` exits from `run()`.
    #[test]
    fn lazy_v_sync_soundness_across_slow_steps_ok_and_err_exit() -> Result<(), VmmError> {
        let m = Arm64Machine::new(Arm64MachineConfig::new(RAM_BASE, 4 << 20))?;
        let pc = m.initial_cpu_state().pc;
        let vec_base = RAM_BASE + 0x2_0000;
        // Native NEON ADD V0.4S,V1.4S,V2.4S -> SVC #0 (non-FP slow) -> FRINTN D3,D4 (FP slow)
        // -> Native NEON ADD V5.4S,V0.4S,V3.4S
        write_words(
            &m,
            pc,
            &[0x4ea2_8420, 0xd400_0001, 0x1e64_4083, 0x4ea3_8405],
        )?;
        write_words(&m, vec_base + 0x200, &[0x9100_0400, 0xd69f_03e0])?; // ADD X0,#1; ERET
        let mut s = m.initial_cpu_state();
        s.sys.cpacr_el1 = 3 << 20;
        s.sys.vbar_el1 = vec_base;
        s.v[1] = 0x0000_0003_0000_0002_0000_0001_0000_0005;
        s.v[2] = 0x0000_0004_0000_0005_0000_0006_0000_0007;
        s.v[4] = 2.5f64.to_bits() as u128;
        let cfg = m.config().exec_config;
        let mut jit = Tier1JitEngine::new(cfg, m.vcpu_platform(0)?, 0)?;
        let mut vm = Interpreter::new(cfg, TranslationMode::SoftTlb, m.vcpu_platform(0)?, 0)?;
        jit.replace_state(s.clone())?;
        vm.replace_state(s.clone())?;
        for step in [1, 1, 2, 1, 1] {
            assert_eq!(jit.run(step)?, vm.run(step)?);
            assert_eq!(jit.state(), vm.state());
        }
        assert_eq!(jit.state().v[3], 2.0f64.to_bits() as u128);
        assert_eq!(jit.state().v[0], s.v[1] + s.v[2]);

        // Error exit path: native NEON modifies V0, then MRS CNTPCT fails on invalid vcpu=1.
        // RAII VSyncGuard MUST flush `jit_ctx.v -> cpu.v` on `?` error return!
        write_words(&m, pc, &[0x4ea2_8420, 0xd53b_e021])?;
        let mut bad_jit = Tier1JitEngine::new(cfg, m.vcpu_platform(0)?, 1)?;
        bad_jit.replace_state(s.clone())?;
        assert!(bad_jit.run(2).is_err());
        assert_eq!(bad_jit.state().v[0], s.v[1] + s.v[2]);
        Ok(())
    }

    #[test]
    fn lockfree_ibtc_preserved_across_transient_peer_reservation() -> Result<(), VmmError> {
        let m = Arm64Machine::new(Arm64MachineConfig::new(RAM_BASE, 4 << 20).with_vcpus(2))?;
        let mut cpu = m.initial_cpu_state();
        let pc = cpu.pc;
        let callee = pc + 0x8000;
        let data = pc + 0x1_0000;
        // BLR X9; B -4. The callee must invalidate even a same-value reservation.
        write_words(&m, pc, &[0xd63f_0120, 0x17ff_ffff])?;
        write_words(&m, callee, &[0xf900_0020, 0xd65f_03c0])?; // STR X0,[X1]; RET
        (cpu.x[0], cpu.x[1], cpu.x[9]) = (42, data, callee);
        let mut jit = Tier1JitEngine::new(m.config().exec_config, m.vcpu_platform(0)?, 0)?;
        jit.enable_telemetry();
        jit.replace_state(cpu)?;
        assert_eq!(jit.run(80)?.retired, 80);
        let slot = crate::abi::ibtc_slot(callee);
        let lockfree = jit.fast.active_ibtc()[slot].target;
        assert!(jit.fast.active_ibtc_matches(callee, lockfree));
        assert_ne!(lockfree, 0);
        assert!(!jit.fast.guarded_ibtc_matches(callee, lockfree));

        m.monitor()
            .record_with::<VmmError>(1, data, 8, || Ok(42))??;
        let before = jit.stats();
        assert_eq!(jit.run(4)?.retired, 4);
        assert!(jit.stats().smp_guarded_entries >= before.smp_guarded_entries + 2);
        assert_eq!(m.monitor().excl_reservations(), 0);
        let guarded = jit.fast.guarded_ibtc()[slot].target;
        assert!(jit.fast.guarded_ibtc_matches(callee, guarded));
        assert_ne!(guarded, 0);
        assert_ne!(guarded, lockfree);
        assert!(jit.fast.active_ibtc_matches(callee, lockfree));

        // Keep the guarded store fast by reserving an unrelated line. Warm the
        // return path too, then require all 300 blocks in one native entry.
        m.monitor()
            .record_with::<VmmError>(1, data + 128, 8, || Ok(0))??;
        assert_eq!(jit.run(40)?.retired, 40);
        for guarded in [true, false] {
            if !guarded {
                m.monitor().clear_vcpu(1)?;
            }
            let before = jit.stats();
            assert_eq!(jit.run(400)?.retired, 400);
            assert_eq!(jit.state().pc, pc);
            assert_eq!(jit.stats().native_entries - before.native_entries, 1);
            assert_eq!(
                jit.stats().smp_guarded_entries - before.smp_guarded_entries,
                u64::from(guarded)
            );
            assert_eq!(
                jit.stats().chained_transitions - before.chained_transitions,
                299
            );
            assert_eq!(jit.stats().compiled_blocks, before.compiled_blocks);
            assert_eq!(jit.stats().slow_steps, before.slow_steps);
            assert!(jit.fast.active_ibtc_matches(callee, lockfree));
        }
        Ok(())
    }

    /// R1-01: Single `run()` call where guest code is modified during slow-path `Platform::read()`
    /// fetch from (a) non-vector `MRS MIDR_EL1` to vector `FRINTN D0, D0` after native NEON modified
    /// `V0`, AND (b) `TLBI VAE1, X11` to `TLBI VAE1, X12` after remapping `VA 0x4000`.
    #[test]
    fn slow_path_fetch_swap_zero_toctou_for_v_sync_and_tlbi() -> Result<(), VmmError> {
        use crate::{JitPlatform, Ram};
        use fyrun_arm64::Platform;
        use fyrun_types::BusAccessResult;

        struct FetchSwapPlat<P> {
            inner: P,
            vec_pa: u64,
            tlbi_pa: u64,
            pte_pa: u64,
            new_pte: u64,
        }
        impl<P: Platform> Platform for FetchSwapPlat<P> {
            fn read(&mut self, gpa: Gpa, bytes: &mut [u8]) -> Result<BusAccessResult, VmmError> {
                if bytes.len() == 4 && gpa.0 == self.vec_pa {
                    bytes.copy_from_slice(&0x1e64_4000u32.to_le_bytes()); // FRINTN D0, D0
                    return Ok(BusAccessResult::Handled);
                }
                if bytes.len() == 4 && gpa.0 == self.tlbi_pa {
                    self.inner
                        .write(Gpa(self.pte_pa), &self.new_pte.to_le_bytes())?;
                    bytes.copy_from_slice(&0xd508_872cu32.to_le_bytes()); // TLBI VAE1, X12
                    return Ok(BusAccessResult::Handled);
                }
                self.inner.read(gpa, bytes)
            }
            fn write(&mut self, gpa: Gpa, bytes: &[u8]) -> Result<BusAccessResult, VmmError> {
                self.inner.write(gpa, bytes)
            }
            fn is_ram_pa(&self, pa: Gpa, len: usize) -> bool {
                self.inner.is_ram_pa(pa, len)
            }
        }
        impl<P: JitPlatform> JitPlatform for FetchSwapPlat<P> {
            fn ram(&self) -> Option<Ram<'_>> {
                self.inner.ram()
            }
        }

        let m = Arm64Machine::new(Arm64MachineConfig::new(RAM_BASE, 4 << 20))?;
        let (base, step) = (RAM_BASE + 0x4_0000, 0x1000u64);
        let pa = |n: u64| base + n * step;
        let put = |p: u64, v: u64| m.memory().write_gpa(Gpa(p), &v.to_le_bytes());
        put(pa(0), pa(1) | 3)?;
        put(pa(1), pa(2) | 3)?;
        put(pa(2), pa(3) | 0x703)?; // VA 0x0000 -> code at pa(3)
        put(pa(2) + 32, pa(4) | 0xf03)?; // VA 0x4000 -> pa(4) (remapped to pa(5) during fetch!)
        put(pa(4), 0x1111)?;
        put(pa(5), 0x2222)?;
        // RAM holds non-vector MRS MIDR_EL1 at +4 and TLBI VAE1, X11 (VA 0x5000) at +16.
        write_words(
            &m,
            pa(3),
            &[
                0x4ea2_8420, // ADD V0.4S, V1.4S, V2.4S  (native NEON: V0 = 2.5f64)
                0xd538_0008, // MRS X8, MIDR_EL1 (swapped on slow fetch -> FRINTN D0, D0)
                0x4ea3_8405, // ADD V5.4S, V0.4S, V3.4S  (native NEON: V5 = V0 = 2.0f64)
                0xf940_0145, // LDR X5, [X10]            (warms FastTlb for VA 0x4000 = 0x1111)
                0xd508_872b, // TLBI VAE1, X11 (swapped on slow fetch -> TLBI VAE1, X12!)
                0xf940_0146, // LDR X6, [X10]            (must see remapped 0x2222!)
            ],
        )?;
        let mut s = fyrun_arm64::CpuState {
            pc: 0,
            ..Default::default()
        };
        s.sys.sctlr_el1 = 1;
        s.sys.tcr_el1 = (2 << 32) | (2 << 30) | (25 << 16) | 25;
        s.sys.mair_el1 = 0xff;
        s.sys.ttbr0_el1 = (1 << 48) | pa(0);
        s.sys.cpacr_el1 = 3 << 20;
        s.v[1] = 2.5f64.to_bits() as u128;
        (s.x[10], s.x[11], s.x[12]) = (
            0x4000,
            (1 << 48) | (0x5000 >> 12),
            (1 << 48) | (0x4000 >> 12),
        );
        let plat = FetchSwapPlat {
            inner: m.vcpu_platform(0)?,
            vec_pa: pa(3) + 4,
            tlbi_pa: pa(3) + 16,
            pte_pa: pa(2) + 32,
            new_pte: pa(5) | 0xf03,
        };
        let mut jit = Tier1JitEngine::new(m.config().exec_config, plat, 0)?;
        jit.replace_state(s)?;
        assert_eq!(jit.run(6)?.retired, 6);
        assert_eq!(jit.state().v[0], 2.0f64.to_bits() as u128);
        assert_eq!(jit.state().v[5], 2.0f64.to_bits() as u128);
        assert_eq!((jit.state().x[5], jit.state().x[6]), (0x1111, 0x2222));
        Ok(())
    }
}
