//! ARM64 `vmapple` platform: GICv3, Generic Timer, PL011, PL031, PSCI, PCIe, ADT and FDT.
pub mod apple;
pub mod backends;
pub mod codec;
mod codec_pci;
pub mod control;
mod devices;
pub mod gpu;
mod hv_adapter;
pub mod irq;
pub mod layout;
pub mod linux;
pub mod machine;
mod pci_header;
mod pci_validate;
pub mod pcie;
mod peripherals;
pub mod plugin;
mod profile;
mod radio;
#[allow(unsafe_code)]
mod ram;
#[cfg(all(target_arch = "x86_64", any(windows, target_os = "linux")))]
pub mod session;
pub mod snapshot;
pub mod timer;
mod vcpu_plat;

// Public machine interfaces shared by Linux and Apple guest launchers.
pub use apple::{
    adt, aes as apple_aes, aux_dev as vmapple_aux, bdif as vmapple_bdif, boot_video,
    cfg as vmapple_cfg, machine as vmapple_machine, misc as vmapple_misc, pl061,
    rtc as vmapple_rtc, xnu_boot, xnu_payloads,
};
pub use control::Arm64ControlHandler;
#[cfg(all(target_arch = "x86_64", any(windows, target_os = "linux")))]
pub use control::server::Arm64ControlServer;
pub use control::vsock;
pub use gpu::{dylib as gpu_dylib, window as gpu_window};
pub use linux::{fdt, image as linux_image, pl011, pl031 as rtc, psci};

pub use adt::{AdtNode, VmappleAdtConfig, build_vmapple_adt};
pub use devices::{Arm64MachineBackends, NET_MAC};
pub use fdt::{
    FDT_MAGIC, FdtChosen, FdtHeader, build_vmapple_fdt, build_vmapple_fdt_with_chosen, parse_header,
};
pub use fyrun_gpu_native::abi as gpu_abi;
pub use gpu::pci::ReimsGpuEndpoint;
pub use gpu_dylib::{
    NativeArm64GpuLibrary, NativeArm64GpuOptions, NativeArm64ReimsGpuBackend,
    arm64_native_gpu_factory,
};
pub use hv_adapter::Arm64HypervisorVm;
pub use irq::{
    GITS_TRANSLATER_GPA, pci_intx_gsi, pci_intx_intid, pci_requester_id, vmapple_pci_intx_gsi,
};
pub use layout::{Arm64AddressMap, Arm64MachineProfile};
pub use machine::Arm64Machine;
pub use peripherals::{ConsoleConfig, FsExport, UsbPorts};
pub use pl011::Pl011TxSink;
pub use psci::PSCI_VERSION;
pub use xnu_boot::{BootArgs, BootVideo, XnuBootSpec, XnuImage};
pub use xnu_payloads::{XnuBootInfo, XnuPayloads};

use fyrun_types::{Arm64ExecConfig, Gpa, MemoryLayout, VmapplePlatformConfig, VmmError};

pub const GICD_BASE: u64 = 0x0800_0000;
pub const GICD_SIZE: u64 = 0x0001_0000;
pub const ITS_BASE: u64 = 0x0808_0000;
pub const ITS_SIZE: u64 = 0x0002_0000;
pub const GICR_BASE: u64 = 0x080A_0000;
pub const GICR_FRAME_SIZE: u64 = 0x0002_0000;
pub const PL011_BASE: u64 = 0x0900_0000;
pub const PL011_SIZE: u64 = 0x0000_1000;
pub const RTC_BASE: u64 = 0x0901_0000;
pub const RTC_SIZE: u64 = 0x0000_1000;
pub const AUX_BASE: u64 = 0x0A00_0000;
pub const AUX_SIZE: u64 = 0x0003_0000;
pub const ECAM_BASE: u64 = 0x3F00_0000;
pub const ECAM_SIZE: u64 = 0x1000_0000;
pub const PCI_MMIO_BASE: u64 = 0x5000_0000;
pub const PCI_MMIO_SIZE: u64 = 0xB000_0000;
pub const RAM_BASE: u64 = 0x1_0000_0000;
pub const FDT_DEFAULT_OFFSET: u64 = 0x0010_0000;
pub const ENTRY_DEFAULT_OFFSET: u64 = 0x0000_1000;

/// Complete configuration for constructing an [`Arm64Machine`].
#[derive(Clone, Debug)]
pub struct Arm64MachineConfig {
    pub profile: Arm64MachineProfile,
    pub platform: VmapplePlatformConfig,
    pub vcpu_count: u16,
    pub exec_config: Arm64ExecConfig,
    pub cntfrq_hz: u64,
    pub entry_pc: u64,
    pub fdt_pa: u64,
}

impl Arm64MachineConfig {
    pub fn new(ram_base: u64, ram_size: u64) -> Self {
        let aligned_end = ram_base.saturating_add(ram_size);
        let pool_room_base = aligned_end.saturating_add(0x1f_ffff) & !0x1f_ffff;
        Self {
            profile: Arm64MachineProfile::LinuxVirt,
            platform: VmapplePlatformConfig {
                ram_base: Gpa(ram_base),
                ram_size,
                pool_room_base: Gpa(pool_room_base),
                pool_room_size: 0,
                serial_number: "FYRUN0000001".into(),
            },
            vcpu_count: 1,
            exec_config: Arm64ExecConfig::macos_default(),
            cntfrq_hz: timer::DEFAULT_FREQ_HZ,
            entry_pc: ram_base.wrapping_add(ENTRY_DEFAULT_OFFSET),
            fdt_pa: ram_base.wrapping_add(FDT_DEFAULT_OFFSET),
        }
    }

    pub fn with_vcpus(mut self, vcpu_count: u16) -> Self {
        self.vcpu_count = vcpu_count;
        self
    }

    pub fn with_serial(mut self, serial_number: impl Into<String>) -> Self {
        self.platform.serial_number = serial_number.into();
        self
    }

    pub fn with_frequency(mut self, cntfrq_hz: u64) -> Self {
        self.cntfrq_hz = cntfrq_hz;
        self
    }

    pub fn with_pool_room(mut self, base: u64, size: u64) -> Self {
        self.platform.pool_room_base = Gpa(base);
        self.platform.pool_room_size = size;
        self
    }

    pub fn memory_layout(&self) -> Result<MemoryLayout, VmmError> {
        if self.profile == Arm64MachineProfile::Vmapple {
            return Ok(MemoryLayout::vmapple_arm64());
        }
        let layout = MemoryLayout {
            low_ram_limit: 0,
            pci_mmio32_base: PCI_MMIO_BASE,
            pci_mmio32_size: PCI_MMIO_SIZE,
            pcie_ecam_base: ECAM_BASE,
            pcie_ecam_size: ECAM_SIZE,
            high_ram_base: self.platform.ram_base.0,
        };
        layout.validate()?;
        Ok(layout)
    }

    pub fn validate(&self) -> Result<(), VmmError> {
        let apple = self.profile == Arm64MachineProfile::Vmapple;
        let limit = if apple { 32 } else { 64 };
        if self.vcpu_count == 0 || self.vcpu_count > limit {
            return Err(VmmError::InvalidConfig(format!(
                "vcpu_count {} outside 1..={limit}",
                self.vcpu_count
            )));
        }
        if self.platform.ram_size == 0
            || !self.platform.ram_size.is_multiple_of(0x4000)
            || !self.platform.ram_base.0.is_multiple_of(0x4000)
            || (!apple && !self.fdt_pa.is_multiple_of(0x4000))
        {
            return Err(VmmError::InvalidConfig(
                "RAM base, non-zero size and FDT must be 16 KiB aligned".into(),
            ));
        }
        if self.platform.ram_base.0 < PCI_MMIO_BASE + PCI_MMIO_SIZE {
            return Err(VmmError::InvalidConfig(format!(
                "RAM base {:#x} must be at or above {:#x}",
                self.platform.ram_base.0,
                PCI_MMIO_BASE + PCI_MMIO_SIZE
            )));
        }
        if self.cntfrq_hz == 0 {
            return Err(VmmError::InvalidConfig(
                "timer frequency must be non-zero".into(),
            ));
        }
        if self.platform.serial_number.contains('\0') || self.platform.serial_number.len() > 64 {
            return Err(VmmError::InvalidConfig(
                "serial number contains NUL or exceeds 64 bytes".into(),
            ));
        }
        let end = self
            .platform
            .ram_base
            .0
            .checked_add(self.platform.ram_size)
            .ok_or_else(|| VmmError::InvalidConfig("RAM range overflow".into()))?;
        if apple && (self.platform.ram_base.0 != RAM_BASE || end > 1 << 40) {
            return Err(VmmError::InvalidConfig("invalid vmapple RAM range".into()));
        }
        let firmware = apple
            && (vmapple_misc::FW_BASE..vmapple_misc::FW_BASE + vmapple_misc::FW_SIZE)
                .contains(&self.entry_pc);
        if self.entry_pc & 3 != 0
            || (!firmware && !(self.platform.ram_base.0..end).contains(&self.entry_pc))
        {
            return Err(VmmError::InvalidConfig(
                "entry_pc must be 4-byte aligned inside RAM or mapped firmware".into(),
            ));
        }
        if !apple && (self.fdt_pa < self.platform.ram_base.0 || self.fdt_pa >= end) {
            return Err(VmmError::InvalidConfig("fdt_pa must be inside RAM".into()));
        }
        self.memory_layout()?;
        Ok(())
    }
}
