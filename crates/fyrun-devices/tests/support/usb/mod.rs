//! Shared RAM and interrupt harness. All commands enter through the BAR.
#![allow(dead_code, unused_imports)]
pub use fyrun_devices::usb::{regs::*, *};
pub use fyrun_types::{
    BusAccessResult as Bus, Gpa, GuestMemory, IrqSink, MmioHandler, MsiMessage, PinnedGuestSlice,
    VmStateCodec, VmmError,
};
pub use std::sync::{Arc, Mutex};

pub const CMD: u64 = 0x1000;
pub const TABLE: u64 = 0x2000;
pub const EVENTS: u64 = 0x3000;
pub const DC: u64 = 0x4000;
pub const IN: u64 = 0x5000;
pub const OUT: u64 = 0x6000;
pub const EP0: u64 = 0x7000;
pub const EP1: u64 = 0x8000;
pub const DATA: u64 = 0x9000;
pub const P8: u64 = PORTSC + 7 * 16;
pub const IOC: u32 = 1 << 5;
pub const ISP: u32 = 4;
pub const IDT: u32 = 1 << 6;
pub const DIR: u32 = 1 << 16;
pub const SLOT: u32 = 1 << 24;
pub const DCI: u32 = 3 << 16;
pub const fn kind(n: u32) -> u32 {
    (n << 10) | 1
}

type Hook = Mutex<Option<Box<dyn FnOnce() + Send>>>;
#[derive(Default)]
pub struct Fabric {
    ram: Mutex<Vec<u8>>,
    pub on_read: Hook,
    pub on_irq: Hook,
    pub gsi: Mutex<Vec<bool>>,
    pub msi: Mutex<Vec<MsiMessage>>,
}
impl Fabric {
    pub fn put(&self, p: u64, data: &[u8]) {
        self.write_gpa(Gpa(p), data).unwrap()
    }
    pub fn bytes<const N: usize>(&self, p: u64) -> [u8; N] {
        let mut data = [0; N];
        self.read_gpa(Gpa(p), &mut data).unwrap();
        data
    }
    pub fn dword(&self, p: u64) -> u32 {
        u32::from_le_bytes(self.bytes(p))
    }
    pub fn qword(&self, p: u64) -> u64 {
        u64::from_le_bytes(self.bytes(p))
    }
    pub fn trb(&self, p: u64, ptr: u64, status: u32, flags: u32) {
        self.put(p, &ptr.to_le_bytes());
        self.put(p + 8, &status.to_le_bytes());
        self.put(p + 12, &flags.to_le_bytes())
    }
    pub fn word(&self, p: u64, w: u32) {
        self.put(p, &w.to_le_bytes())
    }
    pub fn cc(&self, n: u64) -> u32 {
        self.dword(EVENTS + n * 16 + 8) >> 24
    }
    pub fn event(&self, n: u64) -> u32 {
        self.dword(EVENTS + n * 16 + 12)
    }
    pub fn set_address(&self) {
        self.put(DC + 8, &OUT.to_le_bytes());
        self.word(IN + 4, 3);
        self.word(IN + 32, (1 << 27) | (1 << 20));
        self.word(IN + 36, 8 << 16);
        self.word(IN + 68, (64 << 16) | (4 << 3));
        self.put(IN + 72, &(EP0 | 1).to_le_bytes());
    }
    pub fn set_endpoint(&self) {
        self.word(IN + 4, 9);
        self.word(IN + 32, (3 << 27) | (1 << 20));
        self.word(IN + 132, (8 << 16) | (7 << 3));
        self.put(IN + 136, &(EP1 | 1).to_le_bytes());
    }
}
fn range(p: Gpa, len: usize) -> Result<std::ops::Range<usize>, VmmError> {
    let end =
        p.0.checked_add(len as u64)
            .filter(|e| *e <= 0x10000)
            .ok_or_else(|| VmmError::MemoryMap("outside test RAM".into()))?;
    Ok(p.0 as usize..end as usize)
}
impl GuestMemory for Fabric {
    fn ram_size(&self) -> u64 {
        0x10000
    }
    fn read_gpa(&self, p: Gpa, b: &mut [u8]) -> Result<(), VmmError> {
        let hook = self.on_read.lock().unwrap().take();
        if let Some(h) = hook {
            h()
        }
        b.copy_from_slice(&self.ram.lock().unwrap()[range(p, b.len())?]);
        Ok(())
    }
    fn write_gpa(&self, p: Gpa, b: &[u8]) -> Result<(), VmmError> {
        self.ram.lock().unwrap()[range(p, b.len())?].copy_from_slice(b);
        Ok(())
    }
    fn load_u16_atomic(&self, p: Gpa) -> Result<u16, VmmError> {
        let mut b = [0; 2];
        self.read_gpa(p, &mut b)?;
        Ok(u16::from_le_bytes(b))
    }
    fn store_u16_atomic(&self, p: Gpa, v: u16) -> Result<(), VmmError> {
        self.write_gpa(p, &v.to_le_bytes())
    }
    fn pin_range(&self, _: Gpa, _: usize) -> Result<PinnedGuestSlice, VmmError> {
        Err(VmmError::Unsupported("test pin"))
    }
}
impl IrqSink for Fabric {
    fn set_gsi_level(&self, gsi: u32, high: bool) -> Result<(), VmmError> {
        assert_eq!(gsi, 21);
        let hook = self.on_irq.lock().unwrap().take();
        if let Some(h) = hook {
            h()
        }
        self.gsi.lock().unwrap().push(high);
        Ok(())
    }
    fn signal_msi(&self, msg: MsiMessage) -> Result<(), VmmError> {
        let hook = self.on_irq.lock().unwrap().take();
        if let Some(h) = hook {
            h()
        }
        self.msi.lock().unwrap().push(msg);
        Ok(())
    }
}
pub fn new() -> (Arc<XhciController>, Arc<Fabric>) {
    let f = Arc::new(Fabric::default());
    f.ram.lock().unwrap().resize(65536, 0);
    let h = Arc::new(XhciController::new(f.clone(), f.clone(), 21));
    h.config_write(4, 2, 6).unwrap();
    (h, f)
}
pub fn read(h: &XhciController, o: u64) -> u32 {
    let mut b = [0; 4];
    assert_eq!(h.mmio_read(o, &mut b), Bus::Handled);
    u32::from_le_bytes(b)
}
pub fn write(h: &XhciController, o: u64, v: u32) {
    assert_eq!(h.mmio_write(o, &v.to_le_bytes()), Bus::Handled, "{o:x}")
}
pub fn ptr(h: &XhciController, o: u64, v: u64) {
    assert_eq!(h.mmio_write(o, &v.to_le_bytes()), Bus::Handled)
}
pub fn init(h: &XhciController, f: &Fabric) {
    f.trb(TABLE, EVENTS, 64, 0);
    write(h, INTR + 8, 1);
    ptr(h, INTR + 16, TABLE | 63);
    ptr(h, INTR + 24, EVENTS);
    write(h, INTR, 2);
    ptr(h, DCBAAP, DC);
    write(h, CONFIG, 64);
    ptr(h, CRCR, CMD | 1);
    write(h, USBCMD, 5);
}
pub fn reset_p8(h: &XhciController, f: &Fabric) {
    init(h, f);
    h.advance_microframes(400).unwrap();
    write(h, P8, PRC);
    write(h, USBCMD, 0);
    write(h, USBSTS, 24);
    init(h, f);
}
pub fn enumerate(h: &XhciController, f: &Fabric) {
    write(h, P8, 16 | CSC);
    reset_p8(h, f);
    f.set_address();
    f.trb(CMD, 0, 0, kind(9));
    f.trb(CMD + 16, IN, 0, kind(11) | SLOT);
    write(h, DB, 0);
    f.set_endpoint();
    f.trb(CMD + 32, IN, 0, kind(12) | SLOT);
    write(h, DB, 0);
    for n in 0..3 {
        assert_eq!(f.cc(n), 1, "enumeration event {n}")
    }
}
pub fn keyboard() -> (Arc<XhciController>, Arc<Fabric>) {
    let (h, f) = new();
    h.attach_keyboard(8).unwrap();
    enumerate(&h, &f);
    (h, f)
}

pub struct Mock {
    pub log: Arc<Mutex<Vec<String>>>,
    pub speed: UsbSpeed,
    pub reply: UsbResult<usize>,
}
impl Mock {
    fn record(&self, s: &str) -> UsbResult<()> {
        self.log.lock().unwrap().push(s.into());
        Ok(())
    }
}
impl UsbDeviceBackend for Mock {
    fn speed(&self) -> UsbSpeed {
        self.speed
    }
    fn hotplug(&mut self) -> UsbResult<()> {
        self.record("attach")
    }
    fn unplug(&mut self) -> UsbResult<()> {
        self.record("unplug")
    }
    fn reset(&mut self) -> UsbResult<()> {
        self.record("reset")
    }
    fn cancel(&mut self, ep: Option<u8>) -> UsbResult<()> {
        self.record(&format!("cancel {ep:?}"))
    }
    fn control(&mut self, s: [u8; 8], _: &mut [u8]) -> UsbResult<usize> {
        assert_eq!(s[1], 5);
        self.record("address")?;
        Ok(0)
    }
    fn bulk(&mut self, _: u8, _: &mut [u8]) -> UsbResult<usize> {
        Err(UsbError::Stall)
    }
    fn interrupt(&mut self, ep: u8, _: &mut [u8]) -> UsbResult<usize> {
        assert_eq!(ep, 0x81);
        self.record("in")?;
        self.reply
    }
    fn isoch(&mut self, _: u8, _: &mut [u8]) -> UsbResult<usize> {
        Err(UsbError::Stall)
    }
}
