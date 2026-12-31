//! Q35 assembly, boot, execution and stopped-machine migration.
mod boot;
mod control;
mod cpu_state;
mod gpu;
mod irq;
mod isa;
mod machine;
mod pci;
mod platform_wire;
mod plugin;
mod topology;
mod transaction;
mod vcpu_loop;
mod vmstate;
mod wireless;

/// In-memory Linux and Android boot media.
pub mod boot_media {
    pub use crate::boot::bootconfig::*;
    pub use crate::boot::cloud_init::*;
    pub use crate::boot::{bootconfig, cloud_init};
}

pub use boot::Boot;
#[cfg(all(windows, target_arch = "x86_64"))]
pub use boot::cpuid::default_whp_cpuid_policy;
pub use control::{ControlServer, MachineControlHandle};
pub use gpu::{NativeGpuOptions, NativeReimsGpuBackend, native_gpu_factory};
pub use irq::Interrupts;
pub use machine::Machine;
pub use pci::bar_preflight::BarPreflight;
pub use pci::host_usb::{
    HostUsbDeviceAdapter, USB_AUDIO_PORT, USB_HOST_PORT, USB_SUPER_PORT, USB_TRACKPAD_PORT,
};
pub use pci::virtio_attach::MachineBuilder;
pub use pci::virtio_exports::{ConsoleConfig, DaxWindow};
pub use pci::vsock::VsockPort;
pub use pci::{BarMapper, PciFunction};
pub use platform_wire::PlatformOptions;
pub use plugin::{PluginBridge, PluginSpec};
pub use topology::Topology;
pub use vmm_devices::virtio::GpuBackendKind;
pub use vmm_gpu_native::abi::x86 as gpu_abi;
use vmm_gpu_native::stream as gpu_stream;
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
pub use vmm_hv_kvm::probe as probe_kvm;
pub use vmm_reims_gpu::{BackendFactory, DoorbellOptions, ReimsGpu as ReimsGpuDevice};
pub use vmm_runtime::{HostAudioBackend, HostNetBackend, HostRngBackend};
pub use wireless::{BT_PORT, HostBtAdapter, HostWlanAdapter};

use std::sync::{Mutex, MutexGuard};
use vmm_contracts::{MemoryLayout, VmmError};
use vmm_core::MachineBlueprint;

type Result<T> = std::result::Result<T, VmmError>;
fn invalid(why: &str) -> VmmError {
    VmmError::InvalidConfig(why.into())
}
fn device(why: impl ToString) -> VmmError {
    VmmError::Device(why.to_string())
}
fn lock<T>(m: &Mutex<T>) -> Result<MutexGuard<'_, T>> {
    m.lock().map_err(|_| device("machine lock poisoned"))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum X86GuestProfile {
    MacOsQ35,
    LinuxUefi,
    LinuxGpu,
    AndroidX86,
}
impl X86GuestProfile {
    pub fn blueprint(self, vcpu_count: u16) -> Result<MachineBlueprint> {
        MachineBlueprint::new(
            match self {
                Self::MacOsQ35 | Self::LinuxGpu => MemoryLayout::macos_q35(),
                Self::LinuxUefi | Self::AndroidX86 => MemoryLayout::linux_default(),
            },
            vcpu_count,
        )
    }
}
