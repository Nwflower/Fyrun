//! Host injection, profile compatibility, and live scheduler regressions.
use crate::common::*;
use fyrun_arm64::ExitReason;
use fyrun_control::protocol::ControlHandler;
use fyrun_devices::virtio::GpuDisplayConfig;
use fyrun_gpu_reims::MockReimsGpuBackend;
use fyrun_machine_arm64::platform::{
    Arm64ControlHandler, Arm64Machine, Arm64MachineBackends,
    backends::{LoopbackNet, NullAudio},
};
use fyrun_machine_arm64::{Arm64SmpRunner, SmpEngineKind};
use fyrun_types::{AudioDirection, HostSimdCap, PauthPolicy};
use std::sync::Arc;
use std::time::{Duration, Instant};

#[test]
fn vmapple_sound_slots_follow_the_requested_directions() {
    use fyrun_devices::PciSlot::{VirtioSoundIn, VirtioSoundOut};
    for (speaker, mic, legacy) in [
        (false, false, false),
        (true, false, false),
        (false, true, false),
        (true, true, false),
        (false, false, true),
    ] {
        let cfg = Arm64MachineConfig::vmapple(16 << 20);
        let ecam = cfg.address_map().ecam;
        let mut m = Arm64Machine::new_with_backends(
            cfg,
            Arm64MachineBackends {
                audio_out: speaker.then(|| Arc::new(NullAudio::new(AudioDirection::Output)) as _),
                audio_in: mic.then(|| Arc::new(NullAudio::new(AudioDirection::Input)) as _),
                legacy_sound: legacy,
                ..Default::default()
            },
        )
        .unwrap();
        for (slot, present) in [(VirtioSoundOut, speaker || legacy), (VirtioSoundIn, mic)] {
            let id = m.read_u32(ecam + ((slot as u64) << 15)).unwrap();
            assert_eq!(id, if present { 0x1059_1af4 } else { u32::MAX });
        }
        let saved = m.save_vmstate(&m.initial_cpu_state()).unwrap();
        m.restore_vmstate(&saved).unwrap();
    }
}

fn enable(m: &mut Arm64Machine) {
    for (reg, value) in [
        (GICD_CTLR, 0x32),
        (GICD_BASE + 0x84, u32::MAX),
        (GICR0_WAKER, 0),
        (GICR0_CTLR, 1),
        (GICR0_IGROUPR0, u32::MAX),
        (GICR0_ISENABLER0, 0x4800_000f),
        (GICD_ISENABLER1, u32::MAX),
    ] {
        m.write_u32(reg, value).unwrap();
    }
    m.gic().sysreg_write(0, ICC_PMR_EL1, 0xf8).unwrap();
    m.gic().sysreg_write(0, ICC_IGRPEN1_EL1, 1).unwrap();
}

#[test]
fn injected_endpoints_and_atomic_uart_rx_raise_spi33() {
    let cfg = Arm64MachineConfig::new(RAM_BASE, 16 << 20);
    let pool = (cfg.platform.pool_room_base, cfg.platform.pool_room_size);
    let audio = Arc::new(NullAudio::new(AudioDirection::Output));
    let net = Arc::new(LoopbackNet::default());
    let mut m = Arm64Machine::new_with_backends(
        cfg,
        Arm64MachineBackends {
            net: Some(net.clone()),
            audio_out: Some(audio.clone()),
            gpu_backend_factory: Some(Box::new(move |host| {
                Ok(Arc::new(MockReimsGpuBackend::new(host, false, pool)?))
            })),
            virtio_gpu_display: Some(GpuDisplayConfig {
                width: 1920,
                height: 1080,
                scanouts: 1,
            }),
            ..Default::default()
        },
    )
    .unwrap();
    assert!(Arc::strong_count(&net) > 1 && Arc::strong_count(&audio) > 1);
    assert!(m.devices().gpu.mock_backend().is_none());
    enable(&mut m);
    m.write_u32(UART_IMSC, 16).unwrap();
    assert!(m.push_rx_bytes(&vec![0; 65537]).is_err());
    assert_eq!(m.gic().pending_irq(0).unwrap(), None);
    let seq = m.wake().current_seq();
    m.push_rx_bytes(b"Q").unwrap();
    assert_ne!(m.wake().current_seq(), seq);
    assert_eq!(m.gic().pending_irq(0).unwrap(), Some(33));
    assert_eq!(m.read_u32(UART_DR).unwrap(), 81);
    assert_eq!(m.gic().pending_irq(0).unwrap(), None);
    m.push_rx_bytes(b"abc").unwrap();
    let saved = m.save_vmstate(&m.initial_cpu_state()).unwrap();
    assert_eq!(m.read_u32(UART_DR).unwrap(), 97);
    m.restore_vmstate(&saved).unwrap();
    for byte in *b"abc" {
        assert_eq!(m.read_u32(UART_DR).unwrap(), u32::from(byte));
    }
    let h = Arm64ControlHandler::new(Arc::new(m));
    let d = h.display_info().unwrap();
    assert_eq!((d.width, d.height), (1920, 1080));
    h.input_key(30, true).unwrap();
    h.input_pointer(10, 11, 1, -1).unwrap();
    assert!(h.input_key(0, true).is_err());
    assert!(h.input_pointer(32768, 0, 1, 0).is_err());
}

fn profiled(id: &str) -> Arm64Machine {
    let mut cfg = Arm64MachineConfig::new(RAM_BASE, 16 << 20);
    cfg.exec_config.pauth_policy = PauthPolicy::ImpdefFast;
    let profile=fyrun_host::parse_tuning_profile(&format!(r#"{{"id":"{id}","schema":1,"host_simd_cap":"avx512","jit_code_cache_mib":32,"tlb_entries_per_vcpu":512}}"#)).unwrap();
    Arm64Machine::new_with_backends(
        cfg,
        Arm64MachineBackends {
            tuning_profile: Some(profile),
            ..Default::default()
        },
    )
    .unwrap()
}

#[test]
fn profile_metadata_is_deterministic_and_pauth_is_independent() {
    let a = profiled("one");
    let b = profiled("one");
    let c = profiled("two");
    let exec = a.config().exec_config;
    assert_eq!(exec.pauth_policy, PauthPolicy::ImpdefFast);
    assert_eq!(
        (exec.jit_code_cache_mib, exec.tlb_entries_per_vcpu),
        (32, 512)
    );
    assert_eq!(a.profile_sha256(), b.profile_sha256());
    assert_ne!(a.profile_sha256(), c.profile_sha256());
    #[cfg(target_arch = "x86_64")]
    if a.host_simd_cap() == HostSimdCap::Avx512 {
        assert!(is_x86_feature_detected!("avx512f"));
    }
    let bytes = a.save_vmstate(&a.initial_cpu_state()).unwrap();
    assert!(bytes.windows(15).any(|w| w == b"runtime_profile"));
    assert!(bytes.windows(32).any(|w| w == a.profile_sha256().unwrap()));
    b.restore_vmstate(&bytes).unwrap();
    assert!(c.restore_vmstate(&bytes).is_err());
    let default = build_machine(TEST_RAM_MIB, 1);
    assert!(default.profile_sha256().is_none());
    assert!(default.devices().gpu.mock_backend().is_some());
}

#[test]
fn realtime_wfi_waits_for_timer_and_deterministic_mode_fast_forwards() {
    for realtime in [false, true] {
        let mut m = build_machine(TEST_RAM_MIB, 1);
        enable(&mut m);
        // Arm the timer in the same engine slice as WFI. Its configuration
        // notification must not count as the timer firing.
        let mut asm = Asm::new();
        asm.mov_imm(1, 960_000);
        asm.msr(CNTV_TVAL_EL0, 1);
        asm.mov_imm(1, 1);
        asm.msr(CNTV_CTL_EL0, 1);
        asm.wfi();
        asm.hvc(1);
        write_words(m.memory(), ENTRY_PA, &asm.finish());
        let start = Instant::now();
        let runner = Arm64SmpRunner::new(&m, SmpEngineKind::Interpreter).with_realtime(realtime);
        let result = std::thread::scope(|scope| {
            let worker = scope.spawn(|| runner.run(m.initial_cpu_state(), 16));
            while !worker.is_finished() && start.elapsed() < Duration::from_secs(3) {
                std::thread::sleep(Duration::from_millis(1));
            }
            m.wake().request_stop();
            worker.join().unwrap().unwrap()
        });
        assert_eq!(result.vcpus[0].reason, ExitReason::Hvc(1));
        if realtime {
            assert!(start.elapsed() >= Duration::from_millis(35));
        } else {
            assert_eq!(m.timer().now().unwrap(), 960_000);
        }
    }
}

#[test]
fn paused_idle_workers_freeze_time_and_stop_without_resume() {
    let m = Arc::new(build_machine(TEST_RAM_MIB, 3));
    write_words(m.memory(), ENTRY_PA, &[0xd503207f, 0x17ffffff]);
    let mut regs = [0; 31];
    regs[..4].copy_from_slice(&[0xc4000003, 1, ENTRY_PA, 0x1234]);
    m.psci().handle(0, &mut regs).unwrap();
    assert_eq!(regs[0], 0);
    let h = Arm64ControlHandler::new(m.clone());
    let runner = Arm64SmpRunner::new(&m, SmpEngineKind::Interpreter).with_realtime(true);
    std::thread::scope(|scope| {
        let cpus = vec![m.initial_cpu_state(); 3];
        let worker = scope.spawn(move || runner.run_restored(&cpus, u64::MAX));
        struct Stop<'a>(&'a Arm64Machine);
        impl Drop for Stop<'_> {
            fn drop(&mut self) {
                self.0.wake().request_stop();
            }
        }
        let _stop = Stop(&m);
        let started = Instant::now();
        while h.status().vm_exits < 2 {
            assert!(started.elapsed() < Duration::from_secs(5));
            std::thread::sleep(Duration::from_millis(1));
        }
        assert!(m.psci().secondary_start(1).unwrap().is_none());
        for _ in 0..3 {
            h.vm_pause().unwrap();
            let now = m.timer().now().unwrap();
            std::thread::sleep(Duration::from_millis(8));
            assert_eq!(m.timer().now().unwrap(), now);
            h.vm_resume().unwrap();
        }
        h.vm_pause().unwrap();
        h.shutdown_force().unwrap();
        let result = worker.join().unwrap().unwrap();
        assert_eq!(result.vcpus.len(), 3);
        assert_eq!(result.vcpus[1].state.x[0], 0x1234);
        assert!(!result.vcpus[2].started);
    });
}
