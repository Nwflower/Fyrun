//! Deterministic Q35 firmware and port devices. Bus offsets are relative to each mapping.
#![deny(unsafe_code)]

mod acpi;
pub mod bluetooth_nvram;
mod config;
mod debugcon;
pub mod fw_cfg;
pub mod hda;
pub mod layout;
mod pm;
pub mod routing;
pub mod smbios;
pub mod smc;
mod state;

pub use acpi::direct::{DIRECT_RSDP, direct_acpi};
pub use config::*;
pub use debugcon::DebugCon;
use fyrun_types::VmmError;
pub use pm::{AcpiPm, ResetPort};

pub trait VirtualClock: Send + Sync {
    fn now_ns(&self) -> u64;
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PlatformEvent {
    PowerOff,
    Reset,
}

pub trait PlatformEventSink: Send + Sync {
    fn signal(&self, event: PlatformEvent) -> Result<(), VmmError>;
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FirmwareTables {
    pub catalog: fw_cfg::Catalog,
    pub layout: layout::Layout,
}

pub fn build_firmware_tables(config: &PlatformConfig) -> Result<FirmwareTables, VmmError> {
    firmware_tables(config, None)
}

/// Select Apple SMBIOS and Darwin-specific AML without changing the caller's Q35 config.
/// The profile supplies product, UUID and processor type in place of the legacy fields.
pub fn build_apple_firmware_tables(
    config: &PlatformConfig,
    profile: &smbios::AppleProfile,
) -> Result<FirmwareTables, VmmError> {
    firmware_tables(config, Some(profile))
}

fn firmware_tables(
    config: &PlatformConfig,
    apple: Option<&smbios::AppleProfile>,
) -> Result<FirmwareTables, VmmError> {
    let layout = layout::build(config)?;
    let mut catalog = fw_cfg::Catalog::new(config)?;
    catalog.add_file("etc/e820", layout.e820_bytes(), false)?;
    if layout.reserved_end != 0 {
        catalog.add_file(
            "etc/reserved-memory-end",
            layout.reserved_end.to_le_bytes().to_vec(),
            false,
        )?;
    }
    acpi::build(config, &mut catalog, apple.is_some())?;
    smbios::build(config, &layout, &mut catalog, apple)?;
    Ok(FirmwareTables { catalog, layout })
}

fn invalid(msg: &str) -> VmmError {
    VmmError::InvalidConfig(msg.into())
}
