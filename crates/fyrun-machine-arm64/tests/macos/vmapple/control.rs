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
