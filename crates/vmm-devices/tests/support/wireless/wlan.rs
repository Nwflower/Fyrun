use super::Radio;
use std::sync::Arc;
use vmm_contracts::{BusAccessResult::Handled, Gpa, GuestMemory, MemoryLayout, MmioHandler};
use vmm_core::memory::GuestMemoryManager;
use vmm_devices::wireless::{ReimsWlan, wire::*};

pub const CFG: u64 = 0x1000;
pub const TX: u64 = 0x2000;
pub const RX: u64 = 0x5000;
pub const REQ: u64 = 0x8000;
pub const EVT: u64 = 0xb000;
pub const BUF: u64 = 0x20000;
pub const DELTA: u64 = 0x60000;
pub struct Rig {
    pub d: ReimsWlan,
    pub m: Arc<GuestMemoryManager>,
    pub b: Arc<Radio>,
}
impl Rig {
    pub fn new() -> Self {
        let m =
            Arc::new(GuestMemoryManager::new_ram(MemoryLayout::linux_default(), 1 << 20).unwrap());
        let b = Arc::new(Radio::default());
        let d = ReimsWlan::new(m.clone(), b.clone(), b.clone(), [2, 3, 4, 5, 6, 7]).unwrap();
        d.config_write(4, 2, 6).unwrap();
        let rig = Self { d, m, b };
        rig.describe(0);
        rig.write(0x14, CFG as u32);
        rig
    }
    pub fn describe(&self, delta: u64) {
        let cfg = CFG + delta;
        self.word(cfg, 1);
        self.word(cfg + 4, 4);
        let sizes = if delta == 0 { WIFI_MIN } else { AWDL_MIN };
        for (i, ring) in [TX, RX, REQ, EVT].into_iter().enumerate() {
            let desc = cfg + 8 + 16 * i as u64;
            self.put(desc, &(ring + delta).to_le_bytes());
            self.word(desc + 8, 16);
            self.word(desc + 12, sizes[i]);
            for j in 0..16 {
                self.put(
                    ring + delta + 128 + 16 * j,
                    &(BUF + delta + 0x4000 * i as u64 + j * 0x100).to_le_bytes(),
                )
            }
        }
    }
    pub fn put(&self, p: u64, data: &[u8]) {
        self.m.write_gpa(Gpa(p), data).unwrap()
    }
    pub fn word(&self, p: u64, v: u32) {
        self.m
            .pin_range(Gpa(p), 4)
            .unwrap()
            .store_u32_release(0, v)
            .unwrap()
    }
    pub fn get(&self, p: u64) -> u32 {
        self.m
            .pin_range(Gpa(p), 4)
            .unwrap()
            .load_u32_acquire(0)
            .unwrap()
    }
    pub fn read(&self, o: u64) -> u32 {
        let mut b = [0; 4];
        assert_eq!(self.d.mmio_read(o, &mut b), Handled);
        u32::from_le_bytes(b)
    }
    pub fn write(&self, o: u64, v: u32) {
        assert_eq!(self.d.mmio_write(o, &v.to_le_bytes()), Handled)
    }
}
