//! All device helpers use the ECAM, BAR and guest RAM paths above 4 GiB.
use crate::common::*;
use fyrun_devices::{PciSlot, usb::regs::*};
use fyrun_host::IpcAddress;
use fyrun_machine_arm64::{
    Arm64Machine,
    platform::{Arm64MachineBackends, UsbPorts},
};
use fyrun_types::{Gpa, GuestMemory};
use std::{
    thread,
    time::{Duration, Instant},
};

const USB: u64 = PCI_MMIO_BASE;
const COMMAND: u64 = DATA_PA;
const EVENTS: u64 = COMMAND + 0x2000;
const CTX: u64 = COMMAND + 0x4000;
const EP0: u64 = COMMAND + 0x6000;
const EP1: u64 = COMMAND + 0x7000;
const BUF: u64 = COMMAND + 0x8000;
const SLOT: u32 = 1 << 24;
const WAIT: Duration = Duration::from_secs(6);

fn address(tag: &str) -> IpcAddress {
    let name = format!("arm64-{tag}-{}", std::process::id());
    #[cfg(windows)]
    {
        IpcAddress::local(&name).unwrap()
    }
    #[cfg(target_os = "linux")]
    {
        IpcAddress::UnixSocket(std::path::Path::new("../../.debug").join(name))
    }
}

#[track_caller]
fn wait(mut f: impl FnMut() -> bool) {
    let start = Instant::now();
    while !f() {
        assert!(start.elapsed() < WAIT, "device completion timed out");
        thread::sleep(Duration::from_millis(1));
    }
}
struct Guest {
    m: Arm64Machine,
    control: u64,
    event: u64,
}
impl Guest {
    fn new(backends: Arm64MachineBackends) -> Self {
        let config = Arm64MachineConfig::new(RAM_BASE, 16 << 20);
        let m = Arm64Machine::new_with_backends(config, backends).unwrap();
        let mut g = Self {
            m,
            control: EP0,
            event: EVENTS,
        };
        g.map(PciSlot::Xhci, USB);
        g
    }
    fn map(&mut self, slot: PciSlot, bar: u64) {
        self.write(ecam(slot as u8, 0, 16), bar as u32);
        self.write(ecam(slot as u8, 0, 4), 6);
    }
    fn write(&mut self, p: u64, v: u32) {
        self.m.write_u32(p, v).unwrap();
    }
    fn ptr(&mut self, p: u64, v: u64) {
        self.m.write_u64(p, v).unwrap();
    }
    fn read(&mut self, p: u64) -> u32 {
        self.m.read_u32(p).unwrap()
    }
    fn put(&self, p: u64, b: &[u8]) {
        self.m.memory().write_gpa(Gpa(p), b).unwrap();
    }
    fn get(&self, p: u64, n: usize) -> Vec<u8> {
        let mut bytes = vec![0; n];
        self.m.memory().read_gpa(Gpa(p), &mut bytes).unwrap();
        bytes
    }
    fn trb(&mut self, p: u64, addr: u64, n: u32, kind: u32, bits: u32) {
        self.ptr(p, addr);
        self.write(p + 8, n);
        self.write(p + 12, (kind << 10) | bits | 1);
    }
    fn complete(&mut self) {
        wait(|| {
            self.m.service_peripherals().unwrap();
            self.read(self.event + 12) & 1 != 0
        });
        assert_eq!(self.read(self.event + 8) >> 24, 1, "event {:x}", self.event);
        self.event += 16;
    }
    fn enumerate(&mut self, port: u8) -> Vec<u8> {
        let reg = USB + PORTSC + 16 * u64::from(port - 1);
        assert_eq!(self.read(reg) & 1, 1);
        self.write(reg, 16 | CSC);
        self.ptr(COMMAND + 0x1000, EVENTS);
        self.write(COMMAND + 0x1008, 64);
        self.write(USB + INTR + 8, 1);
        for (offset, addr) in [
            (INTR + 16, COMMAND + 0x1000),
            (INTR + 24, EVENTS),
            (DCBAAP, COMMAND + 0x3000),
            (CRCR, COMMAND | 1),
        ] {
            self.ptr(USB + offset, addr);
        }
        self.write(USB + CONFIG, 64);
        self.write(USB + USBCMD, 5);
        self.m.devices().xhci.advance_microframes(400).unwrap();
        self.write(reg, 1 << 21);
        self.write(USB + USBCMD, 0);
        self.write(USB + 0x44, 24);
        self.ptr(USB + INTR + 16, COMMAND + 0x1000);
        self.ptr(USB + INTR + 24, EVENTS);
        self.write(USB + USBCMD, 5);
        self.ptr(COMMAND + 0x3008, COMMAND + 0x5000);
        self.write(CTX + 4, 3);
        self.write(CTX + 32, 1 << 27 | 1 << 20);
        self.write(CTX + 36, u32::from(port) << 16);
        self.write(CTX + 68, 64 << 16 | 4 << 3);
        self.ptr(CTX + 72, EP0 | 1);
        self.trb(COMMAND, 0, 0, 9, 0);
        self.trb(COMMAND + 16, CTX, 0, 11, SLOT);
        self.write(USB + DB, 0);
        self.complete();
        self.complete();
        if port != UsbPorts::HOST {
            let (dci, ty, size) = if port == UsbPorts::AUDIO {
                (2u32, 1, 192)
            } else {
                (3, 7, 64)
            };
            let p = CTX + 32 * u64::from(dci + 1);
            self.write(CTX + 4, 1 | (1 << dci));
            self.write(CTX + 32, dci << 27 | 1 << 20);
            self.write(p + 4, size << 16 | ty << 3);
            self.ptr(p + 8, EP1 | 1);
            self.trb(COMMAND + 32, CTX, 0, 12, SLOT);
            self.write(USB + DB, 0);
            self.complete();
        }
        self.setup([128, 6, 0, 1, 0, 0, 18, 0], &[]);
        let descriptor = self.get(BUF, 18);
        assert_eq!(&descriptor[..2], &[18, 1]);
        self.setup([0, 9, 1, 0, 0, 0, 0, 0], &[]);
        descriptor
    }
    fn setup(&mut self, setup: [u8; 8], data: &[u8]) {
        let len = u32::from(setup[6]);
        let input = setup[0] & 128 != 0;
        let trt = if len == 0 { 0 } else { 2 + u32::from(input) };
        self.trb(
            self.control,
            u64::from_le_bytes(setup),
            8,
            2,
            64 | trt << 16,
        );
        self.control += 16;
        if len != 0 {
            if !input {
                self.put(BUF, data);
            }
            self.trb(self.control, BUF, len, 3, u32::from(input) << 16);
            self.control += 16;
        }
        self.trb(self.control, 0, 0, 4, 32 | u32::from(!input) << 16);
        self.control += 16;
        self.write(USB + DB + 4, 1);
        self.complete();
    }
    fn hci(&mut self, op: u8, p: &[u8]) {
        let mut cmd = vec![op, 32, p.len() as u8];
        cmd.extend(p);
        self.setup([32, 0, 0, 0, 0, 0, cmd.len() as u8, 0], &cmd);
    }
    fn interrupt(&mut self, n: u64, len: u32) -> u64 {
        let dst = BUF + 0x400 + n * 256;
        self.trb(EP1 + n * 16, dst, len, 1, 32);
        self.write(USB + DB + 4, 3);
        dst
    }
}
mod wireless;

mod peripherals;
