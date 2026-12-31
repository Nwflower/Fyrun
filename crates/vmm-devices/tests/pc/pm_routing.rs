use std::sync::{
    Arc, Mutex, Weak,
    atomic::{AtomicU64, Ordering},
};
use vmm_contracts::{
    BusAccessResult::*, IoPortHandler, IrqSink, MsiMessage, VmStateCodec, VmmError,
};
use vmm_devices::{
    PciSlot,
    pc::{routing::*, *},
};

#[derive(Default)]
struct Sink {
    levels: Mutex<Vec<(u32, bool)>>,
    events: Mutex<Vec<PlatformEvent>>,
    pm: Mutex<Weak<AcpiPm>>,
}
impl IrqSink for Sink {
    fn set_gsi_level(&self, gsi: u32, high: bool) -> Result<(), VmmError> {
        if let Some(pm) = self.pm.lock().unwrap().upgrade() {
            assert_eq!(pm.sci_asserted()?, high);
        }
        self.levels.lock().unwrap().push((gsi, high));
        Ok(())
    }
    fn signal_msi(&self, _: MsiMessage) -> Result<(), VmmError> {
        Err(VmmError::Unsupported("MSI"))
    }
}
impl PlatformEventSink for Sink {
    fn signal(&self, event: PlatformEvent) -> Result<(), VmmError> {
        self.events.lock().unwrap().push(event);
        Ok(())
    }
}
#[derive(Default)]
struct Clock(AtomicU64);
impl VirtualClock for Clock {
    fn now_ns(&self) -> u64 {
        self.0.load(Ordering::Relaxed)
    }
}
fn pm(wide: bool) -> (Arc<AcpiPm>, Arc<Sink>, Arc<Clock>) {
    let sink = Arc::new(Sink::default());
    let clock = Arc::new(Clock::default());
    let pm = Arc::new(
        AcpiPm::new(
            PmConfig {
                base: 0x600,
                timer_32bit: wide,
                s5: 5,
            },
            clock.clone(),
            sink.clone(),
            sink.clone(),
        )
        .unwrap(),
    );
    *sink.pm.lock().unwrap() = Arc::downgrade(&pm);
    (pm, sink, clock)
}
#[test]
fn q35_matrix_and_pci_slots() {
    for slot in 0..32 {
        let first = match slot {
            0..=23 => 20 + (slot % 4),
            24 | 30 => 20,
            _ => 16,
        };
        for pin in 0..4 {
            assert_eq!(
                gsi(slot, pin).unwrap(),
                u32::from((first & !3) + ((first + pin) % 4))
            );
        }
    }
    for (slot, irq) in [
        (PciSlot::Xhci, 21),
        (PciSlot::ReimsGraphics, 20),
        (PciSlot::ReimsWlan, 16),
        (PciSlot::Ich9Lpc, 16),
        (PciSlot::NvmeSystem, 22),
    ] {
        assert_eq!(slot_gsi(slot, 0).unwrap(), irq);
    }
    assert!(gsi(32, 0).is_err());
    assert!(gsi(0, 4).is_err());
}
#[test]
fn shared_level_survives_concurrent_release() {
    let sink = Arc::new(Sink::default());
    let line = SharedIrqLine::new(20, sink.clone());
    line.set(0, true).unwrap();
    std::thread::scope(|scope| {
        for id in 1..=8 {
            let line = &line;
            scope.spawn(move || {
                for _ in 0..500 {
                    line.set(id, true).unwrap();
                    line.set(id, false).unwrap();
                }
            });
        }
    });
    line.set(0, false).unwrap();
    assert_eq!(*sink.levels.lock().unwrap(), [(20, true), (20, false)]);
}
#[test]
fn both_timer_widths_wrap() {
    for wide in [false, true] {
        let (pm, _, clock) = pm(wide);
        let wrap = 1u64 << if wide { 32 } else { 24 };
        for ticks in [0, 1, wrap - 1, wrap, wrap + 42] {
            clock.0.store(
                (ticks * 1_000_000_000).div_ceil(3_579_545),
                Ordering::Relaxed,
            );
            let mut b = [0; 4];
            assert_eq!(pm.io_read(8, &mut b), Handled);
            assert_eq!(u32::from_le_bytes(b), (ticks % wrap) as u32);
        }
    }
}
#[test]
fn power_button_w1c_reentrant_sci_sleep_and_reset() {
    let (pm, sink, _) = pm(false);
    pm.press_power_button().unwrap();
    assert!(!pm.sci_asserted().unwrap());
    assert_eq!(pm.io_write(2, &[0, 1]), Handled);
    assert!(pm.sci_asserted().unwrap());
    assert_eq!(pm.io_write(0, &[1, 0]), Handled);
    assert!(pm.sci_asserted().unwrap());
    assert_eq!(pm.io_write(0, &[0, 1]), Handled);
    assert_eq!(*sink.levels.lock().unwrap(), [(9, true), (9, false)]);
    for high in [0x14, 0x20, 0x34] {
        assert_eq!(pm.io_write(4, &[0, high]), Handled);
    }
    assert_eq!(ResetPort::new(sink.clone()).io_write(0, &[15]), Handled);
    assert_eq!(
        *sink.events.lock().unwrap(),
        [PlatformEvent::PowerOff, PlatformEvent::Reset]
    );
}

#[test]
fn cf9_linux_ovmf_and_fadt_reset_sequences() {
    let sink = Arc::new(Sink::default());
    let port = ResetPort::new(sink.clone());
    let read = || {
        let mut b = [0xff];
        assert_eq!(port.io_read(0, &mut b), Handled);
        b[0]
    };
    assert_eq!(read(), 0);
    for (value, latch) in [
        (0x06, 0),
        (0x02, 2),
        (0x06, 2),
        (0x0e, 2),
        (0x0f, 2),
        (0xfb, 10),
        (0x04, 10),
        (0, 0),
    ] {
        assert_eq!(port.io_write(0, &[value]), Handled);
        assert_eq!(read(), latch);
    }
    assert_eq!(port.io_write(1, &[6]), Unmapped);
    assert_eq!(port.io_write(0, &[6, 0]), Unmapped);
    assert_eq!(port.io_read(0, &mut [0; 2]), Unmapped);
    assert_eq!(*sink.events.lock().unwrap(), [PlatformEvent::Reset; 5]);
}

#[test]
fn cf9_signal_runs_outside_lock_and_propagates_failure() {
    struct Reject(Weak<ResetPort>);
    impl PlatformEventSink for Reject {
        fn signal(&self, event: PlatformEvent) -> Result<(), VmmError> {
            assert_eq!(event, PlatformEvent::Reset);
            let mut byte = [0];
            assert_eq!(self.0.upgrade().unwrap().io_read(0, &mut byte), Handled);
            assert_eq!(byte, [2]);
            Err(VmmError::Device("reset rejected".into()))
        }
    }
    let port = Arc::new_cyclic(|port| ResetPort::new(Arc::new(Reject(port.clone()))));
    assert_eq!(port.io_write(0, &[2]), Handled);
    assert_eq!(port.io_write(0, &[6]), Fault);
    port.quiesce().unwrap();
    let mut bytes = Vec::new();
    port.save_to(&mut bytes).unwrap();
    assert_eq!(bytes, [2]);
}

#[test]
fn cf9_latch_migrates_without_replaying_reset() {
    let sink = Arc::new(Sink::default());
    let port = ResetPort::new(sink.clone());
    assert_eq!(port.io_write(0, &[0x0b]), Handled);
    port.quiesce().unwrap();
    assert_eq!(port.io_write(0, &[6]), Fault);
    let mut bytes = Vec::new();
    port.save_to(&mut bytes).unwrap();
    assert_eq!(bytes, [10]);
    let restored = ResetPort::new(sink.clone());
    restored.quiesce().unwrap();
    restored.load_from(1, &mut &bytes[..]).unwrap();
    assert!(restored.load_from(1, &mut &[][..]).is_err());
    assert!(restored.load_from(1, &mut &[4][..]).is_err());
    assert!(restored.load_from(2, &mut &[0][..]).is_err());
    restored.resume().unwrap();
    let mut b = [0];
    assert_eq!(restored.io_read(0, &mut b), Handled);
    assert_eq!(b, [10]);
    assert!(sink.events.lock().unwrap().is_empty());
}

#[test]
fn acpi_only_control_always_reads_sci_enabled() {
    let (pm, _, _) = pm(false);
    let mut b = [0; 2];
    for word in [None, Some(0), Some(1), Some(0x1400u16)] {
        if let Some(value) = word {
            assert_eq!(pm.io_write(4, &value.to_le_bytes()), Handled);
        }
        assert_eq!(pm.io_read(4, &mut b), Handled);
        assert_eq!(u16::from_le_bytes(b), word.unwrap_or(0) | 1);
    }
}
#[test]
fn pm_snapshot_restores_sci_and_refuses_truncation() {
    let (pm, sink, _) = pm(false);
    pm.press_power_button().unwrap();
    assert_eq!(pm.io_write(2, &[0, 1]), Handled);
    let mut bytes = Vec::new();
    pm.quiesce().unwrap();
    pm.save_to(&mut bytes).unwrap();
    assert!(pm.press_power_button().is_err());
    pm.resume().unwrap();
    assert_eq!(pm.io_write(0, &[0, 1]), Handled);
    pm.quiesce().unwrap();
    for n in 0..bytes.len() {
        assert!(pm.load_from(1, &mut &bytes[..n]).is_err());
        assert!(!pm.sci_asserted().unwrap());
    }
    pm.load_from(1, &mut &bytes[..]).unwrap();
    pm.resume().unwrap();
    assert_eq!(
        *sink.levels.lock().unwrap(),
        [(9, true), (9, false), (9, true)]
    );
}
#[test]
fn bounded_debugcon_reports_overflow_and_disconnect() {
    let (d, rx) = DebugCon::new(DebugCon::DEFAULT_PORT, 1);
    let mut b = [0];
    assert_eq!(d.io_read(0, &mut b), Handled);
    assert_eq!(b, [0xe9]);
    assert_eq!(d.io_write(0, &[42]), Handled);
    assert_eq!(d.io_write(0, &[43]), Handled);
    assert_eq!(d.dropped(), 1);
    assert_eq!(rx.recv().unwrap(), 42);
    drop(rx);
    assert_eq!(d.io_write(0, &[44]), Fault);
}
