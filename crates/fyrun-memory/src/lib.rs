//! Guest physical memory, pinned backing regions and lease-aware unmapping.
mod backing;
mod lease;
mod manager;

pub use backing::{AlignedBacking, MemoryBacking, PAGE_SIZE, RamGpaTranslator, RegionId};
pub use lease::RegionLease;
pub use manager::{BarUpdate, GuestMemoryManager, MappingObserver, MappingTransaction};

#[cfg(test)]
mod tests;
