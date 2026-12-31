pub(crate) mod intx;
mod pic;

use crate::{Result, device, invalid, lock, topology::IOAPIC, vcpu_loop::Control};
use fyrun_core::bus::DeviceBus;
use fyrun_hypervisor::HypervisorVm;
use fyrun_types::{BusAccessResult as Access, Gpa, IrqSink, MmioHandler, MsiMessage};
use pic::{Pair, Pic, Ports};
use std::io::{Read, Write};
use std::sync::{Arc, Mutex};

const MASK: u64 = 1 << 16;
const LEVEL: u64 = 1 << 15;
const REMOTE: u64 = 1 << 14;
const WRITABLE: u64 = 0xff00_0000_0001_afff;
#[derive(Clone, Copy)]
struct Pin {
    entry: u64,
    sources: u64,
    outstanding: Option<u8>,
}
struct State {
    pic: Pair,
    select: u8,
    id: u8,
    pins: [Pin; 24],
}
impl Default for State {
    fn default() -> Self {
        Self {
            pic: Pair([Pic::new(8), Pic::new(0x70)]),
            select: 0,
            id: 0,
            pins: [Pin {
                entry: MASK,
                sources: 0,
                outstanding: None,
            }; 24],
        }
    }
}

pub struct Interrupts {
    hv: Arc<dyn HypervisorVm>,
    control: Arc<Control>,
    state: Mutex<State>,
}

struct Source {
    irq: Arc<Interrupts>,
    bit: u64,
}
impl IrqSink for Source {
    fn set_gsi_level(&self, gsi: u32, high: bool) -> Result<()> {
        self.irq.line(gsi, self.bit, high)
    }
    fn signal_msi(&self, msg: MsiMessage) -> Result<()> {
        self.irq.msi(msg)
    }
}

impl Interrupts {
    pub(crate) fn install(
        bus: &DeviceBus,
        hv: Arc<dyn HypervisorVm>,
        control: Arc<Control>,
    ) -> Result<Arc<Self>> {
        let irq = Arc::new(Self {
            hv,
            control,
            state: Mutex::default(),
        });
        irq.control
            .routes
            .set(Arc::downgrade(&irq))
            .map_err(|_| device("duplicate IRQ routes"))?;
        bus.register_mmio(Gpa(IOAPIC), 4096, irq.clone())?;
        for (index, base) in [0x20, 0xa0].into_iter().enumerate() {
            bus.register_io(base, 2, Arc::new(Ports(irq.clone(), index)))?;
        }
        Ok(irq)
    }
    /// External wired sources use IDs 32..63. Lower IDs are PCI slots.
    pub fn source(self: &Arc<Self>, id: u8) -> Result<Arc<dyn IrqSink>> {
        if !(32..64).contains(&id) {
            return Err(invalid("external IRQ source outside 32..63"));
        }
        Ok(self.for_slot(id))
    }
    pub(crate) fn for_slot(self: &Arc<Self>, id: u8) -> Arc<dyn IrqSink> {
        Arc::new(Source {
            irq: self.clone(),
            bit: 1u64 << id,
        })
    }
    pub(crate) fn staging(&self) -> Arc<Self> {
        // Only load and inspect state on this copy. No IRQ publication or callbacks.
        Arc::new(Self {
            hv: self.hv.clone(),
            control: self.control.clone(),
            state: Mutex::default(),
        })
    }
    pub(crate) fn com1_level(&self) -> Result<bool> {
        Ok(lock(&self.state)?.pins[4].sources & 1 != 0)
    }
    pub(crate) fn sci_level(&self) -> Result<bool> {
        Ok(lock(&self.state)?.pins[9].sources & 1 != 0)
    }
    pub(crate) fn intx_level(&self, gsi: u32) -> Result<bool> {
        Ok(lock(&self.state)?.pins[gsi as usize].sources
            & (1 << fyrun_devices::PciSlot::Ich9Lpc as u8)
            != 0)
    }
    fn msi(&self, msg: MsiMessage) -> Result<()> {
        self.hv
            .signal_msi(msg)
            .inspect_err(|e| self.control.fail(e.clone()))
    }
    // Serialize delivery with EOI. No bus or device calls under state.
    fn deliver(&self, p: &mut Pin, rising: bool) -> Result<()> {
        let e = p.entry;
        let level = e & LEVEL != 0;
        if e & MASK != 0 || p.sources == 0 || p.outstanding.is_some() || (!level && !rising) {
            return Ok(());
        }
        let msg = MsiMessage {
            address: 0xfee0_0000 | ((e >> 56) << 12) | ((e >> 9) & 4),
            data: e as u32 & 0x7ff | if level { 0xc000 } else { 0 },
        };
        self.msi(msg)?;
        if level {
            p.outstanding = Some(e as u8)
        }
        Ok(())
    }
    fn line(&self, gsi: u32, bit: u64, high: bool) -> Result<()> {
        let mut state = lock(&self.state)?;
        let index = gsi as usize;
        let p = state
            .pins
            .get_mut(index)
            .ok_or_else(|| invalid("invalid IOAPIC pin"))?;
        let was = p.sources != 0;
        if high {
            p.sources |= bit
        } else {
            p.sources &= !bit
        }
        if was || !high {
            return Ok(());
        }
        self.deliver(p, true)?;
        state.pic.edge(index);
        let wake = state.pic.pending();
        drop(state);
        if wake {
            self.control.wake_bsp()?
        }
        Ok(())
    }
    pub fn eoi(&self, vector: u8) -> Result<()> {
        for p in &mut lock(&self.state)?.pins {
            if p.outstanding == Some(vector) {
                p.outstanding = None;
                self.deliver(p, false)?
            }
        }
        Ok(())
    }
    pub fn pending_pic(&self) -> Result<bool> {
        Ok(lock(&self.state)?.pic.pending())
    }
    pub fn acknowledge_pic(&self) -> Result<Option<u8>> {
        Ok(lock(&self.state)?.pic.take())
    }
    pub(crate) fn pic_access(&self, f: impl FnOnce(&mut Pair)) -> Access {
        let res = (|| {
            let mut s = lock(&self.state)?;
            let old = s.pic.pending();
            f(&mut s.pic);
            let wake = !old && s.pic.pending();
            drop(s);
            if wake {
                self.control.wake_bsp()?
            }
            Ok(())
        })();
        self.status(res)
    }
    fn status(&self, res: Result<()>) -> Access {
        if let Err(e) = res {
            self.control.fail(e);
            Access::Fault
        } else {
            Access::Handled
        }
    }
    fn read(&self, o: u64) -> Result<u32> {
        let s = lock(&self.state)?;
        if o == 0 {
            return Ok(s.select.into());
        }
        Ok(match s.select {
            0 | 2 => u32::from(s.id) << 24,
            1 => 0x0017_0011,
            n @ 0x10..=0x3f => {
                let p = s.pins[((n - 16) / 2) as usize];
                let value = p.entry | if p.outstanding.is_some() { REMOTE } else { 0 };
                (value >> (32 * (n & 1))) as u32
            }
            _ => 0,
        })
    }
    pub(crate) fn pit_masked(&self) -> Result<bool> {
        Ok(lock(&self.state)?.pins[2].entry & MASK != 0)
    }
    fn write(&self, o: u64, v: u32) -> Result<()> {
        let mut s = lock(&self.state)?;
        if o == 0 {
            s.select = v as u8;
            return Ok(());
        }
        let masked = s.pins[2].entry & MASK;
        match s.select {
            0 => s.id = (v >> 24) as u8 & 15,
            n @ 0x10..=0x3f => {
                let p = &mut s.pins[((n - 16) / 2) as usize];
                let shift = 32 * (n & 1);
                p.entry =
                    ((p.entry & !((u32::MAX as u64) << shift)) | ((v as u64) << shift)) & WRITABLE;
                if p.entry & LEVEL == 0 {
                    p.outstanding = None;
                }
                self.deliver(p, false)?;
            }
            _ => {}
        }
        if masked != s.pins[2].entry & MASK {
            drop(s);
            self.control.endpoints.signal();
        }
        Ok(())
    }
    pub(crate) fn save(&self, w: &mut dyn Write) -> Result<()> {
        let s = lock(&self.state)?;
        w.write_all(&[s.select, s.id]).map_err(device)?;
        for pic in s.pic.0 {
            w.write_all(&pic.bytes()).map_err(device)?
        }
        for p in s.pins {
            w.write_all(&p.entry.to_le_bytes()).map_err(device)?;
            w.write_all(&p.sources.to_le_bytes()).map_err(device)?;
            w.write_all(&p.outstanding.map_or(256, u16::from).to_le_bytes())
                .map_err(device)?;
        }
        Ok(())
    }
    pub(crate) fn load(&self, r: &mut dyn Read) -> Result<()> {
        use crate::vmstate::bytes;
        let mut s = State::default();
        [s.select, s.id] = bytes(r)?;
        for pic in &mut s.pic.0 {
            *pic = Pic::decode(bytes(r)?).ok_or_else(|| device("invalid PIC"))?
        }
        for p in &mut s.pins {
            p.entry = u64::from_le_bytes(bytes(r)?);
            p.sources = u64::from_le_bytes(bytes(r)?);
            let vector = u16::from_le_bytes(bytes(r)?);
            if vector > 256
                || (vector < 256 && p.entry & LEVEL == 0)
                || p.entry & !WRITABLE != 0
                || s.id > 15
            {
                return Err(device("invalid IOAPIC"));
            }
            p.outstanding = u8::try_from(vector).ok();
        }
        *lock(&self.state)? = s;
        Ok(())
    }
}
impl MmioHandler for Interrupts {
    fn mmio_read(&self, o: u64, d: &mut [u8]) -> Access {
        if !matches!(o, 0 | 16) || d.len() != 4 {
            return Access::Fault;
        }
        self.status(self.read(o).map(|v| d.copy_from_slice(&v.to_le_bytes())))
    }
    fn mmio_write(&self, o: u64, d: &[u8]) -> Access {
        let Ok(b) = d.try_into() else {
            return Access::Fault;
        };
        if !matches!(o, 0 | 16) {
            return Access::Fault;
        }
        self.status(self.write(o, u32::from_le_bytes(b)))
    }
}
