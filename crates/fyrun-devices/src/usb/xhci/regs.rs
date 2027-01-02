//! BAR-relative offsets, 32-byte contexts and independent event rings.
use super::{
    Result,
    controller::{Engine, XhciController},
    event::{EventRing, Interrupter, MAX_SEGMENTS},
    fault,
    pci::XhciPciConfig,
    ring::Trb,
};
pub const USBCMD: u64 = 0x40;
pub const USBSTS: u64 = 0x44;
pub const CRCR: u64 = 0x58;
pub const DCBAAP: u64 = 0x70;
pub const CONFIG: u64 = 0x78;
pub const PORTSC: u64 = 0x440;
pub const INTR: u64 = 0x1020;
pub const DB: u64 = 0x2000;
pub const PR: u32 = 1 << 4;
pub const USB2_RESET_MICROFRAMES: u32 = 400;
pub const CSC: u32 = 1 << 17;
pub const PLC: u32 = 1 << 22;
pub const PRC: u32 = 1 << 21;
pub const WRC: u32 = 1 << 19;
const CHANGE_BITS: u32 = 0x00fe_0000;
pub(super) const EMPTY: u32 = 0x2a0;

#[derive(Clone, Copy)]
pub(in crate::usb) struct Registers {
    pub pci: XhciPciConfig,
    pub cmd: u32,
    pub sts: u32,
    pub cr: u64,
    pub cr_running: bool,
    pub dcbaa: u64,
    pub config: u32,
    pub ports: [[u32; 2]; 14],
    pub mf: u32,
    pub intrs: [Interrupter; 16],
    pub pba: u16,
}
impl Default for Registers {
    fn default() -> Self {
        Self {
            pci: XhciPciConfig::default(),
            cmd: 0,
            sts: 1,
            cr: 0,
            cr_running: false,
            dcbaa: 0,
            config: 0,
            ports: [[EMPTY, 0]; 14],
            mf: 0,
            intrs: [Interrupter::default(); 16],
            pba: 0,
        }
    }
}
fn high(ptr: u64) -> u32 {
    (ptr >> 32) as u32
}
fn set_low(ptr: &mut u64, v: u32) {
    *ptr = (*ptr & !0xffff_ffff) | u64::from(v)
}
fn set_high(ptr: &mut u64, v: u32) {
    *ptr = (*ptr & 0xffff_ffff) | (u64::from(v) << 32)
}

impl Registers {
    pub fn read(&self, o: u64) -> u32 {
        match o {
            0 => 0x0100_0040,
            4 => 0x0e00_1040,
            8 => 15 | (MAX_SEGMENTS.ilog2() << 4),
            0x10 => 0x0008_0001,
            0x14 => DB as u32,
            0x18 => 0x1000,
            0x20 => 0x0200_0402,
            0x24 | 0x34 => 0x2042_5355,
            0x28 => 0x708,
            0x30 => 0x0300_0002,
            0x38 => 0x701,
            USBCMD => self.cmd,
            USBSTS => self.sts,
            0x48 => 1,
            CRCR => u32::from(self.cr_running) << 3,
            DCBAAP => self.dcbaa as u32,
            0x74 => high(self.dcbaa),
            CONFIG => self.config,
            PORTSC..=0x51f => {
                let port = self.ports[((o - PORTSC) / 16) as usize];
                match o & 15 {
                    0 => port[0],
                    4 => port[1],
                    _ => 0,
                }
            }
            0x1000 => self.mf,
            INTR..=0x121f => {
                let i = &self.intrs[((o - INTR) / 32) as usize];
                match o & 31 {
                    0 => i.iman,
                    4 => i.imod,
                    8 => i.size,
                    16 => i.table as u32,
                    20 => high(i.table),
                    24 => i.erdp as u32,
                    28 => high(i.erdp),
                    _ => 0,
                }
            }
            0x3000..=0x30ff => {
                self.intrs[((o - 0x3000) / 16) as usize].vector[((o & 15) / 4) as usize]
            }
            0x3800 => self.pba as u32,
            _ => 0,
        }
    }
    pub fn attached(&mut self, p: usize, speed: u32) {
        self.ports[p][0] = 0x201 | (speed << 10) | if speed == 4 { 2 } else { 7 << 5 };
    }
    fn runtime(&mut self, o: u64, v: u32, ring: &mut EventRing) {
        let i = &mut self.intrs[((o - INTR) / 32) as usize];
        match o & 31 {
            0 => i.iman = (i.iman & 1 & !v) | (v & 2),
            4 => i.imod = v,
            8 => {
                i.size = v & 0xffff;
                if self.cmd & 1 == 0 || !(1..=MAX_SEGMENTS).contains(&(i.size as usize)) {
                    i.reset_ring();
                    *ring = EventRing::default();
                }
            }
            16 => {
                set_low(&mut i.table, v & !63);
                *ring = EventRing::default();
                i.reset_ring()
            }
            20 => {
                set_high(&mut i.table, v);
                *ring = EventRing::default();
                i.reset_ring()
            }
            // With segments in different 4 GiB windows, the low dword
            // alone can name an unrelated TRB. Commit both halves together.
            24 if ring.spans_high_words() => ring.erdp_low = Some(v),
            24 => i.write_dequeue_low(v),
            28 => {
                set_high(&mut i.erdp, v);
                if let Some(low) = ring.erdp_low.take() {
                    i.write_dequeue_low(low);
                }
            }
            _ => {}
        }
        if i.update() {
            self.sts |= 8
        }
    }
}

impl Engine {
    pub(super) fn change(&mut self, hc: &XhciController, p: usize, bits: u32) -> Result<()> {
        let sc = &mut self.regs.ports[p][0];
        // xHCI 4.19.2: PSCEG is the OR of a port's change bits. Latch
        // every cause, but only notify on the transition from none to some.
        let rising = *sc & CHANGE_BITS == 0;
        *sc |= bits;
        if rising && self.regs.cmd & 1 != 0 {
            self.regs.sts |= 16;
            self.event(
                hc,
                0,
                Trb {
                    ptr: ((p + 1) as u64) << 24,
                    status: 1 << 24,
                    flags: 34 << 10,
                },
            )?;
        }
        Ok(())
    }
    fn port(&mut self, hc: &XhciController, o: u64, v: u32) -> Result<()> {
        let p = ((o - PORTSC) / 16) as usize;
        if o & 15 == 4 {
            self.regs.ports[p][1] = v & if p < 7 { 0x1ffff } else { 0xf000_ffff }
        }
        if o & 15 != 0 {
            return Ok(());
        }
        let sc = &mut self.regs.ports[p][0];
        *sc &= !(v & (CHANGE_BITS | 2));
        *sc = (*sc & !0x0e00_0000) | (v & 0x0e00_0000);
        let resume = v & 0x101e0 == 0x10000 && *sc & 0x1e1 == 0x61;
        if v & 0x10000 != 0 {
            *sc = (*sc & !0x1e0) | (v & 0x1e0)
        }
        if resume {
            self.change(hc, p, PLC)?;
            return Ok(());
        }
        let warm = p < 7 && v >> 31 != 0;
        if (warm || v & PR != 0)
            && let Some(d) = &mut self.devices[p]
        {
            if self.reset_remaining[p] > 0 {
                return Ok(());
            }
            let backend = d.backend();
            backend
                .cancel(None)
                .and_then(|()| backend.reset())
                .map_err(|_| fault("USB reset failed"))?;
            if p >= 7 {
                self.reset_remaining[p] = USB2_RESET_MICROFRAMES;
                *sc = (*sc & !(0x1e0 | 2)) | PR;
            } else {
                *sc = (*sc & !0x1e0) | 2;
                self.change(hc, p, if warm { WRC | PRC } else { PRC })?;
            }
        }
        Ok(())
    }
    pub(super) fn write(&mut self, hc: &XhciController, o: u64, v: u32) -> Result<()> {
        let r = &mut self.regs;
        match o {
            USBCMD => {
                if v & 2 != 0 {
                    return self.reset();
                }
                if r.sts & 0x1000 != 0 {
                    return Err(fault("HCRST required"));
                }
                // No controller-local S3 image. Force the driver to rebuild its rings.
                if v & 0x100 != 0 {
                    r.sts &= !0x400;
                }
                if v & 0x200 != 0 {
                    r.sts |= 0x400;
                }
                r.cmd = v & 0xd;
                r.sts = (r.sts & !1) | (!v & 1);
                if v & 1 == 0 {
                    self.commands_pending = false;
                    r.cr_running = false
                }
            }
            USBSTS => r.sts &= !(v & 0x41c),
            CRCR if !r.cr_running => set_low(&mut r.cr, v & !62),
            CRCR if v & 6 != 0 => {
                self.commands_pending = false;
                r.cr_running = false;
                let ptr = r.cr & !15;
                self.event(
                    hc,
                    0,
                    Trb {
                        ptr,
                        status: 24 << 24,
                        flags: 33 << 10,
                    },
                )?;
            }
            0x5c if !r.cr_running => set_high(&mut r.cr, v),
            DCBAAP => set_low(&mut r.dcbaa, v & !63),
            0x74 => set_high(&mut r.dcbaa, v),
            CONFIG => r.config = (v & 255).min(64),
            PORTSC..=0x51f => self.port(hc, o, v)?,
            INTR..=0x121f => r.runtime(o, v, &mut self.rings[((o - INTR) / 32) as usize]),
            DB..=0x2100 => {
                if r.cmd & 1 == 0 || !r.pci.bus_master_enabled() {
                    return Err(fault("doorbell disabled"));
                }
                let slot = ((o - DB) / 4) as u8;
                match (slot, v) {
                    (0, 0) => self.commands(hc)?,
                    (1..=64, 1..=31) => self.transfer(hc, slot, v as u8)?,
                    _ => return Err(fault("invalid doorbell")),
                }
            }
            0x3000..=0x30ff => {
                let w = ((o & 15) / 4) as usize;
                r.intrs[((o - 0x3000) / 16) as usize].vector[w] = if w == 3 { v & 1 } else { v };
            }
            _ => {}
        }
        Ok(())
    }
}
