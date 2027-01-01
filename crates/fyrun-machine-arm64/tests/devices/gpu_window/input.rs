use super::{Arm64ControlHandler, Arm64Machine, CALLBACKS, NativeWindow, RvgWindowScroll, machine};
use crate::common::{DATA_PA, PCI_MMIO_PA, ecam, read_u16, read_u32, write_words};
use fyrun_control::protocol::ControlHandler;
use fyrun_devices::{PciSlot, virtio::BAR_SIZE};
use fyrun_machine_arm64::{Arm64SmpRunner, SmpEngineKind};
use std::sync::Arc;

const KEYBOARD: u64 = DATA_PA;
const TABLET: u64 = DATA_PA + 4096;

// Post one writable buffer per input event on the guest's event queue.
fn configure(m: &mut Arm64Machine, slot: PciSlot, bar: u64, q: u64) {
    m.write_u32(ecam(slot as u8, 0, 16), bar as u32).unwrap();
    m.write_u16(ecam(slot as u8, 0, 4), 6).unwrap();
    m.write_u8(bar + 20, 1).unwrap();
    m.write_u8(bar + 20, 3).unwrap();
    m.write_u32(bar + 8, 1).unwrap();
    m.write_u32(bar + 12, 1).unwrap();
    m.write_u8(bar + 20, 11).unwrap();
    m.write_u16(bar + 22, 0).unwrap();
    m.write_u16(bar + 24, 32).unwrap();
    for (offset, addr) in [(32, q), (40, q + 0x400), (48, q + 0x800)] {
        m.write_u64(bar + offset, addr).unwrap();
    }
    for i in 0..32 {
        let desc = q + 16 * i;
        m.write_u64(desc, q + 0xc00 + i * 8).unwrap();
        m.write_u32(desc + 8, 8).unwrap();
        m.write_u16(desc + 12, 2).unwrap();
        m.write_u16(q + 0x404 + i * 2, i as u16).unwrap();
    }
    m.write_u16(q + 0x402, 32).unwrap();
    m.write_u16(bar + 28, 1).unwrap();
    m.write_u8(bar + 20, 15).unwrap();
    assert_eq!(m.read_u8(bar + 20).unwrap(), 15);
}

fn events(m: &Arm64Machine, q: u64) -> Vec<(u16, u16, i32)> {
    let mem = m.memory();
    (0..read_u16(mem, q + 0x802))
        .map(|i| {
            let entry = q + 0x804 + u64::from(i) * 8;
            assert_eq!(read_u32(mem, entry + 4), 8);
            let addr = q + 0xc00 + u64::from(read_u32(mem, entry)) * 8;
            (
                read_u16(mem, addr),
                read_u16(mem, addr + 2),
                read_u32(mem, addr + 4) as i32,
            )
        })
        .collect()
}

#[test]
fn callbacks_deliver_guest_events_and_wake_only_for_supported_input() {
    let window = NativeWindow::new(false, None, false);
    let mut m = machine(Arc::default(), Some(window.clone()), Default::default(), 0).unwrap();
    let host = Arc::get_mut(&mut m).unwrap();
    configure(host, PciSlot::VirtioInputKeyboard, PCI_MMIO_PA, KEYBOARD);
    configure(
        host,
        PciSlot::VirtioInputTablet,
        PCI_MMIO_PA + BAR_SIZE,
        TABLET,
    );
    let cb = CALLBACKS.get().unwrap();
    let (pointer, key, scroll) = (cb.pointer.unwrap(), cb.key.unwrap(), cb.scroll.unwrap());
    assert!(cb.close.is_some() && cb.resume.is_some());
    let ctx = cb.ctx;
    let seq = || m.wake().current_seq();
    let before = seq();
    // SAFETY: The registered cookie can receive events before attachment.
    unsafe { key(ctx, 4, true) };
    window.attach_machine(&m);
    let mut wheel = RvgWindowScroll {
        struct_size: size_of::<RvgWindowScroll>() as u32,
        dy: 2560,
        dx: 0,
        phase: 0,
        momentum: 0,
        notches_dy: 0,
        notches_dx: 1,
    };
    let short = size_of::<u32>() as u32;
    // SAFETY: A short record lends only its size field. All records outlive the call.
    unsafe {
        key(ctx, u16::MAX, true);
        scroll(ctx, std::ptr::null());
        scroll(ctx, std::ptr::from_ref(&short).cast());
        scroll(ctx, &wheel);
    }
    assert_eq!(seq(), before);
    let mut expected = Vec::new();
    for (usage, code) in [(4, 30), (0x1d, 44), (0x28, 28), (0xe3, 125), (0xe1, 42)] {
        for down in [true, false] {
            let before = seq();
            // SAFETY: The fixture owns this live callback table and cookie.
            unsafe { key(ctx, usage, down) };
            assert_ne!(seq(), before);
            expected.extend([(1, code, i32::from(down)), (0, 0, 0)]);
        }
    }
    assert_eq!(events(&m, KEYBOARD), expected);
    for (x, y, w, h, buttons) in [
        (2, 3, 5, 4, 0xffff_ffff),
        (900, 2, 8, 1, 0),
        (1, 1, 0, 3, 0),
    ] {
        let before = seq();
        // SAFETY: The same live registration accepts guest pixel coordinates.
        unsafe { pointer(ctx, x, y, w, h, buttons) };
        assert_ne!(seq(), before);
    }
    wheel.notches_dy = -3;
    let before = seq();
    // SAFETY: The full scroll record is live for the duration of the call.
    unsafe { scroll(ctx, &wheel) };
    assert_ne!(seq(), before);
    let syn = (0, 0, 0);
    assert_eq!(
        events(&m, TABLET),
        [
            (3, 0, 16383),
            (3, 1, 32767),
            (1, 0x14a, 1),
            (1, 0x110, 1),
            (1, 0x111, 1),
            (1, 0x112, 1),
            syn,
            (3, 0, 32767),
            (3, 1, 0),
            (1, 0x14a, 0),
            (1, 0x110, 0),
            (1, 0x111, 0),
            (1, 0x112, 0),
            syn,
            (3, 0, 0),
            (3, 1, 16383),
            syn,
            (2, 8, -3),
            syn,
        ]
    );
}

#[test]
fn resume_thaws_parked_vcpu_and_is_inert_while_running() {
    let window = NativeWindow::new(false, None, false);
    let m = machine(Arc::default(), Some(window.clone()), Default::default(), 0).unwrap();
    window.attach_machine(&m);
    let cb = CALLBACKS.get().unwrap();
    let control = Arm64ControlHandler::new(m.clone());
    let before = m.wake().current_seq();
    // SAFETY: The native fixture retains a valid callback and live cookie.
    let resume = || unsafe { cb.resume.unwrap()(cb.ctx) };
    resume();
    assert_eq!(m.wake().current_seq(), before);
    write_words(m.memory(), m.config().entry_pc, &[0xd503207f, 0x17ffffff]); // WFI loop
    let runner = Arm64SmpRunner::new(&m, SmpEngineKind::Interpreter).with_realtime(true);
    std::thread::scope(|scope| {
        let worker = scope.spawn(|| runner.run(m.initial_cpu_state(), u64::MAX));
        struct Stop<'a>(&'a Arm64Machine);
        impl Drop for Stop<'_> {
            fn drop(&mut self) {
                self.0.wake().request_stop();
            }
        }
        let _stop = Stop(&m);
        control.vm_pause().unwrap();
        assert_eq!(control.status().state, "paused");
        let before = m.wake().current_seq();
        resume();
        assert_ne!(m.wake().current_seq(), before);
        assert_eq!(control.status().state, "running");
        control.shutdown_force().unwrap();
        worker.join().unwrap().unwrap();
    });
}
