//! PCIe ECAM host bridge with atomic BAR window reconciliation on the lock-free MMIO bus.
use super::irq::{GicIrqSink, pci_requester_id, routed_gsi};
use super::pci_header::{PciHeader, read_header, write_header};
use super::pci_validate;
use crate::gic::GicV3;
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, MutexGuard, Weak};
use vmm_contracts::{BusAccessResult, Gpa, IrqSink, MemoryLayout, MmioHandler, VmmError};
use vmm_core::bus::{BusRegionId, DeviceBus};
use vmm_core::memory::GuestMemoryManager;

pub struct BarTarget {
    pub bar: u8,
    pub base: Option<Gpa>,
    pub size: u64,
    pub handler: Arc<dyn MmioHandler>,
}

pub trait PciEndpoint: Send + Sync {
    fn config_read(&self, offset: u16, width: usize) -> Result<u32, VmmError>;
    fn config_write(&self, offset: u16, width: usize, value: u32) -> Result<(), VmmError>;
    fn bar_targets(&self) -> Result<Vec<BarTarget>, VmmError> {
        Ok(Vec::new())
    }
    fn config_restored_by_codec(&self) -> bool {
        false
    }
}

struct MappedBar {
    id: BusRegionId,
    base: Gpa,
    size: u64,
}

#[derive(Default)]
struct Slots {
    endpoints: BTreeMap<u8, Box<dyn PciEndpoint>>,
    mapped: BTreeMap<(u8, u8), MappedBar>,
}

type StagedHeaders = Option<Vec<(u8, PciHeader)>>;

pub struct PciHost {
    pub(super) sources: Arc<super::irq::IntxSources>,
    pub(super) wake: Arc<crate::smp::VcpuWake>,
    bus: Weak<DeviceBus>,
    mem: Arc<GuestMemoryManager>,
    gic: Arc<GicV3>,
    layout: MemoryLayout,
    slots: Mutex<Slots>,
    staged: Mutex<StagedHeaders>,
}

fn read_headers(slots: &Slots) -> Result<Vec<(u8, PciHeader)>, VmmError> {
    let mut out = Vec::with_capacity(slots.endpoints.len());
    for (&slot_id, slot) in &slots.endpoints {
        out.push((slot_id, read_header(slot.as_ref())?));
    }
    Ok(out)
}

impl PciHost {
    pub fn new(
        bus: &Arc<DeviceBus>,
        mem: Arc<GuestMemoryManager>,
        gic: Arc<GicV3>,
        layout: MemoryLayout,
    ) -> Result<Arc<Self>, VmmError> {
        let host = Arc::new(Self {
            wake: crate::smp::VcpuWake::shared(),
            sources: Arc::default(),
            bus: Arc::downgrade(bus),
            mem,
            gic,
            layout,
            slots: Mutex::default(),
            staged: Mutex::new(None),
        });
        bus.register_mmio(
            Gpa(layout.pcie_ecam_base),
            layout.pcie_ecam_size,
            host.clone(),
        )?;
        Ok(host)
    }

    fn bus(&self) -> Result<Arc<DeviceBus>, VmmError> {
        self.bus
            .upgrade()
            .ok_or_else(|| VmmError::Device("PCI host bus is no longer available".into()))
    }

    fn lock(&self) -> Result<MutexGuard<'_, Slots>, VmmError> {
        self.slots
            .lock()
            .map_err(|_| VmmError::Device("PCI host lock poisoned".into()))
    }

    pub fn attach(&self, slot: u8, endpoint: Box<dyn PciEndpoint>) -> Result<(), VmmError> {
        if slot >= 32 {
            return Err(VmmError::InvalidConfig(format!(
                "PCI slot {slot} out of range"
            )));
        }
        let mut slots = self.lock()?;
        if slots.endpoints.contains_key(&slot) {
            return Err(VmmError::InvalidConfig(format!(
                "PCI slot {slot:#x} already occupied"
            )));
        }
        slots.endpoints.insert(slot, endpoint);
        Ok(())
    }

    pub fn intx_gsi(&self, slot: u8, pin: u8) -> u32 {
        routed_gsi(&self.gic, slot, pin)
    }
    pub fn irq_sink(&self, slot: u8, pin: u8) -> Arc<dyn IrqSink> {
        GicIrqSink::with_wake(
            self.gic.clone(),
            self.intx_gsi(slot, pin),
            pci_requester_id(slot, 0),
            Some(self.wake.clone()),
            (self.gic.v2m().is_some() && slot < 32 && pin < 4)
                .then(|| (self.sources.clone(), 1 << ((slot / 16) * 4 + pin))),
        )
    }

    pub fn intx_sink(&self, slot: u8) -> Arc<dyn IrqSink> {
        self.irq_sink(slot, 0)
    }

    pub fn gic(&self) -> &Arc<GicV3> {
        &self.gic
    }

    fn unmap_all(&self, slots: &mut Slots) -> Result<(), VmmError> {
        let ids: Vec<_> = slots.mapped.values().map(|bar| bar.id).collect();
        self.bus()?.replace_mmio_set(&ids, &[])?;
        slots.mapped.clear();
        Ok(())
    }

    /// Prepare the complete delta while the old snapshot is still dispatchable.
    fn rebuild_mappings(&self, slots: &mut Slots) -> Result<(), VmmError> {
        let mut targets = Vec::new();
        let mut desired = BTreeMap::new();
        let mut insert = Vec::new();
        let mut keys = Vec::new();
        for (&slot, endpoint) in &slots.endpoints {
            for target in endpoint.bar_targets()? {
                let Some(base) = target.base else { continue };
                let key = (slot, target.bar);
                let range = (base, target.size);
                if desired.insert(key, range).is_some() {
                    return Err(VmmError::Device(format!("duplicate PCI BAR {key:?}")));
                }
                if slots
                    .mapped
                    .get(&key)
                    .is_none_or(|old| (old.base, old.size) != range)
                {
                    keys.push(key);
                    insert.push((base, target.size, target.handler.clone()));
                }
                targets.push((slot, target));
            }
        }
        if insert.is_empty() && desired.len() == slots.mapped.len() {
            return Ok(());
        }

        let bus = self.bus()?;
        let other: Vec<_> = bus
            .snapshot()?
            .mmio()
            .entries()
            .iter()
            .filter(|entry| !slots.mapped.values().any(|bar| bar.id == entry.id))
            .map(|entry| (entry.base, entry.size))
            .collect();
        let host: Vec<_> = self
            .mem
            .host_mappings()?
            .into_iter()
            .map(|(_, gpa, mapping)| (gpa, mapping.byte_len))
            .collect();
        pci_validate::validate_targets(&self.layout, &other, &host, &targets)?;

        let unchanged =
            |key: &(u8, u8), bar: &MappedBar| desired.get(key) == Some(&(bar.base, bar.size));
        let remove: Vec<_> = slots
            .mapped
            .iter()
            .filter_map(|(key, bar)| (!unchanged(key, bar)).then_some(bar.id))
            .collect();
        let ids = bus.replace_mmio_set(&remove, &insert)?;
        slots.mapped.retain(|key, bar| unchanged(key, bar));
        for ((key, (base, size, _)), id) in keys.into_iter().zip(insert).zip(ids) {
            slots.mapped.insert(key, MappedBar { id, base, size });
        }
        Ok(())
    }

    pub(crate) fn save_headers(&self) -> Result<Vec<(u8, PciHeader)>, VmmError> {
        let slots = self.lock()?;
        read_headers(&slots)
    }

    fn lock_staged(&self) -> Result<MutexGuard<'_, StagedHeaders>, VmmError> {
        self.staged
            .lock()
            .map_err(|_| VmmError::Device("PCI staged state lock poisoned".into()))
    }

    pub(crate) fn stage_headers(&self, headers: &[(u8, PciHeader)]) -> Result<(), VmmError> {
        let slots = self.lock()?;
        let current: Vec<u8> = slots.endpoints.keys().copied().collect();
        let saved: Vec<u8> = headers.iter().map(|(slot, _)| *slot).collect();
        if current != saved {
            return Err(VmmError::VmState("PCI slot set mismatch on restore".into()));
        }
        *self.lock_staged()? = None;
        for (slot_id, header) in headers {
            let Some(slot) = slots.endpoints.get(slot_id) else {
                return Err(VmmError::VmState(format!(
                    "PCI slot {slot_id:#x} missing on restore"
                )));
            };
            if !slot.config_restored_by_codec() {
                write_header(slot.as_ref(), header)?;
            }
        }
        *self.lock_staged()? = Some(headers.to_vec());
        Ok(())
    }

    pub(crate) fn commit_restored_mappings(&self) -> Result<(), VmmError> {
        let mut slots = self.lock()?;
        if self.lock_staged()?.take().is_none() {
            return Err(VmmError::VmState("PCI headers were not staged".into()));
        }
        self.rebuild_mappings(&mut slots)
    }

    pub(crate) fn vacate_bars(&self) -> Result<(), VmmError> {
        let mut slots = self.lock()?;
        self.unmap_all(&mut slots)
    }

    pub(crate) fn restore_vacated_bars(&self) -> Result<(), VmmError> {
        let mut slots = self.lock()?;
        self.rebuild_mappings(&mut slots)
    }

    pub(crate) fn clear_staged(&self) -> Result<(), VmmError> {
        *self.lock_staged()? = None;
        Ok(())
    }

    fn access(&self, offset: u64, data: &mut [u8], write: bool) -> BusAccessResult {
        let len = data.len();
        if !matches!(len, 1 | 2 | 4)
            || offset
                .checked_add(len as u64)
                .is_none_or(|end| end > self.layout.pcie_ecam_size)
            || !offset.is_multiple_of(len as u64)
        {
            return BusAccessResult::Fault;
        }
        let bus = (offset >> 20) & 0xff;
        let dev = ((offset >> 15) & 31) as u8;
        let func = ((offset >> 12) & 7) as u8;
        let reg = (offset & 0xfff) as u16;
        if bus != 0 || func != 0 {
            if !write {
                data.fill(0xff);
            }
            return BusAccessResult::Handled;
        }
        let Ok(mut slots) = self.lock() else {
            return BusAccessResult::Fault;
        };
        let Some(slot) = slots.endpoints.get(&dev) else {
            data.fill(0xff);
            return BusAccessResult::Handled;
        };
        if !write {
            return match slot.config_read(reg, len) {
                Ok(value) => {
                    data.copy_from_slice(&value.to_le_bytes()[..len]);
                    BusAccessResult::Handled
                }
                Err(_) => BusAccessResult::Fault,
            };
        }
        let mut raw = [0u8; 4];
        raw[..len].copy_from_slice(data);
        let affects_bars = (0x04..0x06).contains(&reg) || (0x10..0x28).contains(&reg);
        let old_header = if affects_bars {
            let Ok(header) = read_header(slot.as_ref()) else {
                return BusAccessResult::Fault;
            };
            Some(header)
        } else {
            None
        };
        if slot
            .config_write(reg, len, u32::from_le_bytes(raw))
            .is_err()
        {
            return BusAccessResult::Fault;
        }
        if let Some(header) = old_header
            && self.rebuild_mappings(&mut slots).is_err()
        {
            // Failed publication never disturbed the old BARs. Only undo config space.
            if let Err(err) = write_header(slots.endpoints[&dev].as_ref(), &header) {
                eprintln!("PCI slot {dev} header rollback failed: {err}");
            }
            return BusAccessResult::Fault;
        }
        BusAccessResult::Handled
    }
}

impl MmioHandler for PciHost {
    fn mmio_read(&self, offset: u64, data: &mut [u8]) -> BusAccessResult {
        self.access(offset, data, false)
    }

    fn mmio_write(&self, offset: u64, data: &[u8]) -> BusAccessResult {
        let mut copy = [0u8; 4];
        if data.len() > copy.len() {
            return BusAccessResult::Fault;
        }
        copy[..data.len()].copy_from_slice(data);
        self.access(offset, &mut copy[..data.len()], true)
    }
}
