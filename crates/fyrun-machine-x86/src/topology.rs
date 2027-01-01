use crate::{Boot, Result, device, invalid};
use fyrun_core::MachineBlueprint;
use fyrun_devices::{nvme::NVME_BAR0_SIZE, usb::XHCI_BAR0_SIZE, virtio::BAR_SIZE};
use fyrun_host::SharedRegion;
use fyrun_hypervisor::HypervisorVm;
use fyrun_memory::{GuestMemoryManager, MemoryBacking, RamGpaTranslator};
use fyrun_types::{
    AddressRange, AddressRangeKind as Kind, AddressSpacePlan, Gpa, HostRegionKind, MappingToken,
    MemoryLayout, MemoryProt, ReimsGpuBarLayout as Bar, SharedPoolSlice, guest_mem_ops,
};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::Arc;

pub(crate) const IOAPIC: u64 = 0xfec0_0000;
pub(crate) const FOUR_G: u64 = 1 << 32;

#[derive(Clone, Debug)]
pub struct Topology {
    pub(crate) blueprint: MachineBlueprint,
    pub(crate) ram: u64,
    pub(crate) pool: Option<SharedPoolSlice>,
    pub(crate) plan: AddressSpacePlan,
}
impl Topology {
    pub fn new(
        blueprint: MachineBlueprint,
        ram: u64,
        pool: Option<SharedPoolSlice>,
    ) -> Result<Self> {
        let l = blueprint.layout;
        if blueprint != MachineBlueprint::new(l, blueprint.vcpu_count)?
            || ram == 0
            || !ram.is_multiple_of(4096)
            || ram > isize::MAX as u64
            || l.low_ram_limit == 0
            || l.low_ram_limit > FOUR_G
            || l.high_ram_base < FOUR_G
            || l.pcie_ecam_size != 256 * MemoryLayout::MIB
            || !l.pcie_ecam_base.is_multiple_of(l.pcie_ecam_size)
            || l.pcie_ecam_base + l.pcie_ecam_size > FOUR_G
            || l.pci_mmio32_base + l.pci_mmio32_size > FOUR_G
        {
            return Err(invalid("invalid x86 layout, memory size or contract"));
        }
        let mut plan = RamGpaTranslator::new(l, ram)?.address_space_plan()?;
        for start in [IOAPIC, 0xfee0_0000] {
            plan.ranges.push(AddressRange {
                kind: Kind::Reserved,
                start,
                size: 4096,
            });
        }
        if let Some(p) = pool {
            if !p.length.is_multiple_of(SharedPoolSlice::GPA_ALIGN) || p.validate().is_err() {
                return Err(invalid("unaligned pool window"));
            }
            plan.ranges.push(AddressRange {
                kind: Kind::SharedPool,
                start: p.gpa.0,
                size: p.length,
            });
        }
        plan.validate()?;
        Ok(Self {
            blueprint,
            ram,
            pool,
            plan,
        })
    }
    /// Place a shared pool immediately above the last RAM window (at least 4 GiB).
    pub fn with_pool_size(self, bytes: u64) -> Result<Self> {
        if self.pool.is_some() {
            return Err(invalid("shared pool already reserved"));
        }
        let mut end = FOUR_G;
        for r in self.plan.ranges.iter().filter(|r| r.kind == Kind::Ram) {
            end = end.max(r.end()?);
        }
        let base = end
            .checked_next_multiple_of(SharedPoolSlice::GPA_ALIGN)
            .ok_or_else(|| invalid("pool base overflow"))?;
        Self::new(
            self.blueprint,
            self.ram,
            Some(SharedPoolSlice {
                gpa: Gpa(base),
                length: bytes,
            }),
        )
    }
    pub fn pool(&self) -> Option<SharedPoolSlice> {
        self.pool
    }
    pub fn mmio64(&self) -> Option<std::ops::Range<u64>> {
        self.plan
            .ranges
            .iter()
            .find(|r| r.kind == Kind::PciMmio64)
            .map(|r| r.start..r.start + r.size)
    }
    pub fn plan(&self) -> &AddressSpacePlan {
        &self.plan
    }
    pub fn layout(&self) -> MemoryLayout {
        self.blueprint.layout
    }
    pub fn validate_gpu(&self) -> Result<()> {
        self.validate_bars(false)
    }
    pub(crate) fn validate_bars(&self, wireless: bool) -> Result<()> {
        // Place largest first, keeping alignment gaps available to smaller BARs.
        let l = self.layout();
        let mut gaps = vec![(l.pci_mmio32_base, l.pci_mmio32_base + l.pci_mmio32_size)];
        let high_bar2 = self.mmio64().is_some_and(|w| {
            w.start
                .checked_next_multiple_of(Bar::BAR2_REGION_SIZE)
                .and_then(|b| b.checked_add(Bar::BAR2_REGION_SIZE))
                .is_some_and(|end| end <= w.end)
        });
        for size in (!high_bar2)
            .then_some(Bar::BAR2_REGION_SIZE)
            .into_iter()
            .chain([fyrun_gpu_reims::BAR5_SIZE, Bar::BAR4_DOORBELLS_SIZE])
            // Net, four block, two sound, GPU, two input, RNG, vsock, FS and console.
            .chain([BAR_SIZE; 14])
            .chain([NVME_BAR0_SIZE; 2 + fyrun_devices::PciSlot::NVME_EXTRAS.len()])
            .chain([XHCI_BAR0_SIZE, Bar::BAR0_REGISTERS_SIZE])
            .chain(wireless.then_some(fyrun_devices::wireless::BAR_SIZE))
        {
            let Some(i) = gaps
                .iter()
                .position(|&(a, b)| a.next_multiple_of(size) + size <= b)
            else {
                return Err(invalid(
                    "MMIO32 cannot fit aligned GPU and ordinary PCI BARs",
                ));
            };
            let (a, b) = gaps.swap_remove(i);
            let base = a.next_multiple_of(size);
            gaps.extend([(a, base), (base + size, b)]);
        }
        Ok(())
    }
    pub(crate) fn allocate(
        &mut self,
        boot: &Boot<'_>,
        hv: Arc<dyn HypervisorVm>,
    ) -> Result<Memory> {
        let mut images = Vec::new();
        if let Boot::Ovmf { code, vars } = boot {
            let mut end = FOUR_G;
            for (data, prot) in [(*code, MemoryProt::RX), (*vars, MemoryProt::RW)] {
                let size = data.len() as u64;
                if size == 0 || !size.is_multiple_of(4096) {
                    return Err(invalid("empty or unaligned pflash"));
                }
                end = end
                    .checked_sub(size)
                    .ok_or_else(|| invalid("oversized firmware"))?;
                self.plan.ranges.push(AddressRange {
                    kind: Kind::Firmware,
                    start: end,
                    size,
                });
                images.push((end, data, prot));
            }
            self.plan.validate()?;
        }
        let ram = Arc::new(SectionBacking(SharedRegion::new(self.ram as usize)?));
        let mem = Arc::new(GuestMemoryManager::from_layout_and_backing(
            self.layout(),
            ram,
        )?);
        for (base, data, prot) in images {
            let region = SharedRegion::new(data.len())?;
            // SAFETY: Fresh, unpublished section of exactly data.len() writable bytes.
            unsafe { guest_mem_ops::guest_write_bytes(region.as_ptr(), data) };
            mem.map_region_slice(
                Gpa(base),
                Arc::new(SectionBacking(region)),
                0,
                data.len() as u64,
                Kind::Firmware,
                prot,
                false,
            )?;
        }
        let mut owner = Memory {
            hv,
            mem,
            tokens: vec![],
        };
        for (_, base, mut mapping) in owner.mem.host_mappings()? {
            mapping.track_dirty &= owner.hv.caps().dirty_page_tracking;
            // Publish a retention pin before entering the backend, even if it unwinds
            // after partially installing a mapping and before returning a token.
            let pin = std::mem::ManuallyDrop::new(owner.mem.clone());
            // SAFETY: SectionBacking keeps stable pages. The private manager retains
            // all RAM/firmware regions through successful unmap or permanent retention.
            let result = unsafe { owner.hv.map_region(base, mapping) };
            drop(std::mem::ManuallyDrop::into_inner(pin));
            owner.tokens.push(result?);
        }
        Ok(owner)
    }
}

struct SectionBacking(SharedRegion);
// SAFETY: SharedRegion owns a stable mapping until drop. Access is through
// opaque guest operations and never through Rust references to mapped bytes.
unsafe impl MemoryBacking for SectionBacking {
    fn as_ptr(&self) -> *mut u8 {
        self.0.as_ptr()
    }
    fn len(&self) -> usize {
        self.0.len()
    }
    fn host_region_kind(&self) -> HostRegionKind {
        self.0.region_kind()
    }
}

pub(crate) struct Memory {
    pub hv: Arc<dyn HypervisorVm>,
    pub mem: Arc<GuestMemoryManager>,
    tokens: Vec<MappingToken>,
}
impl Memory {
    pub fn unmap(&mut self) -> Result<()> {
        let mut errors = vec![];
        while let Some(token) = self.tokens.pop() {
            let attempt = || {
                catch_unwind(AssertUnwindSafe(|| self.hv.unmap_region(token)))
                    .map_err(|_| device("hypervisor unmap panic"))?
            };
            if let Err(first) = attempt()
                && let Err(second) = attempt()
            {
                // Other Arc owners may keep the partition alive indefinitely.
                std::mem::forget(self.mem.clone());
                errors.push(format!("{token:?}: {first}, retry: {second}"));
            }
        }
        if errors.is_empty() {
            Ok(())
        } else {
            Err(device(errors.join(", ")))
        }
    }
}
impl Drop for Memory {
    fn drop(&mut self) {
        if let Err(e) = self.unmap() {
            eprintln!("{e}")
        }
    }
}
