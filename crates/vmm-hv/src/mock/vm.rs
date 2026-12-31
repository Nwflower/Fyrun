use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::ops::Range;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use vmm_contracts::{
    DoorbellMatch, DoorbellToken, Gpa, GsiRoute, HostMapping, HypervisorCaps, IoDirection,
    IrqFdToken, MappingToken, MmioAccess, MsiMessage, NotifierHandle, VcpuExitReason, VmmError,
};

use crate::{HypervisorVm, VcpuHandle};

const PAGE: u64 = 4096;

struct Mapping {
    range: Range<u64>,
    dirty: Option<BTreeSet<u64>>,
}

impl Mapping {
    fn pages(&self, offset: u64, len: u64) -> Result<Range<u64>, VmmError> {
        let end = offset
            .checked_add(len)
            .filter(|&end| end <= self.range.end - self.range.start)
            .ok_or_else(|| VmmError::MemoryMap("sub-range exceeds mapping".into()))?;
        if len == 0 || !offset.is_multiple_of(PAGE) || !len.is_multiple_of(PAGE) {
            return Err(VmmError::MemoryMap(
                "expected nonempty 4 KiB-aligned sub-range".into(),
            ));
        }
        Ok(offset / PAGE..end / PAGE)
    }

    fn dirty_pages(&mut self) -> Result<&mut BTreeSet<u64>, VmmError> {
        self.dirty
            .as_mut()
            .ok_or_else(|| VmmError::MemoryMap("dirty logging disabled".into()))
    }
}

fn unknown_mapping(token: MappingToken) -> VmmError {
    VmmError::MemoryMap(format!("unknown mapping token {}", token.0))
}

fn lock<T>(mutex: &Mutex<T>) -> Result<std::sync::MutexGuard<'_, T>, VmmError> {
    mutex.lock().map_err(|_| VmmError::HypervisorOp {
        op: "mock VM",
        detail: "lock poisoned".into(),
    })
}

/// Deterministic in-memory hypervisor. Each vCPU advances through the script independently.
#[derive(Default)]
pub struct MockHypervisorVm {
    next_token: AtomicU64,
    mappings: Mutex<HashMap<MappingToken, Mapping>>,
    doorbells: Mutex<BTreeMap<u64, (DoorbellMatch, NotifierHandle)>>,
    irqfds: Mutex<HashMap<IrqFdToken, u32>>,
    gsi_routes: Mutex<Vec<GsiRoute>>,
    msi: Mutex<Vec<MsiMessage>>,
    scripted_exits: Arc<[VcpuExitReason]>,
}

impl MockHypervisorVm {
    pub fn with_scripted_exits(exits: Vec<VcpuExitReason>) -> Self {
        Self {
            scripted_exits: exits.into(),
            ..Self::default()
        }
    }

    fn token(&self) -> Result<u64, VmmError> {
        self.next_token
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |n| n.checked_add(1))
            .map(|n| n + 1)
            .map_err(|_| VmmError::Device("mock tokens exhausted".into()))
    }

    /// Simulate guest writes to an aligned sub-range without accessing host memory.
    pub fn mark_dirty(
        &self,
        token: MappingToken,
        offset: u64,
        byte_len: u64,
    ) -> Result<(), VmmError> {
        let mut mappings = lock(&self.mappings)?;
        let mapping = mappings
            .get_mut(&token)
            .ok_or_else(|| unknown_mapping(token))?;
        let pages = mapping.pages(offset, byte_len)?;
        mapping.dirty_pages()?.extend(pages);
        Ok(())
    }

    /// Return the notifiers a guest MMIO write would wake, in registration order.
    /// Scripted exits are already userspace exits and bypass this hardware lookup.
    pub fn matching_doorbells(&self, access: MmioAccess) -> Result<Vec<NotifierHandle>, VmmError> {
        if access.direction != IoDirection::Write || !matches!(access.size, 1 | 2 | 4 | 8) {
            return Ok(Vec::new());
        }
        let data = access.data & (u64::MAX >> ((8 - access.size) * 8));
        Ok(lock(&self.doorbells)?
            .values()
            .filter_map(|(desc, handle)| {
                (desc.gpa == access.gpa
                    && (desc.length == 0 || desc.length == u32::from(access.size))
                    && desc.match_value.is_none_or(|v| v == data))
                .then_some(*handle)
            })
            .collect())
    }

    /// Drain injected MSI messages in delivery order.
    pub fn take_msi(&self) -> Result<Vec<MsiMessage>, VmmError> {
        Ok(std::mem::take(&mut *lock(&self.msi)?))
    }
}

impl HypervisorVm for MockHypervisorVm {
    fn caps(&self) -> HypervisorCaps {
        HypervisorCaps {
            local_apic_emulation: true,
            x2apic_emulation: true,
            dirty_page_tracking: true,
            async_gpa_prefault: false,
            map_gpa_range2: false,
            reset_partition: true,
            tsc_deadline_supported: false,
            doorbell_unique_match_only: false,
            split_irqchip: true,
            max_vcpus: 64,
        }
    }

    fn create_vcpu(&self, vcpu_id: u32) -> Result<VcpuHandle, VmmError> {
        Ok(super::vcpu::create(
            vcpu_id,
            Arc::clone(&self.scripted_exits),
        ))
    }

    unsafe fn map_region(&self, gpa: Gpa, mapping: HostMapping) -> Result<MappingToken, VmmError> {
        let host = mapping.host_ptr as u64;
        let len = mapping.byte_len;
        if host == 0
            || len == 0
            || !(host | gpa.0 | len).is_multiple_of(PAGE)
            || host.checked_add(len).is_none()
        {
            return Err(VmmError::MemoryMap(
                "invalid host address, GPA or length".into(),
            ));
        }
        let end = gpa
            .0
            .checked_add(len)
            .ok_or_else(|| VmmError::MemoryMap("GPA overflow".into()))?;
        let mut mappings = lock(&self.mappings)?;
        if mappings
            .values()
            .any(|m| gpa.0 < m.range.end && m.range.start < end)
        {
            return Err(VmmError::MemoryMap("overlapping GPA mapping".into()));
        }
        let token = MappingToken(self.token()?);
        mappings.insert(
            token,
            Mapping {
                range: gpa.0..end,
                dirty: mapping.track_dirty.then(BTreeSet::new),
            },
        );
        Ok(token)
    }

    fn unmap_region(&self, token: MappingToken) -> Result<(), VmmError> {
        lock(&self.mappings)?
            .remove(&token)
            .ok_or_else(|| unknown_mapping(token))?;
        Ok(())
    }

    fn signal_msi(&self, msg: MsiMessage) -> Result<(), VmmError> {
        lock(&self.msi)?.push(msg);
        Ok(())
    }

    fn set_gsi_routes(&self, routes: &[GsiRoute]) -> Result<(), VmmError> {
        *lock(&self.gsi_routes)? = routes.to_vec();
        Ok(())
    }

    fn register_irqfd(
        &self,
        gsi: u32,
        _notifier: NotifierHandle,
    ) -> Result<Option<IrqFdToken>, VmmError> {
        let token = IrqFdToken(self.token()?);
        lock(&self.irqfds)?.insert(token, gsi);
        Ok(Some(token))
    }

    fn unregister_irqfd(&self, token: IrqFdToken) -> Result<(), VmmError> {
        lock(&self.irqfds)?
            .remove(&token)
            .ok_or_else(|| VmmError::Device(format!("unknown irqfd token {}", token.0)))?;
        Ok(())
    }

    fn register_doorbell(
        &self,
        desc: DoorbellMatch,
        notifier: NotifierHandle,
    ) -> Result<Option<DoorbellToken>, VmmError> {
        if !matches!(desc.length, 0 | 1 | 2 | 4 | 8)
            || desc.match_value.is_some_and(|v| {
                desc.length == 0 || (desc.length < 8 && v >> (8 * desc.length) != 0)
            })
        {
            return Err(VmmError::InvalidConfig(
                "invalid doorbell width or value".into(),
            ));
        }
        let token = DoorbellToken(self.token()?);
        lock(&self.doorbells)?.insert(token.0, (desc, notifier));
        Ok(Some(token))
    }

    fn unregister_doorbell(&self, token: DoorbellToken) -> Result<(), VmmError> {
        lock(&self.doorbells)?
            .remove(&token.0)
            .ok_or_else(|| VmmError::Device(format!("unknown doorbell token {}", token.0)))?;
        Ok(())
    }

    fn query_dirty_bitmap(
        &self,
        token: MappingToken,
        offset: u64,
        byte_len: u64,
        bitmap: &mut [u64],
    ) -> Result<(), VmmError> {
        let mut mappings = lock(&self.mappings)?;
        let mapping = mappings
            .get_mut(&token)
            .ok_or_else(|| unknown_mapping(token))?;
        let pages = mapping.pages(offset, byte_len)?;
        let dirty = mapping.dirty_pages()?;
        let words = (pages.end - pages.start).div_ceil(64) as usize;
        let out = bitmap
            .get_mut(..words)
            .ok_or_else(|| VmmError::MemoryMap("dirty bitmap too small".into()))?;
        out.fill(0);
        dirty.retain(|&page| {
            if !pages.contains(&page) {
                return true;
            }
            let bit = page - pages.start;
            out[(bit / 64) as usize] |= 1 << (bit % 64);
            false
        });
        Ok(())
    }

    fn prefault_region(
        &self,
        token: MappingToken,
        offset: u64,
        byte_len: u64,
    ) -> Result<(), VmmError> {
        lock(&self.mappings)?
            .get(&token)
            .ok_or_else(|| unknown_mapping(token))?
            .pages(offset, byte_len)?;
        Ok(())
    }

    fn reset(&self) -> Result<(), VmmError> {
        Ok(())
    }
}
