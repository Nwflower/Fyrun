#![cfg(all(target_arch = "x86_64", any(windows, target_os = "linux")))]

use crate::common::*;
use fyrun_arm64::atomic::ExclusiveMonitor;
use fyrun_arm64::{ExitReason, HvcOutcome, Invalidate, Platform, default_macos_config};
use fyrun_jit::{JitPlatform, Ram, Tier1JitEngine};
use fyrun_machine_arm64::platform::machine::Arm64VcpuPlatform;
use fyrun_machine_arm64::smp::TlbiBroadcast;
use fyrun_machine_arm64::{Arm64SmpRunner, SmpEngineKind};
use fyrun_types::{BusAccessResult, Gpa, GuestMemory, VmmError};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

const SEC_ENTRY_PA: u64 = RAM_BASE + 0x4000;

struct RacingPlatform {
    inner: Arm64VcpuPlatform,
    pending: std::cell::Cell<bool>,
    variant: Invalidate,
    operand: u64,
}

impl Platform for RacingPlatform {
    fn read(&mut self, gpa: Gpa, bytes: &mut [u8]) -> Result<BusAccessResult, VmmError> {
        self.inner.read(gpa, bytes)
    }
    fn write(&mut self, gpa: Gpa, bytes: &[u8]) -> Result<BusAccessResult, VmmError> {
        self.inner.write(gpa, bytes)
    }
    fn hvc(&mut self, v: u16, imm: u16, regs: &mut [u64; 31]) -> Result<HvcOutcome, VmmError> {
        self.inner.hvc(v, imm, regs)
    }
    fn is_ram_pa(&self, pa: Gpa, len: usize) -> bool {
        self.inner.is_ram_pa(pa, len)
    }
    fn is_smp(&self) -> bool {
        self.inner.is_smp()
    }
    fn read_ram_scalar(&mut self, pa: Gpa, bytes: &mut [u8]) -> Result<bool, VmmError> {
        self.inner.read_ram_scalar(pa, bytes)
    }
    fn write_ram_scalar(&mut self, pa: Gpa, bytes: &[u8]) -> Result<bool, VmmError> {
        self.inner.write_ram_scalar(pa, bytes)
    }
    fn exclusive_monitor(&self) -> Option<&Arc<ExclusiveMonitor>> {
        self.inner.exclusive_monitor()
    }
    fn tlbi_sync(&self) -> Option<&Arc<TlbiBroadcast>> {
        self.inner.tlbi_sync()
    }
}

impl JitPlatform for RacingPlatform {
    fn ram(&self) -> Option<Ram<'_>> {
        // On a warm dispatch, the RAM lease follows PC translation and precedes RX.
        // Publish exactly once while the dispatcher still holds its old epoch.
        let ram = self.inner.ram()?;
        if self.pending.replace(false) {
            self.inner
                .tlbi_sync()
                .unwrap()
                .broadcast_tlbi(self.variant, self.operand);
        }
        Some(ram)
    }
}

#[test]
fn post_fetch_tlbi_rejects_stale_mapping_before_native_entry() {
    let variants = [
        Invalidate::All,
        Invalidate::Va,
        Invalidate::Asid,
        Invalidate::AllAsidsVa,
    ];
    let (l2_pa, l3_pa) = (DATA_PA + 0x4000, DATA_PA + 0x8000);
    let (pa_a, pa_b) = (DATA_PA + 0x1_0000, DATA_PA + 0x1_4000);
    let test_va = RAM_BASE + 0x40_0000;
    for (idx, variant) in variants.iter().copied().enumerate() {
        let machine = build_machine(TEST_RAM_MIB, 2);
        let ng = if idx == 2 { 1u64 << 11 } else { 0 };
        let asid = if idx == 2 { 7u64 << 48 } else { 0 };
        let put = |addr: u64, v: u64| {
            machine
                .memory()
                .write_gpa(Gpa(addr), &v.to_le_bytes())
                .unwrap();
        };
        put(l2_pa + 128 * 8, l3_pa | 3);
        for i in 0..1024u64 {
            put(l3_pa + i * 8, (RAM_BASE + i * 0x4000) | 0x703);
        }
        put(l3_pa + 0x100 * 8, pa_a | 0x703 | ng);
        put(pa_a, 0x1111_0000 + idx as u64);
        put(pa_b, 0x9999_0000 + idx as u64);
        write_words(machine.memory(), ENTRY_PA, &[0xf940_0140, 0x17ff_ffff]);
        let plat = RacingPlatform {
            inner: machine.vcpu_platform(0).unwrap(),
            pending: std::cell::Cell::new(false),
            variant,
            operand: if idx == 2 { asid } else { test_va >> 12 },
        };
        let mut s = machine.initial_cpu_state();
        s.x[10] = test_va;
        s.sys.mair_el1 = 0xff;
        s.sys.tcr_el1 = (2u64 << 32) | (1 << 30) | (28 << 16) | (2 << 14) | (3 << 12) | 28;
        s.sys.ttbr0_el1 = l2_pa | asid;
        s.sys.sctlr_el1 = 0x1005;
        let mut jit = Tier1JitEngine::with_arena(default_macos_config(), plat, 0, 65536).unwrap();
        jit.replace_state(s).unwrap();
        assert_eq!(jit.run(4).unwrap().retired, 4);
        assert_eq!(jit.state().x[0], 0x1111_0000 + idx as u64);
        let hits_before = jit.stats().fast_hits;
        put(l3_pa + 0x100 * 8, pa_b | 0x703 | ng);
        assert!(hits_before > 0);
        jit.platform().pending.set(true);
        assert_eq!(jit.run(2).unwrap().retired, 2);
        assert!(!jit.platform().pending.get(), "broadcast was not delivered");
        assert_eq!(
            jit.state().x[0],
            0x9999_0000 + idx as u64,
            "stale translation served for {variant:?}"
        );
        assert_eq!(
            jit.stats().fast_hits,
            hits_before,
            "stale fast hit served for {variant:?}"
        );
        // Refill and reuse the replacement mapping without another TLBI.
        assert_eq!(jit.run(6).unwrap().retired, 6);
        assert_eq!(jit.state().x[0], 0x9999_0000 + idx as u64);
        assert!(jit.stats().fast_hits > hits_before);
    }
}

#[test]
fn r2_05_concurrent_code_patch_zero_torn_fetches() {
    let machine = build_machine(TEST_RAM_MIB, 2);
    let patch_pa = RAM_BASE + 0x5000;
    let (stop_pa, torn_pa) = (RESULT_PA, RESULT_PA + 8);
    let w0 = 0xd280_0000u32; // movz x0, #0x0000
    let w1 = 0xd29f_ffe0u32; // movz x0, #0xffff
    write_words(machine.memory(), patch_pa, &[w0, 0xd65f_03c0]);

    let mut sec = Asm::new();
    sec.mov_imm(10, patch_pa);
    sec.mov_imm32(11, w0);
    sec.mov_imm32(12, w1);
    sec.mov_imm(13, stop_pa);
    sec.label("patch");
    sec.str32(12, 10, 0);
    sec.emit(0xd50b_752a); // ic ivau, x10
    sec.str32(11, 10, 0);
    sec.emit(0xd50b_752a); // ic ivau, x10
    sec.ldr64(14, 13, 0);
    sec.cbz(14, "patch", true);
    sec.mov_imm(0, 0x8400_0002);
    sec.hvc(0);
    sec.label("sh");
    sec.b("sh");

    let mut bsp = Asm::new();
    bsp.mov_imm(0, 0xC400_0003);
    bsp.mov_imm(1, 1);
    bsp.mov_imm(2, SEC_ENTRY_PA);
    bsp.mov_imm(3, 0);
    bsp.hvc(0);
    bsp.mov_imm(10, patch_pa);
    bsp.mov_imm(11, 5_000);
    bsp.mov_imm(12, 0xffff);
    bsp.label("call_loop");
    bsp.emit(0xd63f_0140); // blr x10
    bsp.cbz(0, "ok", true);
    bsp.cmp_reg(0, 12);
    bsp.bcond(COND_EQ, "ok");
    bsp.mov_imm(13, torn_pa);
    bsp.str64(0, 13, 0);
    bsp.label("ok");
    bsp.sub_imm(11, 11, 1);
    bsp.cbnz(11, "call_loop", true);
    bsp.mov_imm(13, stop_pa);
    bsp.mov_imm(14, 1);
    bsp.str64(14, 13, 0);
    hvc_system_off(&mut bsp);

    write_words(machine.memory(), ENTRY_PA, &bsp.finish());
    write_words(machine.memory(), SEC_ENTRY_PA, &sec.finish());
    let out = Arm64SmpRunner::new(&machine, SmpEngineKind::Jit)
        .run(machine.initial_cpu_state(), 2_000_000)
        .unwrap();
    assert_eq!(out.vcpus[0].reason, ExitReason::SystemOff);
    assert_eq!(
        read_u64(machine.memory(), torn_pa),
        0,
        "torn instruction fetch observed under JIT"
    );
}

#[test]
fn r2_08_exclusive_monitor_dekker_aba_stress() {
    let monitor = ExclusiveMonitor::shared(2);
    let cell = Arc::new(AtomicU64::new(0x1111_2222_3333_4444));
    let done = Arc::new(AtomicBool::new(false));
    let armed = Arc::new(AtomicBool::new(false));
    let aba_done = Arc::new(AtomicBool::new(false));
    let aba_count = Arc::new(AtomicU64::new(0));

    let (cell_w, mon_w, done_w) = (cell.clone(), monitor.clone(), done.clone());
    let (arm_w, aba_w, cnt_w) = (armed.clone(), aba_done.clone(), aba_count.clone());
    let writer = std::thread::spawn(move || {
        while !done_w.load(Ordering::Relaxed) {
            if arm_w.swap(false, Ordering::AcqRel) {
                cell_w.store(0xaaaa_bbbb_cccc_dddd, Ordering::Release);
                mon_w.clear_overlapping(0x2000, 1).unwrap();
                cell_w.store(0x1111_2222_3333_4444, Ordering::Release);
                mon_w.clear_overlapping(0x2000, 1).unwrap();
                cnt_w.fetch_add(1, Ordering::Relaxed);
                aba_w.store(true, Ordering::Release);
            } else {
                std::thread::yield_now();
            }
        }
    });

    for _ in 0..200 {
        aba_done.store(false, Ordering::Release);
        let _val = monitor
            .record_with(0, 0x2000, 8, || Ok::<_, ()>(cell.load(Ordering::SeqCst)))
            .unwrap()
            .unwrap();
        armed.store(true, Ordering::Release);
        while !aba_done.load(Ordering::Acquire) {
            std::hint::spin_loop();
        }
        let committed = monitor
            .try_store(0, 0x2000, 8, |expected| {
                Ok::<_, ()>(cell.load(Ordering::SeqCst) == expected)
            })
            .unwrap()
            .unwrap();
        assert!(!committed, "ABA partial-byte store missed invalidation");
    }
    done.store(true, Ordering::Release);
    writer.join().unwrap();
    assert_eq!(aba_count.load(Ordering::Relaxed), 200);
    assert_eq!(monitor.active_flag().load(Ordering::SeqCst), 0);

    let done2 = Arc::new(AtomicBool::new(false));
    let (cell2, mon2, done2_w) = (cell.clone(), monitor.clone(), done2.clone());
    let writer2 = std::thread::spawn(move || {
        while !done2_w.load(Ordering::Relaxed) {
            cell2.store(0xaaaa_bbbb_cccc_dddd, Ordering::SeqCst);
            mon2.clear_overlapping(0x2000, 1).unwrap();
            cell2.store(0x1111_2222_3333_4444, Ordering::SeqCst);
            mon2.clear_overlapping(0x2000, 1).unwrap();
        }
    });
    for _ in 0..20_000 {
        let _ = monitor
            .record_with(0, 0x2000, 8, || Ok::<_, ()>(cell.load(Ordering::SeqCst)))
            .unwrap()
            .unwrap();
        let _ = monitor
            .try_store(0, 0x2000, 8, |exp| {
                Ok::<_, ()>(cell.load(Ordering::SeqCst) == exp)
            })
            .unwrap()
            .unwrap();
    }
    done2.store(true, Ordering::Release);
    writer2.join().unwrap();
    assert_eq!(monitor.active_flag().load(Ordering::SeqCst), 0);
}
