use super::{GPIO, enable, machine};
use fyrun_control::protocol::{CAP_VM_LOAD_STATE, ControlHandler, handle_request_line};
use fyrun_machine_arm64::platform::Arm64ControlHandler;
use std::sync::Arc;

#[test]
fn acpi_pulses_gpio_until_guest_shutdown_or_force() {
    let mut m = machine(vec![]);
    enable(&mut m);
    m.write_u32(GPIO + 0x40c, 8).unwrap(); // Rising edge on pin 3.
    m.write_u32(GPIO + 0x410, 8).unwrap();
    let m = Arc::new(m);
    let control = Arm64ControlHandler::new(m.clone());
    assert_eq!(control.capabilities(), [CAP_VM_LOAD_STATE]);
    let hello = handle_request_line(r#"{"method":"hello"}"#, &control);
    assert!(
        hello.contains(r#""capabilities":["vm.load_state"]"#),
        "{hello}"
    );

    let shutdown = |mode: &str| {
        let request = format!(r#"{{"method":"shutdown","params":{{"mode":"{mode}"}}}}"#);
        let reply = handle_request_line(&request, &control);
        assert!(reply.contains(r#""ok":true"#), "{reply}");
    };
    assert_eq!(m.gic().pending_irq(0).unwrap(), None);
    let seq = m.wake().current_seq();
    shutdown("acpi");
    assert_ne!(m.wake().current_seq(), seq);
    assert_eq!(m.gic().pending_irq(0).unwrap(), Some(37));
    assert!(!m.wake().is_stopped());
    assert_eq!(control.stop_reason(), None);
    shutdown("force");
    assert!(m.wake().is_stopped());
    assert_eq!(control.stop_reason(), Some("shutdown"));
    assert!(control.shutdown_acpi().is_err());
}

#[test]
fn acpi_pulses_pin6_when_macos_unmasks_bit6() {
    let mut m = machine(vec![]);
    enable(&mut m);
    m.write_u32(GPIO + 0x40c, 0x40).unwrap(); // Rising edge on pin 6 (VirtualMac2,1).
    m.write_u32(GPIO + 0x410, 0x40).unwrap();
    let m = Arc::new(m);
    let control = Arm64ControlHandler::new(m.clone());
    assert_eq!(m.gic().pending_irq(0).unwrap(), None);
    let reply = handle_request_line(
        r#"{"method":"shutdown","params":{"mode":"acpi"}}"#,
        &control,
    );
    assert!(reply.contains(r#""ok":true"#), "{reply}");
    assert_eq!(m.gic().pending_irq(0).unwrap(), Some(37));
    assert_eq!(
        m.bus()
            .mmio_write(fyrun_types::Gpa(GPIO + 0x41c), &0x40u32.to_le_bytes()),
        fyrun_types::BusAccessResult::Handled
    );
    assert_eq!(m.gic().pending_irq(0).unwrap(), None);
}

#[test]
fn linux_virt_acpi_still_stops_immediately() {
    let m = Arc::new(crate::common::build_machine(8, 1));
    let control = Arm64ControlHandler::new(m.clone());
    control.shutdown_acpi().unwrap();
    assert!(m.wake().is_stopped());
    assert_eq!(control.stop_reason(), Some("shutdown"));
}

fn codec_bytes(codec: &dyn fyrun_types::VmStateCodec) -> Vec<u8> {
    codec.quiesce().unwrap();
    let mut out = Vec::new();
    codec.save_to(&mut out).unwrap();
    codec.resume().unwrap();
    out
}

#[test]
fn single_keyboard_path_routes_exclusively_and_propagates_errors() {
    // VMApple with USB keyboard routes exclusively to xHCI USB keyboard (never VirtIO).
    let vm = Arc::new(machine(vec![]));
    let control = Arm64ControlHandler::new(vm.clone());
    let virtio_before = codec_bytes(vm.devices().virtio_input_keyboard.as_ref());
    let usb_before = codec_bytes(vm.devices().xhci.as_ref());
    control.input_key(30, true).unwrap();
    assert_eq!(
        codec_bytes(vm.devices().virtio_input_keyboard.as_ref()),
        virtio_before
    );
    assert_ne!(codec_bytes(vm.devices().xhci.as_ref()), usb_before);

    // Window HID path also uses the same single USB path.
    let usb_mid = codec_bytes(vm.devices().xhci.as_ref());
    vm.inject_hid_key(0x04, false).unwrap();
    assert_eq!(
        codec_bytes(vm.devices().virtio_input_keyboard.as_ref()),
        virtio_before
    );
    assert_ne!(codec_bytes(vm.devices().xhci.as_ref()), usb_mid);

    // Fill the 256-report USB HID queue: next key MUST return an error, never Ok(()).
    for _ in 0..127 {
        control.input_key(30, true).unwrap();
        control.input_key(30, false).unwrap();
    }
    let full_err = control.input_key(30, true).unwrap_err();
    assert_eq!(full_err.code, "E_VM_STATE", "{full_err:?}");
    assert!(vm.inject_hid_key(0x04, true).is_err());
    let bad_err = control.input_key(0, true).unwrap_err();
    assert_eq!(bad_err.code, "E_INVALID_PARAMS", "{bad_err:?}");

    // LinuxVirt (no USB keyboard) routes exclusively to VirtIO keyboard (never xHCI).
    let linux = Arc::new(crate::common::build_machine(8, 1));
    let linux_ctrl = Arm64ControlHandler::new(linux.clone());
    let l_virtio_before = codec_bytes(linux.devices().virtio_input_keyboard.as_ref());
    let l_usb_before = codec_bytes(linux.devices().xhci.as_ref());
    linux_ctrl.input_key(30, true).unwrap();
    linux.inject_hid_key(0x04, false).unwrap();
    assert_ne!(
        codec_bytes(linux.devices().virtio_input_keyboard.as_ref()),
        l_virtio_before
    );
    assert_eq!(codec_bytes(linux.devices().xhci.as_ref()), l_usb_before);
}

#[test]
fn old_vmapple_snapshot_hotplugs_missing_usb_keyboard_and_new_preserves_state() {
    use fyrun_machine_arm64::platform::UsbPorts;

    // 1. Simulate a pre-USB-keyboard VMApple snapshot by unplugging port 12 before saving.
    let legacy = machine(vec![]);
    legacy.devices().xhci.unplug(UsbPorts::KEYBOARD).unwrap();
    assert!(
        !legacy
            .devices()
            .xhci
            .has_keyboard(UsbPorts::KEYBOARD)
            .unwrap()
    );
    let legacy_snap = legacy.save_vmstate(&legacy.initial_cpu_state()).unwrap();

    let restored_legacy = Arc::new(machine(vec![]));
    restored_legacy.restore_vmstate(&legacy_snap).unwrap();
    assert!(
        restored_legacy
            .devices()
            .xhci
            .has_keyboard(UsbPorts::KEYBOARD)
            .unwrap()
    );
    assert_eq!(
        restored_legacy
            .devices()
            .xhci
            .leds(UsbPorts::KEYBOARD)
            .unwrap(),
        0
    );
    let ctrl = Arm64ControlHandler::new(restored_legacy.clone());
    ctrl.input_key(108, true).unwrap();

    // 2. New snapshot containing USB keyboard state preserves it untouched across restore.
    let modern = machine(vec![]);
    modern.inject_key(30, true).unwrap();
    let expected_xhci = codec_bytes(modern.devices().xhci.as_ref());
    let modern_snap = modern.save_vmstate(&modern.initial_cpu_state()).unwrap();

    let restored_modern = machine(vec![]);
    restored_modern.restore_vmstate(&modern_snap).unwrap();
    assert_eq!(
        codec_bytes(restored_modern.devices().xhci.as_ref()),
        expected_xhci
    );
    // Pressing the already-held key 30 is a no-op if the saved pressed-key bitmap survived.
    restored_modern.inject_key(30, true).unwrap();
    assert_eq!(
        codec_bytes(restored_modern.devices().xhci.as_ref()),
        expected_xhci
    );
}

#[test]
fn shared_xhci_microframe_clock_freezes_while_paused() {
    use fyrun_types::MmioHandler;
    use std::time::Duration;

    let vm = Arc::new(machine(vec![]));
    let xhci = vm.devices().xhci.clone();
    // Enable PCI MEM + bus master and start xHCI USBCMD.RS=1.
    xhci.config_write(4, 2, 0x6).unwrap();
    assert_eq!(
        xhci.mmio_write(0x40, &1u32.to_le_bytes()),
        fyrun_types::BusAccessResult::Handled
    );
    assert!(xhci.running().unwrap());

    let read_mf = || {
        let mut buf = [0u8; 4];
        assert_eq!(
            xhci.mmio_read(0x1000, &mut buf),
            fyrun_types::BusAccessResult::Handled
        );
        u32::from_le_bytes(buf)
    };

    vm.service_peripherals().unwrap();
    let mf0 = read_mf();
    std::thread::sleep(Duration::from_millis(5));
    vm.service_peripherals().unwrap();
    let mf1 = read_mf();
    assert!(
        mf1 != mf0,
        "expected xHCI microframes to advance ({mf0} -> {mf1})"
    );

    // Pause through PauseGate and confirm microframes freeze without post-resume burst.
    let session = vm.begin_external_run(true).unwrap();
    let control = Arc::new(Arm64ControlHandler::new(vm.clone()));
    let pause_thread = std::thread::spawn({
        let c = control.clone();
        move || c.vm_pause()
    });
    while !session.is_pause_requested() {
        std::thread::yield_now();
    }
    let ckpt_threads: Vec<_> = (0..vm.config().vcpu_count)
        .map(|cpu| {
            let h = session.handle();
            std::thread::spawn(move || h.checkpoint(cpu))
        })
        .collect();
    pause_thread.join().unwrap().unwrap();

    let mf_paused = read_mf();
    std::thread::sleep(Duration::from_millis(12));
    vm.service_peripherals().unwrap();
    assert_eq!(
        read_mf(),
        mf_paused,
        "xHCI microframes must stay frozen while paused"
    );

    control.vm_resume().unwrap();
    for t in ckpt_threads {
        t.join().unwrap().unwrap();
    }
    // Immediate service after resume resets baseline rather than bursting the 12 ms pause gap.
    vm.service_peripherals().unwrap();
    let mf_after_resume = read_mf();
    let delta = mf_after_resume.wrapping_sub(mf_paused) & 0x3fff;
    assert!(
        delta < 16,
        "unexpected post-resume microframe burst: {delta}"
    );
    drop(session);
}
