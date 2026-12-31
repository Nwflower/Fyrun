//! One serialized configuration path. Bus dispatch holds no registry lock.
use crate::{ReimsGpuDevice, Result, device, invalid, lock, vcpu_loop::Control};
use fyrun_core::bus::DeviceBus;
use fyrun_devices::{PciSlot, pc::ResetPort};
use fyrun_memory::GuestMemoryManager;
use fyrun_types::{BusAccessResult as Access, Gpa, IoPortHandler, MemoryLayout, MmioHandler};
use std::{
    collections::BTreeMap,
    sync::{Arc, Mutex, Weak},
};

pub(crate) mod bar_preflight;
pub(crate) mod endpoint_state;
pub(crate) mod endpoint_work;
pub(crate) mod endpoints;
mod function;
pub(crate) mod host_usb;
pub(crate) mod virtio_attach;
pub(crate) mod virtio_exports;
pub(crate) mod vsock;
pub use function::{BarMapper, PciFunction};
enum Function {
    Bridge { slot: PciSlot, command: u16 },
    Device(Box<dyn PciFunction>),
    // True only for a separate scanout BAR. Wide BAR4 owns 0x24 otherwise.
    Gpu(Weak<ReimsGpuDevice>, bool),
}
impl Function {
    fn read(&self, l: MemoryLayout, off: u16, len: usize) -> Result<u32> {
        match self {
            Self::Device(n) => n.config_read(off, len),
            Self::Gpu(g, _) => gpu(g)?.config_read(off, len),
            Self::Bridge { slot, command } => {
                let d = match (slot, off & !3) {
                    (PciSlot::HostBridge, 0) => 0x29c0_8086,
                    (PciSlot::HostBridge, 8) => 0x0600_0000,
                    (PciSlot::HostBridge, 0x60) => l.pcie_ecam_base as u32 | 1,
                    (PciSlot::RootPort, 0) => 0x29c1_8086,
                    (PciSlot::RootPort, 8) => 0x0604_0000,
                    (PciSlot::RootPort, 12) => 1 << 16,
                    (_, 4) => u32::from(*command),
                    _ => 0,
                };
                Ok(d >> (8 * (off & 3)))
            }
        }
    }
    fn write(&mut self, pci: &Pci, off: u16, len: usize, v: u32, scanout: u64) -> Result<Access> {
        match self {
            Self::Device(n) => return n.config_write(&BarMapper { pci, scanout }, off, len, v),
            Self::Gpu(g, _) => {
                let gpu = gpu(g)?;
                if let Err(e) = gpu.config_write(off, len, v) {
                    if let Some(f) = gpu.fault() {
                        return Err(f);
                    }
                    if matches!(e, fyrun_types::VmmError::Device(_)) {
                        return Ok(Access::Fault);
                    }
                    return Err(e);
                }
            }
            Self::Bridge { command, .. } => {
                if off == 4 {
                    *command = v as u16 & 7
                }
            }
        }
        Ok(Access::Handled)
    }
}
fn gpu(g: &Weak<ReimsGpuDevice>) -> Result<Arc<ReimsGpuDevice>> {
    g.upgrade().ok_or_else(|| device("GPU detached"))
}

#[derive(Default)]
struct Registry {
    address: u32,
    lpc_command: u16,
    bar5_probe: bool,
    slots: BTreeMap<u8, Function>,
}
impl Registry {
    // BAR5 maps lazily on scanout open. Reserve its address even while
    // closed, in both programming orders. Keep its sizing probe here so
    // the device always exposes the real address to collision checks.
    fn config(&mut self, pci: &Pci, addr: u64, d: &mut [u8], value: Option<u32>) -> Result<Access> {
        let slot = (addr >> 15) as u8;
        let off = (addr & 4095) as u16;
        let n = d.len();
        if slot == PciSlot::Ich9Lpc as u8 {
            if let Some(v) = value {
                if off == 4 {
                    self.lpc_command = v as u16 & 7;
                }
            } else {
                let word = match off & !3 {
                    0 => 0x2918_8086,
                    4 => u32::from(self.lpc_command),
                    8 => 0x0601_0000,
                    0x40 => u32::from(pci.pm_base) | 1,
                    0x44 => 0x80,
                    _ => 0,
                };
                d.copy_from_slice(&(word >> (8 * (off & 3))).to_le_bytes()[..n]);
            }
            return Ok(Access::Handled);
        }
        let Some(f) = self.slots.get(&slot) else {
            return Ok(Access::Handled);
        };
        let bar5 = matches!(f, Function::Gpu(_, true)) && off & !3 == 0x24;
        let Some(v) = value else {
            let data = if bar5 && self.bar5_probe {
                0xf000_0008u32 >> (8 * (off & 3))
            } else {
                f.read(pci.layout, off, n)?
            };
            d.copy_from_slice(&data.to_le_bytes()[..n]);
            return Ok(Access::Handled);
        };
        let mut scanout = 0;
        if let Some(Function::Gpu(g, true)) = self.slots.get(&(PciSlot::ReimsGraphics as u8)) {
            let gpu = gpu(g)?;
            let current = gpu.config_read(0x24, 4)?;
            if bar5 && n == 4 && v == u32::MAX {
                self.bar5_probe = current != 0;
                return Ok(Access::Handled);
            }
            let enabled = if matches!(f, Function::Gpu(_, true)) && off == 4 {
                v & 2 != 0
            } else {
                gpu.config_read(4, 2)? & 2 != 0
            };
            if current != 0 && enabled {
                let next = if bar5 && usize::from(off) + n == 0x28 {
                    v << (8 * (off & 3))
                } else {
                    current
                };
                scanout = u64::from(next & 0xf000_0000);
                if scanout != 0 && matches!(f, Function::Gpu(_, true)) {
                    let bus = pci
                        .bus
                        .upgrade()
                        .ok_or_else(|| device("PCI bus detached"))?;
                    if bus.snapshot()?.mmio().entries().iter().any(|e| {
                        e.base.0 < scanout + fyrun_gpu_reims::BAR5_SIZE
                            && scanout < e.base.0 + e.size
                    }) {
                        return Ok(Access::Fault);
                    }
                }
            }
        }
        let f = self
            .slots
            .get_mut(&slot)
            .ok_or_else(|| device("PCI slot disappeared"))?;
        let result = f.write(pci, off, n, v, scanout)?;
        if bar5 && result == Access::Handled {
            self.bar5_probe = false
        }
        Ok(result)
    }
}
pub(crate) struct Pci {
    bus: Weak<DeviceBus>,
    layout: MemoryLayout,
    mem: Arc<GuestMemoryManager>,
    control: Arc<Control>,
    registry: Mutex<Registry>,
    reset: Arc<ResetPort>,
    pm_base: u16,
    mmio64: Option<fyrun_devices::pc::Window>,
}
impl Pci {
    pub fn install(
        bus: &Arc<DeviceBus>,
        mem: Arc<GuestMemoryManager>,
        control: Arc<Control>,
        reset: Arc<ResetPort>,
        pm_base: u16,
        mmio64: Option<fyrun_devices::pc::Window>,
    ) -> Result<Arc<Self>> {
        let layout = mem.layout();
        let pci = Arc::new(Self {
            bus: Arc::downgrade(bus),
            layout,
            mem,
            control,
            registry: Mutex::default(),
            reset,
            pm_base,
            mmio64,
        });
        for slot in [PciSlot::HostBridge, PciSlot::RootPort] {
            pci.add(slot, Function::Bridge { slot, command: 0 })?
        }
        bus.register_mmio(
            Gpa(layout.pcie_ecam_base),
            layout.pcie_ecam_size,
            pci.clone(),
        )?;
        bus.register_io(0xcf8, 8, pci.clone())?;
        Ok(pci)
    }
    fn add(&self, slot: PciSlot, f: Function) -> Result<()> {
        let mut r = lock(&self.registry)?;
        let entry = r.slots.entry(slot as u8);
        if let std::collections::btree_map::Entry::Vacant(e) = entry {
            e.insert(f);
            Ok(())
        } else {
            Err(invalid("occupied PCI slot"))
        }
    }
    pub fn ensure_free(&self, slot: PciSlot) -> Result<()> {
        if lock(&self.registry)?.slots.contains_key(&(slot as u8)) {
            return Err(invalid("occupied PCI slot"));
        }
        Ok(())
    }
    // Vacate every old endpoint before replay. A legal snapshot may swap two
    // windows, or move a GPU aperture over a formerly enabled endpoint.
    pub fn unmap_bars(&self) -> Result<()> {
        let bars = BarMapper {
            pci: self,
            scanout: 0,
        };
        for f in lock(&self.registry)?.slots.values_mut() {
            if let Function::Device(d) = f {
                d.unmap_bars(&bars)?;
            }
        }
        Ok(())
    }
    pub fn sync_bars(&self) -> Result<()> {
        let mut r = lock(&self.registry)?;
        let mut scanout = 0;
        if let Some(Function::Gpu(g, true)) = r.slots.get(&(PciSlot::ReimsGraphics as u8)) {
            let gpu = gpu(g)?;
            if gpu.config_read(4, 2)? & 2 != 0 {
                scanout = u64::from(gpu.config_read(0x24, 4)? & 0xf000_0000);
            }
        }
        let bars = BarMapper { pci: self, scanout };
        for f in r.slots.values_mut() {
            if let Function::Device(d) = f {
                d.sync_bars(&bars)?;
            }
        }
        Ok(())
    }
    pub fn graphics(&self, g: &Arc<ReimsGpuDevice>) -> Result<()> {
        self.add(
            PciSlot::ReimsGraphics,
            Function::Gpu(Arc::downgrade(g), g.config_read(0x24, 4)? & 8 != 0),
        )
    }
    pub fn register(&self, manager: &mut fyrun_core::vmstate::VmStateManager) -> Result<()> {
        for f in lock(&self.registry)?.slots.values() {
            if let Function::Device(d) = f {
                let codec = d.codec().ok_or(fyrun_types::VmmError::Unsupported(
                    "PCI function lacks VmStateCodec",
                ))?;
                manager.register(codec)?;
            }
        }
        Ok(())
    }
    pub fn stage_devices(&self, tx: &mut crate::transaction::Transaction) -> Result<()> {
        let registry = lock(&self.registry)?;
        // Resume runs in reverse. Wake the asynchronous GPU only after all
        // fallible host stream and MAC restores have completed.
        let deferred = [PciSlot::ReimsWlan as u8, PciSlot::VirtioGpu as u8];
        for f in deferred
            .iter()
            .filter_map(|slot| registry.slots.get(slot))
            .chain(
                registry
                    .slots
                    .iter()
                    .filter(|(slot, _)| !deferred.contains(slot))
                    .map(|(_, f)| f),
            )
        {
            if let Function::Device(d) = f {
                let live = d.codec().ok_or(fyrun_types::VmmError::Unsupported(
                    "PCI function lacks VmStateCodec",
                ))?;
                let probe = d.staging_with_bars(tx.bars.clone()).ok_or(
                    fyrun_types::VmmError::Unsupported(
                        "PCI restore requires a detached staging codec",
                    ),
                )?;
                tx.add_with_rollback(live, probe, d.rollback_decoder()?)?;
            }
        }
        Ok(())
    }
    pub fn validate_state(&self, data: [u8; 10]) -> Result<()> {
        let [a, b, c, d, lpc, host, h, root, r, probe] = data;
        let has_scanouts = matches!(
            lock(&self.registry)?
                .slots
                .get(&(PciSlot::ReimsGraphics as u8)),
            Some(Function::Gpu(_, true))
        );
        if u32::from_le_bytes([a, b, c, d]) & !0x80ff_fffc != 0
            || lpc | host | root > 7
            || h | r != 0
            || probe > u8::from(has_scanouts)
        {
            return Err(crate::vmstate::state("invalid PCI register state"));
        }
        Ok(())
    }
    pub fn state(&self, load: Option<[u8; 10]>) -> Result<[u8; 10]> {
        let mut r = lock(&self.registry)?;
        if let Some([a, b, c, d, v, .., probe]) = load {
            r.address = u32::from_le_bytes([a, b, c, d]) & 0x80ff_fffc;
            r.lpc_command = u16::from(v & 7);
            r.bar5_probe = probe != 0;
        }
        let mut out = [0; 10];
        out[9] = u8::from(r.bar5_probe);
        out[..4].copy_from_slice(&r.address.to_le_bytes());
        out[4] = r.lpc_command as u8;
        for (i, f) in r.slots.values_mut().enumerate() {
            if let Function::Bridge { command, .. } = f {
                let j = 5 + 2 * i;
                if let Some(b) = load {
                    *command = u16::from_le_bytes([b[j], b[j + 1]]) & 7
                }
                out[j..j + 2].copy_from_slice(&command.to_le_bytes());
            }
        }
        Ok(out)
    }
    fn access(&self, io: bool, offset: u64, d: &mut [u8], write: bool) -> Access {
        let n = d.len();
        if !matches!(n, 1 | 2 | 4) || !offset.is_multiple_of(n as u64) {
            return Access::Fault;
        }
        let mut data = [0; 4];
        data[..n].copy_from_slice(d);
        let value = u32::from_le_bytes(data);
        if !write {
            d.fill(0xff)
        }
        let res = (|| {
            let mut r = lock(&self.registry)?;
            let addr = if !io {
                offset
            } else {
                match (offset, n) {
                    (0, 4) => {
                        if write {
                            r.address = value & 0x80ff_fffc
                        } else {
                            d.copy_from_slice(&r.address.to_le_bytes())
                        }
                        return Ok(Access::Handled);
                    }
                    (4..=7, _) if r.address >> 31 != 0 => {
                        u64::from(r.address & 0x00ff_ff00) << 4
                            | u64::from(r.address & 0xfc)
                            | (offset - 4)
                    }
                    _ => return Ok(Access::Handled),
                }
            };
            if addr >> 20 == 0 && addr & 0x7000 == 0 {
                return r.config(self, addr, d, write.then_some(value));
            }
            Ok(Access::Handled)
        })();
        res.unwrap_or_else(|e| {
            self.control.fail(e);
            Access::Fault
        })
    }
    fn write(&self, io: bool, o: u64, d: &[u8]) -> Access {
        if d.len() > 4 {
            return Access::Fault;
        }
        let mut b = [0; 4];
        b[..d.len()].copy_from_slice(d);
        self.access(io, o, &mut b[..d.len()], true)
    }
}
impl MmioHandler for Pci {
    fn mmio_read(&self, o: u64, d: &mut [u8]) -> Access {
        self.access(false, o, d, false)
    }
    fn mmio_write(&self, o: u64, d: &[u8]) -> Access {
        self.write(false, o, d)
    }
}
impl IoPortHandler for Pci {
    fn io_read(&self, o: u16, d: &mut [u8]) -> Access {
        if o == 1 && d.len() == 1 {
            return self.reset.io_read(0, d);
        }
        self.access(true, o.into(), d, false)
    }
    fn io_write(&self, o: u16, d: &[u8]) -> Access {
        if o == 1 && d.len() == 1 {
            return self.reset.io_write(0, d);
        }
        self.write(true, o.into(), d)
    }
}
