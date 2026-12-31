//! OS-agnostic host memory backing trait, aligned allocator, and pure GPA-to-RAM translator.

use std::alloc::{Layout, alloc_zeroed, dealloc};
use std::ptr::NonNull;

use vmm_contracts::{
    AddressRange, AddressRangeKind, AddressSpacePlan, Gpa, HostRegionKind, MemoryLayout, VmmError,
};

/// Standard 4 KiB page alignment for guest memory allocations.
pub const PAGE_SIZE: usize = 4096;

/// Opaque identifier for a mapped guest physical memory region.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct RegionId(pub u64);

/// OS-agnostic host memory backing owned by one or more guest memory regions.
///
/// # Safety
/// Implementors MUST guarantee that:
/// 1. `as_ptr()` returns a non-null pointer valid for reads and writes (per mapping protection)
///    over `[as_ptr() .. as_ptr() + len())` for the entire lifetime of `self`.
/// 2. Neither `as_ptr()` nor `len()` ever changes after construction.
/// 3. The underlying memory tolerates concurrent opaque machine loads/stores
///    (`vmm_contracts::guest_mem_ops`) from multiple threads and guest vCPUs without creating
///    aliasing Rust `&mut [u8]` references.
pub unsafe trait MemoryBacking: Send + Sync {
    fn as_ptr(&self) -> *mut u8;
    fn len(&self) -> usize;
    fn is_empty(&self) -> bool {
        self.len() == 0
    }
    fn host_region_kind(&self) -> HostRegionKind;
    fn backing_offset(&self) -> u64 {
        0
    }
}

/// Pure-Rust zero-initialized aligned host allocation implementing [`MemoryBacking`].
pub struct AlignedBacking {
    ptr: NonNull<u8>,
    len: usize,
    align: usize,
}

// SAFETY: `AlignedBacking` owns a pinned heap allocation for its entire lifetime. Concurrent
// reads/writes through `GuestMemoryManager` route via `guest_mem_ops` opaque loads/stores, never
// creating aliasing `&mut [u8]` references over live guest RAM.
unsafe impl Send for AlignedBacking {}
unsafe impl Sync for AlignedBacking {}

impl AlignedBacking {
    /// Allocates `size` bytes rounded up to `align` (non-zero power of two >= `PAGE_SIZE`).
    pub fn allocate_aligned(size: usize, align: usize) -> Result<Self, VmmError> {
        if size == 0 {
            return Err(VmmError::MemoryMap(
                "backing memory size must be non-zero".into(),
            ));
        }
        if align < PAGE_SIZE || !align.is_power_of_two() {
            return Err(VmmError::MemoryMap(format!(
                "backing alignment {align} must be a power of two >= {PAGE_SIZE}"
            )));
        }
        let aligned = size
            .checked_add(align - 1)
            .map(|v| v & !(align - 1))
            .ok_or_else(|| VmmError::MemoryMap("backing memory size overflow".into()))?;
        let layout = Layout::from_size_align(aligned, align)
            .map_err(|e| VmmError::MemoryMap(format!("invalid backing layout: {e}")))?;
        // SAFETY: `aligned` is non-zero and `align` is a valid power-of-two alignment.
        let raw = unsafe { alloc_zeroed(layout) };
        let ptr = NonNull::new(raw)
            .ok_or_else(|| VmmError::MemoryMap(format!("alloc_zeroed({aligned} bytes) failed")))?;
        Ok(Self {
            ptr,
            len: aligned,
            align,
        })
    }

    pub fn allocate(size: usize) -> Result<Self, VmmError> {
        Self::allocate_aligned(size, PAGE_SIZE)
    }
}

// SAFETY: `AlignedBacking` owns a fixed, non-null, page-aligned allocation valid for `self.len`
// bytes until `Drop`, and never creates Rust `&mut [u8]` references to it.
unsafe impl MemoryBacking for AlignedBacking {
    fn as_ptr(&self) -> *mut u8 {
        self.ptr.as_ptr()
    }

    fn len(&self) -> usize {
        self.len
    }

    fn host_region_kind(&self) -> HostRegionKind {
        HostRegionKind::Anonymous
    }
}

impl Drop for AlignedBacking {
    fn drop(&mut self) {
        if let Ok(layout) = Layout::from_size_align(self.len, self.align) {
            // SAFETY: `self.ptr` came from `alloc_zeroed(layout)` with matching `len`/`align`.
            unsafe { dealloc(self.ptr.as_ptr(), layout) };
        }
    }
}

/// Pure GPA-to-contiguous-RAM-offset translator for any validated [`MemoryLayout`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RamGpaTranslator {
    layout: MemoryLayout,
    ram_bytes: u64,
}

impl RamGpaTranslator {
    pub fn new(layout: MemoryLayout, ram_bytes: u64) -> Result<Self, VmmError> {
        layout.validate()?;
        if ram_bytes == 0 {
            return Err(VmmError::InvalidConfig("ram_bytes must be non-zero".into()));
        }
        Ok(Self { layout, ram_bytes })
    }

    pub fn layout(&self) -> MemoryLayout {
        self.layout
    }

    pub fn ram_bytes(&self) -> u64 {
        self.ram_bytes
    }

    pub fn low_ram_bytes(&self) -> u64 {
        self.ram_bytes.min(self.layout.low_ram_limit)
    }

    pub fn high_ram_bytes(&self) -> u64 {
        self.ram_bytes.saturating_sub(self.low_ram_bytes())
    }

    /// Translates guest range `[gpa..gpa+len)` into a flat RAM backing offset `[0..ram_bytes)`.
    pub fn translate(&self, gpa: Gpa, len: u64) -> Result<u64, VmmError> {
        let gpa_end = gpa.0.checked_add(len).ok_or_else(|| {
            VmmError::MemoryMap(format!("GPA overflow at {:#x} + {:#x}", gpa.0, len))
        })?;
        let low_end = self.low_ram_bytes();
        if low_end > 0 && (gpa.0 < low_end || (len == 0 && gpa.0 == low_end)) {
            if gpa_end <= low_end {
                return Ok(gpa.0);
            }
            return Err(VmmError::MemoryMap(format!(
                "GPA range [{:#x}..{:#x}) crosses low RAM limit {:#x}",
                gpa.0, gpa_end, low_end
            )));
        }

        let high_len = self.high_ram_bytes();
        if high_len > 0 && gpa.0 >= self.layout.high_ram_base {
            let high_end = self
                .layout
                .high_ram_base
                .checked_add(high_len)
                .ok_or_else(|| VmmError::MemoryMap("high RAM end overflow".into()))?;
            if gpa_end <= high_end {
                return Ok(low_end + (gpa.0 - self.layout.high_ram_base));
            }
        }

        Err(VmmError::MemoryMap(format!(
            "GPA range [{:#x}..{:#x}) is unmapped or inside MMIO/ECAM hole",
            gpa.0, gpa_end
        )))
    }

    /// Builds a validated [`AddressSpacePlan`] combining low RAM, MMIO32, ECAM, and high RAM.
    pub fn address_space_plan(&self) -> Result<AddressSpacePlan, VmmError> {
        let mut ranges = Vec::with_capacity(4);
        let low = self.low_ram_bytes();
        if low > 0 {
            ranges.push(AddressRange {
                kind: AddressRangeKind::Ram,
                start: 0,
                size: low,
            });
        }
        ranges.push(AddressRange {
            kind: AddressRangeKind::PciMmio32,
            start: self.layout.pci_mmio32_base,
            size: self.layout.pci_mmio32_size,
        });
        ranges.push(AddressRange {
            kind: AddressRangeKind::PcieEcam,
            start: self.layout.pcie_ecam_base,
            size: self.layout.pcie_ecam_size,
        });
        let high = self.high_ram_bytes();
        if high > 0 {
            ranges.push(AddressRange {
                kind: AddressRangeKind::Ram,
                start: self.layout.high_ram_base,
                size: high,
            });
        }
        let plan = AddressSpacePlan { ranges };
        plan.validate()?;
        Ok(plan)
    }
}
