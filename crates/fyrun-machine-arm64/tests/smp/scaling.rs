#![cfg(all(target_arch = "x86_64", any(windows, target_os = "linux")))]

use crate::common::*;
use fyrun_arm64::{CpuState, ExitReason, Interpreter, TranslationMode};
use fyrun_jit::Tier1JitEngine;
use fyrun_machine_arm64::platform::psci::{PSCI_AFFINITY_INFO, PSCI_CPU_OFF, PSCI_CPU_ON_64};
use fyrun_machine_arm64::{Arm64Machine, Arm64SmpRunner, SmpEngineKind};
use fyrun_types::{GicV3InterruptSink, GicV3IrqKind, Gpa, GuestMemory, PauthPolicy};
use std::sync::atomic::Ordering;
use std::sync::{Arc, Barrier};
use std::time::Instant;

const COUNTER: u64 = RAM_BASE + 0x1_0000;
const N: u64 = 100_000;

fn entry(id: u16) -> u64 {
    ENTRY_PA + u64::from(id) * 4096
}
fn cpu_on(a: &mut Asm, target: u16) {
    a.mov_imm(0, PSCI_CPU_ON_64);
    a.mov_imm(1, target.into());
    a.mov_imm(2, entry(target));
    a.mov_imm(3, target.into());
    a.hvc(0);
}
fn wait_for_secondaries(a: &mut Asm, cores: u16) {
    for target in 1..cores {
        a.mov_imm(1, target.into());
        a.mov_imm(2, 0);
        let label = format!("off{target}");
        a.label(&label);
        a.add_imm(18, 18, 1);
        a.mov_imm(0, PSCI_AFFINITY_INFO);
        a.hvc(0);
        a.cmp_imm(0, 1);
        a.bcond(COND_NE, &label);
    }
}
fn machine(cores: u16) -> Arm64Machine {
    let mut cfg = Arm64MachineConfig::new(RAM_BASE, 4 << 20).with_vcpus(cores);
    cfg.exec_config.jit_code_cache_mib = 16;
    cfg.exec_config.pauth_policy = PauthPolicy::FullQarma5;
    cfg.entry_pc = ENTRY_PA;
    Arm64Machine::new(cfg).unwrap()
}
fn private(id: u16) -> u64 {
    COUNTER + (u64::from(id) + 1) * 4096
}

fn tickets(id: u16, cores: u16, shared: bool) -> Vec<u32> {
    let mut a = Asm::new();
    if id == 0 {
        for t in 1..cores {
            cpu_on(&mut a, t);
            a.cmp_imm(0, 0);
            a.bcond(0, &format!("on{t}"));
            a.mov_imm32(0, 0x8400_0008);
            a.hvc(0);
            a.emit(0x1400_0000);
            a.label(&format!("on{t}"));
        }
    }
    a.mov_imm(4, if shared { COUNTER } else { private(id) + 128 });
    a.mov_imm(5, 1);
    a.mov_imm(10, private(id));
    a.mov_imm(12, private(id) + 64);
    a.mov_imm(14, COUNTER + 64);
    a.mov_imm(15, N);
    a.label("loop");
    let a0 = [0xf825_0086u32, 0x8b06_0210, 0xc8a7_7d45, 0xf83f_8148];
    let a1 = [0x8b08_0231u32, 0xc85f_7d89, 0x9100_0529, 0xc80b_7d89];
    a0.into_iter().chain(a1).for_each(|w| a.emit(w));
    a.emit(0xf100_05ef);
    a.bcond(COND_NE, "loop");
    a.emit(0xf830_01df);
    a.mov_imm(6, 0);
    a.mov_imm(16, 0);
    if id != 0 {
        a.mov_imm(0, PSCI_CPU_OFF);
        a.hvc(0);
    } else {
        wait_for_secondaries(&mut a, cores);
        a.mov_imm(13, COUNTER + 128);
        a.str64(18, 13, 0);
        a.mov_imm(18, 0);
        a.movz64(19, 0x0900, 16);
        b"DONE\n".iter().for_each(|&b| {
            a.mov_imm32(20, b.into());
            a.str32(20, 19, 0);
        });
        hvc_system_off(&mut a);
    }
    a.finish()
}
fn measure(cores: u16, shared: bool, startup: bool) -> f64 {
    let m = machine(cores);
    for id in 0..cores {
        write_words(m.memory(), entry(id), &tickets(id, cores, shared));
    }
    let runner = Arm64SmpRunner::new(&m, SmpEngineKind::Jit);
    let budget = if startup { 0 } else { N * 64 + 2_000_000 };
    let start = Instant::now();
    let out = runner.run(m.initial_cpu_state(), budget).unwrap();
    let ms = start.elapsed().as_secs_f64() * 1000.;
    assert_eq!(out.vcpus.len(), usize::from(cores));
    if startup {
        assert!(out.vcpus.iter().all(|v| v.retired == 0));
        return ms;
    }
    assert_eq!(out.vcpus[0].reason, ExitReason::SystemOff);
    assert_eq!(m.uart().tx_bytes().unwrap(), b"DONE\n");
    let (jobs, read) = (N * u64::from(cores), |pa| read_u64(m.memory(), pa));
    let distinct = if shared { jobs } else { N };
    assert_eq!(read(COUNTER), if shared { jobs } else { 0 });
    assert_eq!(read(COUNTER + 64), jobs * (distinct - 1) / 2);
    for v in out.vcpus {
        let x = v.state.x;
        assert!(v.started && (v.vcpu == 0 || !m.psci().is_online(v.vcpu).unwrap()));
        assert_eq!([x[7], x[8], x[9], x[11], x[15], x[17]], [0, 1, N, 0, 0, N]);
        assert_eq!((read(private(v.vcpu)), read(private(v.vcpu) + 64)), (0, N));
        assert!(shared || read(private(v.vcpu) + 128) == N);
    }
    ms
}
#[test]
#[ignore = "indicative release measurements, run alone with --ignored --nocapture"]
fn lse_atomics_smp_release() {
    let run = |name, sh, st| {
        let mut base = 0.;
        for c in [1, 2, 4] {
            measure(c, sh, st);
            let mut v = [0.; 11];
            v.fill_with(|| measure(c, sh, st));
            v.sort_by(f64::total_cmp);
            let ms = v[5];
            if c == 1 {
                base = ms;
            }
            let k = f64::from(c);
            let r = if st { 0. } else { k * N as f64 / ms / 1000. };
            println!(
                "{name} {c}c {ms:.6}ms {r:.5}M/s {:.5}x {v:?}",
                k * base / ms
            );
        }
    };
    run("Startup", true, true);
    run("Shared", true, false);
    run("Private", false, false);
}
#[test]
fn first_observation_races_reservation_changes() {
    use fyrun_arm64::atomic::ExclusiveMonitor;
    for round in 0..12 {
        let m = ExclusiveMonitor::new(4);
        let rec = |id, p| {
            m.record_with(id, p, 8, || Ok::<_, ()>(42))
                .unwrap()
                .unwrap()
        };
        let ts = |id, p| {
            m.try_store(id, p, 8, |o| Ok::<_, ()>(o == 42))
                .unwrap()
                .unwrap()
        };
        let _ = (rec(12, 0x8000), rec(15, 0x9000));
        let start = Barrier::new(10);
        let flag = std::thread::scope(|s| {
            for id in 0..8 {
                let (mon, b) = (&m, &start);
                s.spawn(move || {
                    rec(id, 0x1000);
                    b.wait();
                    for i in 0..128 {
                        let pa = 0x1000 + ((i + id as u64) % 2) * 64;
                        rec(id, pa);
                        if i % 3 == 0 {
                            mon.clear_overlapping(pa + 1, 1).unwrap();
                        } else {
                            ts(id, pa);
                        }
                    }
                    rec(id, 0x2000 + id as u64 * 64);
                    if id % 2 == 0 {
                        mon.clear_vcpu(id).unwrap();
                    }
                });
            }
            let other = s.spawn(|| {
                start.wait();
                m.active_flag()
            });
            start.wait();
            (0..round).for_each(|_| std::thread::yield_now());
            let f = m.active_flag();
            assert!(Arc::ptr_eq(&f, &other.join().unwrap()));
            f
        });
        assert_eq!(flag.load(Ordering::SeqCst), 6);
        (0..8).for_each(|id| assert_eq!(ts(id, 0x2000 + id as u64 * 64), id % 2 == 1));
        assert_eq!(flag.load(Ordering::SeqCst), 2);
        m.clear_all().unwrap();
        assert_eq!(flag.load(Ordering::SeqCst), 0);
        rec(0, 0x1000);
        assert_eq!(flag.load(Ordering::SeqCst), 1);
        m.clear_vcpu(0).unwrap();
        assert_eq!(flag.load(Ordering::SeqCst), 0);
    }
}
#[test]
fn four_cpus_mix_exclusives_and_native_ldadd_on_one_word() {
    let m = machine(4);
    const ITERS: u64 = 2000;
    for id in 0..4 {
        let mut a = Asm::new();
        if id == 0 {
            (1..4).for_each(|t| cpu_on(&mut a, t));
        }
        a.mov_imm(4, COUNTER);
        a.mov_imm(5, 1);
        a.mov_imm(12, COUNTER);
        a.mov_imm(15, ITERS);
        a.label("next");
        a.emit(0xf825_0086);
        a.label("retry");
        a.emit(0xc85f_7d89);
        a.add_imm(9, 9, 1);
        a.emit(0xc80b_7d89);
        a.cbnz(11, "retry", false);
        a.sub_imm(15, 15, 1);
        a.cbnz(15, "next", true);
        a.mov_imm(4, COUNTER + 64);
        a.emit(0xf825_0086);
        if id == 0 {
            wait_for_secondaries(&mut a, 4);
            hvc_system_off(&mut a);
        } else {
            a.mov_imm(0, PSCI_CPU_OFF);
            a.hvc(0);
        }
        write_words(m.memory(), entry(id), &a.finish());
    }
    let runner = Arm64SmpRunner::new(&m, SmpEngineKind::Jit);
    let out = runner.run(m.initial_cpu_state(), 10_000_000).unwrap();
    assert!(out.vcpus[0].reason == ExitReason::SystemOff);
    assert_eq!(read_u64(m.memory(), COUNTER + 64), 4);
    assert!(out.vcpus.iter().all(|v| v.started && v.state.x[15] == 0));
    assert_eq!(read_u64(m.memory(), COUNTER), 8 * ITERS);
}
#[test]
fn short_budget_bsp_observes_cold_cpu_on() {
    for kind in [SmpEngineKind::Interpreter, SmpEngineKind::Jit] {
        let m = machine(2);
        let (mut bsp, mut ap) = (Asm::new(), Asm::new());
        cpu_on(&mut bsp, 1);
        bsp.mov_imm(1, COUNTER);
        bsp.label("wait");
        bsp.ldr64(2, 1, 0);
        bsp.cbz(2, "wait", true);
        hvc_system_off(&mut bsp);
        ap.mov_imm(1, COUNTER);
        ap.str64(0, 1, 0);
        ap.label("spin");
        ap.b("spin");
        write_words(m.memory(), entry(0), &bsp.finish());
        write_words(m.memory(), entry(1), &ap.finish());
        let runner = Arm64SmpRunner::new(&m, kind);
        let out = runner.run(m.initial_cpu_state(), 256).unwrap();
        assert!(out.vcpus[0].reason == ExitReason::SystemOff && out.vcpus[0].state.x[2] == 1);
        assert!(out.vcpus[1].started && out.vcpus[1].retired > 0);
    }
}
#[test]
fn warm_native_loop_pauses_resumes_and_stops() {
    use fyrun_control::protocol::ControlHandler;
    use fyrun_machine_arm64::platform::Arm64ControlHandler;
    use std::time::Duration;
    let m = Arc::new(machine(1));
    write_words(m.memory(), ENTRY_PA, &[0x9100_0421, 0x17ff_ffff]);
    let control = Arm64ControlHandler::new(m.clone());
    let runner = Arm64SmpRunner::new(&m, SmpEngineKind::Jit);
    let limit = Duration::from_secs(3);
    let wait_for = |target| {
        let start = Instant::now();
        while control.status().vm_exits < target && start.elapsed() < limit {
            std::thread::yield_now();
        }
        control.status().vm_exits >= target
    };
    std::thread::scope(|s| {
        let worker = s.spawn(|| runner.run(m.initial_cpu_state(), 1_000_000_000));
        let warmed = wait_for(3);
        let t0 = Instant::now();
        let (paused, latency, snap) = (runner.pause(), t0.elapsed(), control.status());
        let (resumed, progressed) = (runner.resume(), wait_for(snap.vm_exits + 2));
        let t1 = Instant::now();
        m.wake().request_stop();
        let out = worker.join().unwrap().unwrap();
        assert!(t1.elapsed() < limit && warmed && progressed && latency < limit);
        assert!(snap.state == "paused" && paused.is_ok() && resumed.is_ok());
        let r = &out.vcpus[0];
        assert!(r.reason == ExitReason::SystemOff && r.retired >= 5 * 262_144);
    });
}
#[test]
fn lockfree_smp_store_coherence_and_exclusive_transition() {
    const ITERS: u64 = 2000;
    let m = machine(2);
    let (mut bsp, mut ap) = (Asm::new(), Asm::new());
    cpu_on(&mut bsp, 1);
    let setup = |a: &mut Asm, r0, v0, r1, v1| {
        a.mov_imm(r0, v0);
        a.mov_imm(r1, v1);
        a.mov_imm(4, COUNTER + 128);
        a.mov_imm(14, COUNTER + 256);
        a.mov_imm(5, 1);
        a.mov_imm(15, ITERS);
    };
    setup(&mut bsp, 3, COUNTER, 7, 0);
    bsp.label("s");
    bsp.add_imm(7, 7, 1);
    bsp.str64(7, 3, 8);
    bsp.str64(7, 3, 16);
    bsp.str64(7, 14, 8); // same 16B pair as vCPU 1 CASP (R1-01)
    bsp.ldr64(8, 14, 8);
    bsp.emit(0xcb07_0108); // sub x8, x8, x7
    bsp.cbz(8, "ok", true);
    bsp.add_imm(19, 19, 1);
    bsp.label("ok");
    bsp.emit(0xf8e5_0086);
    bsp.sub_imm(15, 15, 1);
    bsp.cbnz(15, "s", true);
    wait_for_secondaries(&mut bsp, 2);
    hvc_system_off(&mut bsp);
    setup(&mut ap, 12, COUNTER, 13, COUNTER + 64);
    ap.label("e");
    let excl = |a: &mut Asm, l, ld, st| {
        a.label(l);
        a.emit(ld);
        a.add_imm(9, 9, 1);
        a.emit(st);
        a.cbnz(11, l, false);
    };
    excl(&mut ap, "r0", 0xc85f_fd89, 0xc80b_fd89);
    excl(&mut ap, "r1", 0xc85f_fda9, 0xc80b_fda9);
    ap.label("cp");
    ap.ldr64(0, 14, 0);
    ap.ldr64(1, 14, 8);
    ap.add_imm(2, 0, 1);
    let cp0 = [0xaa01_03e3u32, 0xaa00_03ea, 0x4820_7dc2];
    let cp1 = [0xca0a_000bu32, 0xca03_0028, 0xaa08_016b];
    cp0.into_iter().chain(cp1).for_each(|w| ap.emit(w));
    ap.cbnz(11, "cp", true);
    ap.emit(0xf8e5_0086);
    ap.sub_imm(15, 15, 1);
    ap.cbnz(15, "e", true);
    ap.mov_imm(0, PSCI_CPU_OFF);
    ap.hvc(0);
    write_words(m.memory(), entry(0), &bsp.finish());
    write_words(m.memory(), entry(1), &ap.finish());
    let runner = Arm64SmpRunner::new(&m, SmpEngineKind::Jit);
    let out = runner.run(m.initial_cpu_state(), 10_000_000).unwrap();
    let rd = |o| read_u64(m.memory(), COUNTER + o);
    assert!(out.vcpus[0].reason == ExitReason::SystemOff && out.vcpus[0].state.x[19] == 0);
    assert!([rd(0), rd(8), rd(16), rd(64), rd(256), rd(264)] == [ITERS; 6] && rd(128) == 2 * ITERS);
    let (mon, hub) = (m.monitor(), m.tlbi_broadcast_hub());
    let drain = |op: &(dyn Fn() -> u64 + Sync)| {
        let (g, e0) = (mon.try_enter_fast_native(0).unwrap(), hub.epoch());
        assert!(mon.try_enter_fast_native(0).is_none()); // R1-02: duplicate keeps guard live
        std::thread::scope(|s| {
            let h = s.spawn(op);
            while hub.epoch() == e0 {
                std::hint::spin_loop();
            }
            drop(g);
            h.join().unwrap()
        })
    };
    let rec = || {
        mon.record_with(1, COUNTER, 8, || Ok::<_, ()>(7))
            .unwrap()
            .unwrap()
    };
    let atm = || {
        mon.with_atomic(COUNTER, 16, || Ok::<_, ()>(9))
            .unwrap()
            .unwrap()
    };
    assert_eq!(drain(&rec), 7);
    assert!(mon.excl_reservations() == 1 && mon.try_enter_fast_native(0).is_none());
    let e = mon.record_with(0, COUNTER, 8, || Err::<u64, _>(()));
    assert!(e.unwrap().is_err() && mon.excl_reservations() == 1);
    mon.clear_vcpu(1).unwrap();
    assert!(drain(&atm) == 9 && mon.excl_reservations() == 0);
    write_words(m.memory(), ENTRY_PA, &[0x9100_0400, 0x17ff_ffff]);
    let cfg = m.config().exec_config;
    let mut jit = Tier1JitEngine::new(cfg, m.vcpu_platform(0).unwrap(), 0).unwrap();
    jit.replace_state(m.initial_cpu_state()).unwrap();
    assert_eq!(jit.run(16).unwrap().retired, 16);
    let s0 = (jit.stats().fast_invalidations, jit.stats().cache_flushes);
    hub.bump_epoch();
    assert_eq!(jit.run(16).unwrap().retired, 16);
    assert!(jit.stats().fast_invalidations == s0.0 && jit.stats().cache_flushes == s0.1);
}
#[test]
fn sparse_bitmap_ttbr0_asid_toggle_4k_and_16k() {
    const KBASE: u64 = 0xffff_ff80_0000_0000;
    let prog = [0xf940_0065u32, 0xf940_0086, 0xd518_2002, 0xd503_3fdf];
    let tail = [0xf940_0067u32, 0xf940_0088, 0xd518_2001, 0xd503_3fdf];
    let tcr4 = (2 << 32) | (2 << 30) | (25 << 16) | 25;
    let tcr16 = (2 << 32) | (1 << 30) | (25 << 16) | (2 << 14) | 25;
    for (shift, tcr) in [(12u64, tcr4), (14, tcr16)] {
        let (m, step, base) = (machine(1), 1u64 << shift, RAM_BASE + 0x4_0000);
        let pa = |n: u64| base + n * step;
        let put = |p, v: u64| m.memory().write_gpa(Gpa(p), &v.to_le_bytes()).unwrap();
        for n in [0, 3, 6] {
            put(pa(n), pa(n + 1) | 3);
            put(pa(n + 1), pa(n + 2) | 3);
        }
        put(pa(2), pa(9) | 0x703);
        put(pa(2) + 8, pa(10) | 0x703);
        put(pa(5) + 32, pa(11) | 0xf03);
        put(pa(8) + 32, pa(12) | 0xf03);
        let (a, b, c) = (0xaaaa_bbbb, 0x1111_2222, 0x3333_4444);
        put(pa(10), a);
        put(pa(11), b);
        put(pa(12), c);
        write_words(m.memory(), pa(9), &prog);
        write_words(m.memory(), pa(9) + 16, &tail);
        write_words(m.memory(), pa(9) + 32, &[0xf940_0089]);
        let mut s = CpuState::default();
        (s.pc, s.sys.sctlr_el1, s.sys.tcr_el1, s.sys.mair_el1) = (KBASE, 1, tcr, 0xff);
        (s.sys.ttbr1_el1, s.sys.ttbr0_el1) = (pa(0), (1 << 48) | pa(3));
        (s.x[1], s.x[2]) = ((1 << 48) | pa(3), (2 << 48) | pa(6));
        (s.x[3], s.x[4]) = (KBASE + step, 4 * step);
        let (cfg, p) = (m.config().exec_config, || m.vcpu_platform(0).unwrap());
        let mut jit = Tier1JitEngine::new(cfg, p(), 0).unwrap();
        let mut vm = Interpreter::new(cfg, TranslationMode::SoftTlb, p(), 0).unwrap();
        jit.replace_state(s.clone()).unwrap();
        vm.replace_state(s).unwrap();
        let f0 = jit.stats().fast_invalidations;
        assert!(vm.run(9).unwrap().retired == 9 && jit.run(9).unwrap().retired == 9);
        assert!(jit.state() == vm.state() && jit.stats().fast_invalidations == f0);
        assert_eq!(&jit.state().x[5..10], &[a, b, a, c, b]);
    }
}
#[test]
fn gic_pending_irq_fast_filter_and_its_ram_enable() {
    use GicV3IrqKind::*;
    let mut m = machine(1);
    let g = m.gic().clone();
    let sr = |r, v| g.sysreg_write(0, r, v).unwrap();
    let irq = |k, id, h| g.set_irq(k, id, Some(0), h);
    m.write_u32(GICD_CTLR, 2).unwrap();
    m.write_u32(GICR0_WAKER, 0).unwrap();
    m.write_u32(GICD_ISENABLER1, 2).unwrap();
    m.write_u32(GICR0_ISENABLER0, (1 << 30) | 32).unwrap();
    sr(ICC_PMR_EL1, 0xff);
    sr(ICC_IGRPEN1_EL1, 1);
    assert_eq!(g.pending_irq(0).unwrap(), None);
    for (k, id) in [(Spi, 33), (Ppi, 30), (Sgi, 5)] {
        irq(k, id, true).unwrap();
        assert!(g.pending_irq(0).unwrap() == Some(id) && g.acknowledge(0).unwrap() == id);
        if k != Sgi {
            irq(k, id, false).unwrap();
        }
        sr(ICC_EOIR1_EL1, id.into());
        assert_eq!(g.pending_irq(0).unwrap(), None);
    }
    let (prop, pend) = (RAM_BASE + 0x2_0000, RAM_BASE + 0x3_0000);
    m.memory().write_gpa(Gpa(prop), &[0x80, 0x81]).unwrap();
    m.write_u64(GICR_BASE + 0x0070, prop).unwrap();
    m.write_u64(GICR_BASE + 0x0078, 0x3000_0000).unwrap();
    m.write_u32(GICR_BASE, 1).unwrap();
    assert!(irq(Lpi, 8193, true).is_err());
    m.write_u64(GICR_BASE + 0x0078, pend).unwrap();
    assert_eq!(g.pending_irq(0).unwrap(), None);
    g.its_write(0, &1u32.to_le_bytes());
    g.map_msi_event(1, 0, 8192, 0).unwrap();
    g.deliver_msi(1, 0).unwrap();
    assert_eq!(g.pending_irq(0).unwrap(), None);
    irq(Spi, 33, true).unwrap();
    irq(Lpi, 8192, false).unwrap();
    let f = g.irq_flag(0).unwrap().load(Ordering::Acquire);
    assert!(g.pending_irq(0).unwrap() == Some(33) && f == 1 && g.acknowledge(0).unwrap() == 33);
    irq(Spi, 33, false).unwrap();
    sr(ICC_EOIR1_EL1, 33);
    g.deliver_msi(1, 0).unwrap();
    assert_eq!(g.pending_irq(0).unwrap(), None);
    m.memory().write_gpa(Gpa(prop), &[0x81]).unwrap();
    assert!(g.pending_irq(0).unwrap() == Some(8192) && g.acknowledge(0).unwrap() == 8192);
    sr(ICC_EOIR1_EL1, 8192);
    assert_eq!(g.pending_irq(0).unwrap(), None);
}
