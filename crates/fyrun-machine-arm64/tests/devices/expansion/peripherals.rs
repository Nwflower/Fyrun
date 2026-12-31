use super::*;
use fyrun_devices::{
    usb::{AudioClass, TouchContact, UsbAudioDevice},
    virtio::{ConsoleBackend, DEVICE, LocalDirFsBackend, NOTIFY, SendOutcome},
};
use fyrun_host::{IpcListener, usb::*};
use fyrun_machine_arm64::platform::{ConsoleConfig, FsExport};
use fyrun_types::VmmError;
use std::sync::{Arc, Mutex};

const FS: u64 = USB + 0x20000;
const CONSOLE: u64 = FS + 0x10000;

#[derive(Default)]
struct Sink(Mutex<Vec<u8>>);
impl ConsoleBackend for Sink {
    fn send(&self, port: u32, data: &[u8]) -> Result<SendOutcome, VmmError> {
        assert_eq!(port, 0);
        self.0.lock().unwrap().extend(data);
        Ok(SendOutcome::Sent)
    }
}

impl Guest {
    fn virtio_tx(&mut self, bar: u64, q: u64, data: &[u8], reply: bool) {
        let mem = RAM_BASE + 0x40000 + (bar - FS);
        for state in [1, 3] {
            self.m.write_u8(bar + 20, state).unwrap();
        }
        self.write(bar + 8, 1);
        self.write(bar + 12, 1);
        self.m.write_u8(bar + 20, 11).unwrap();
        let count = self.m.read_u16(bar + 18).unwrap();
        for i in 0..count {
            self.m.write_u16(bar + 22, i).unwrap();
            self.m.write_u16(bar + 24, 8).unwrap();
            for (reg, off) in [(32, 0), (40, 0x400), (48, 0x800)] {
                self.ptr(bar + reg, mem + u64::from(i) * 4096 + off);
            }
            self.m.write_u16(bar + 28, 1).unwrap();
        }
        self.m.write_u8(bar + 20, 15).unwrap();
        assert_eq!(self.m.read_u8(bar + 20).unwrap(), 15);
        self.put(mem + 0x8000, data);
        self.ptr(q, mem + 0x8000);
        self.write(q + 8, data.len() as u32);
        if reply {
            self.write(q + 12, 0x10001);
            self.ptr(q + 16, mem + 0x9000);
            self.write(q + 24, 4096);
            self.write(q + 28, 2);
        }
        self.m.write_u16(q + 0x402, 1).unwrap();
        self.m.write_u16(bar + NOTIFY + 4, 1).unwrap();
        assert_eq!(self.m.read_u16(q + 0x802).unwrap(), 1);
    }
}
#[test]
fn filesystem_console_trackpad_rollback_after_late_xhci_fault() {
    let sink = Arc::new(Sink::default());
    let mut g = Guest::new(Arm64MachineBackends {
        virtio_fs: Some(FsExport {
            backend: LocalDirFsBackend::new("../../.debug", true).unwrap(),
            tag: "test".into(),
            request_queues: 1,
        }),
        virtio_console: Some(ConsoleConfig {
            backend: sink.clone(),
            ports: 1,
            cols: 80,
            rows: 25,
        }),
        usb_trackpad: true,
        usb_audio: Some(UsbAudioDevice::default()),
        ..Default::default()
    });
    assert_eq!(g.read(ecam(0x13, 0, 0)), 0x105a_1af4);
    assert_eq!(g.read(ecam(0x14, 0, 0)), 0x1043_1af4);
    g.map(PciSlot::VirtioFs, FS);
    g.map(PciSlot::VirtioConsole, CONSOLE);
    assert_eq!(&g.read(FS + DEVICE).to_le_bytes(), b"test");
    assert_eq!(g.read(FS + DEVICE + 36), 1);
    let mut init = [0u32; 14];
    init[..3].copy_from_slice(&[56, 26, 1234]);
    init[10..].copy_from_slice(&[7, 38, 65536, u32::MAX]);
    g.virtio_tx(
        FS,
        RAM_BASE + 0x41000,
        init.map(u32::to_le_bytes).as_flattened(),
        true,
    );
    assert_eq!(g.read(RAM_BASE + 0x49004), 0);
    assert_eq!(g.read(RAM_BASE + 0x49008), 1234);
    assert_eq!(g.read(RAM_BASE + 0x49010), 7);
    g.virtio_tx(CONSOLE, RAM_BASE + 0x51000, b"ARM64", false);
    assert_eq!(*sink.0.lock().unwrap(), b"ARM64");
    assert_eq!(g.enumerate(UsbPorts::TRACKPAD)[10], 0x42);
    let touch = TouchContact {
        id: 3,
        x: 71,
        y: 92,
        tip: true,
        confidence: true,
    };
    g.m.devices()
        .xhci
        .touch(UsbPorts::TRACKPAD, &[touch], true)
        .unwrap();
    let cpu = g.m.initial_cpu_state();
    let bytes = g.m.save_vmstate(&cpu).unwrap();
    let dst = g.interrupt(0, 35);
    g.complete();
    let report = g.get(dst, 35);
    assert_eq!(report[..7], [1, 3, 3, 71, 0, 92, 0]);
    assert_eq!(report[34], 1);
    let console = g.m.devices().virtio_console.clone().unwrap();
    console.console_resize(132, 42).unwrap();
    g.map(PciSlot::VirtioFs, FS + 0x30000);
    let mut bad = bytes.clone();
    let at = bad.windows(4).rposition(|w| w == b"XHC1").unwrap();
    bad[at + 8] ^= 1;
    let e = g.m.restore_vmstate(&bad).unwrap_err();
    assert!(e.to_string().contains("rolled back"), "{e}");
    assert_eq!(g.read(CONSOLE + DEVICE), 132 | 42 << 16);
    assert_eq!(&g.read(FS + 0x30000 + DEVICE).to_le_bytes(), b"test");
    assert_eq!(g.m.restore_vmstate(&bytes).unwrap(), cpu);
    assert_eq!(g.read(CONSOLE + DEVICE), 80 | 25 << 16);
    assert_eq!(&g.read(FS + DEVICE).to_le_bytes(), b"test");
    g.put(dst, &[0; 35]);
    g.interrupt(0, 35);
    assert_eq!(g.get(dst, 35), report);
}

#[test]
fn audio_interface_and_isochronous_output() {
    let mut g = Guest::new(Arm64MachineBackends {
        usb_audio: Some(UsbAudioDevice::new(AudioClass::Uac2, None, None).unwrap()),
        ..Default::default()
    });
    assert_eq!(g.enumerate(UsbPorts::AUDIO)[10], 0x41);
    g.setup([1, 11, 1, 0, 1, 0, 0, 0], &[]);
    g.setup([129, 10, 0, 0, 1, 0, 1, 0], &[]);
    assert_eq!(g.get(BUF, 1), [1]);
    g.put(BUF, &[0x35; 192]);
    g.trb(EP1, BUF, 192, 5, 32);
    g.write(USB + DB + 4, 2);
    g.complete();
    let snap = g.m.save_vmstate(&g.m.initial_cpu_state()).unwrap();
    g.setup([1, 11, 0, 0, 1, 0, 0, 0], &[]);
    g.m.restore_vmstate(&snap).unwrap();
    g.control -= 32;
    g.event -= 16;
    g.put(BUF, &[0]);
    g.setup([129, 10, 0, 0, 1, 0, 1, 0], &[]);
    assert_eq!(g.get(BUF, 1), [1]);
}

const DESCRIPTOR: [u8; 18] = [
    18, 1, 0, 2, 0, 0, 0, 64, 0x36, 0x1b, 0x91, 0, 0, 1, 0, 0, 0, 1,
];
struct Gadget {
    connected: bool,
}
impl HostUsbTransport for Gadget {
    fn speed(&self) -> HostUsbSpeed {
        HostUsbSpeed::Full
    }
    fn hotplug(&mut self) -> HostUsbResult<()> {
        self.connected = true;
        Ok(())
    }
    fn unplug(&mut self) -> HostUsbResult<()> {
        self.connected = false;
        Ok(())
    }
    fn cancel(&mut self, _ep: Option<u8>) -> HostUsbResult<()> {
        Ok(())
    }
    fn reset(&mut self) -> HostUsbResult<()> {
        Ok(())
    }
    fn transfer(&mut self, req: HostUsbTransfer, b: &mut [u8]) -> HostUsbResult<usize> {
        match req {
            HostUsbTransfer::Control([128, 6, 0, 1, 0, 0, 18, 0]) => b.copy_from_slice(&DESCRIPTOR),
            HostUsbTransfer::Control([0, 5 | 9, ..]) => {}
            HostUsbTransfer::Control([128, 8, 0, 0, 0, 0, 1, 0]) => b[0] = 1,
            _ => return Err(HostUsbError::Stall),
        }
        Ok(b.len())
    }
}

#[test]
fn virtual_cable_snapshot_preflight_keeps_live_endpoint() {
    let addr = address("cable");
    let listener = IpcListener::bind(&addr).unwrap();
    thread::scope(|s| {
        let gadget = s.spawn(move || {
            let mut dev = Gadget { connected: true };
            let mut link = VirtualUsbCableGadget::connect(&addr, dev.speed(), &DESCRIPTOR).unwrap();
            let start = Instant::now();
            while dev.connected {
                assert!(start.elapsed() < WAIT);
                if !link.serve_one(&mut dev).unwrap() {
                    thread::sleep(Duration::from_millis(1));
                }
            }
        });
        let cable = VirtualUsbCableHost::accept(&listener, WAIT).unwrap();
        let mut g = Guest::new(Arm64MachineBackends {
            host_usb: Some(Box::new(cable)),
            ..Default::default()
        });
        assert_eq!(g.enumerate(UsbPorts::HOST), DESCRIPTOR);
        let cpu = g.m.initial_cpu_state();
        let err = g.m.save_vmstate(&cpu).unwrap_err();
        assert!(err.to_string().contains("detach USB passthrough"), "{err}");
        g.setup([128, 8, 0, 0, 0, 0, 1, 0], &[]);
        assert_eq!(g.get(BUF, 1), [1]);
        g.m.devices().xhci.unplug(UsbPorts::HOST).unwrap();
        gadget.join().unwrap();
        let bytes = g.m.save_vmstate(&cpu).unwrap();
        assert_eq!(g.m.restore_vmstate(&bytes).unwrap(), cpu);
    });
}
