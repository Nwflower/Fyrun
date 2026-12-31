//! SMBIOS firmware-installable entry points and structure stream.
mod anchor;
mod apple;
mod cpu;
mod encode;
mod memory;
mod system;
use super::{PlatformConfig, fw_cfg::Catalog, layout::Layout};
pub use anchor::{EntryPoint, install};
pub use apple::{AppleModel, AppleProfile};
use encode::Tables;
use vmm_contracts::VmmError;

pub(super) fn build(
    c: &PlatformConfig,
    layout: &Layout,
    catalog: &mut Catalog,
    apple: Option<&AppleProfile>,
) -> Result<(), VmmError> {
    let mut t = Tables::default();
    system::build(c, &mut t, apple)?;
    cpu::build(c.cpu, &mut t, apple.is_some())?;
    memory::build(c, layout, &mut t, apple.is_some())?;
    t.add(32, 0x2000, vec![0; 11], &[])?;
    if apple.is_some() {
        apple::oem_records(&mut t, c.cpu.count()?)?;
    } else if let Some(ty) = c.apple_processor_type {
        let mut record = vec![0; 6];
        record[4..].copy_from_slice(&ty.to_le_bytes());
        t.add(131, 0x8300, record, &[])?;
    }
    t.add(127, 0x7f00, vec![0; 4], &[])?;
    let anchor = anchor::template(c.smbios, c.smbios_address, &t)?;
    catalog.add_file("etc/smbios/smbios-anchor", anchor, false)?;
    catalog.add_file("etc/smbios/smbios-tables", t.bytes, false)
}
