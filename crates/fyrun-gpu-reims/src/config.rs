//! Host resources and immutable construction options for the PCI transport.
use super::BackendFactory;
use fyrun_core::bus::DeviceBus;
use fyrun_hypervisor::HypervisorVm;
use fyrun_memory::GuestMemoryManager;
use fyrun_types::{IrqSink, NotifierHandle};
use std::sync::Arc;

/// The machine owns the control notifier for the lifetime of this transport.
/// On unique-match hosts opt in only if all partition devices coordinate match keys.
#[derive(Default)]
pub struct DoorbellOptions {
    pub control: Option<NotifierHandle>,
    pub allow_unique_match_control: bool,
}

/// Half-open guest physical address interval, in bytes.
pub type GpaRange = std::ops::Range<u64>;

#[derive(Default)]
pub struct ReimsGpuOptions {
    pub timeline: bool,
    /// Immutable PCI expansion ROM, between 1 byte and 16 MiB.
    pub option_rom: Option<Vec<u8>>,
    /// Optional high PCI window. Also enables wide BAR4 when BAR5 is free.
    pub mmio64: Option<GpaRange>,
}

/// Host resources supplied by the machine for one GPU instance.
pub struct ReimsGpuResources {
    pub bus: Arc<DeviceBus>,
    pub mem: Arc<GuestMemoryManager>,
    pub hv: Arc<dyn HypervisorVm>,
    pub irq: Arc<dyn IrqSink>,
    pub bells: DoorbellOptions,
    pub factory: BackendFactory,
}
