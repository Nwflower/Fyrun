//! Fixed ACPI 2+ image for direct Linux boot, entirely in the legacy BIOS hole.
use super::*;
pub const DIRECT_RSDP: u64 = 0xe0000;

fn checksum(bytes: &mut [u8], offset: usize) {
    bytes[offset] = bytes.iter().fold(0u8, |sum, b| sum.wrapping_sub(*b));
}

fn append(image: &mut Vec<u8>, mut table: Vec<u8>) -> u32 {
    image.resize(image.len().next_multiple_of(16), 0);
    let address = DIRECT_RSDP as u32 + image.len() as u32;
    checksum(&mut table, 9);
    image.extend(table);
    address
}

/// Load at DIRECT_RSDP. The caller supplies the same validated configuration
/// used for the Q35 platform, including PM ports and PCI windows.
pub fn direct_acpi(c: &PlatformConfig) -> Result<Vec<u8>, VmmError> {
    crate::pc::layout::build(c)?;
    let mut image = vec![0; 128];
    image[64..68].copy_from_slice(b"FACS");
    put32(&mut image, 68, 64);
    image[96] = 2;
    let facs = DIRECT_RSDP + 64;
    let dsdt = append(&mut image, dsdt::build(c, dsdt::Mode::Direct)?);
    let mut fixed = fadt::build(c.pm, dsdt);
    put32(&mut fixed, 36, facs as u32);
    put64(&mut fixed, 132, facs);
    let entries = [
        append(&mut image, fixed),
        append(&mut image, madt::build(c.cpu.count()?)),
        append(&mut image, pci::mcfg(c.memory)),
    ];
    let mut root = table(b"XSDT", 1, 36 + 8 * entries.len());
    for (i, addr) in entries.into_iter().enumerate() {
        put64(&mut root, 36 + i * 8, addr.into());
    }
    let xsdt = append(&mut image, root);
    if image.len() > 0x20000 {
        return Err(crate::pc::invalid("direct ACPI exceeds BIOS hole"));
    }
    image[..8].copy_from_slice(b"RSD PTR ");
    image[9..15].copy_from_slice(b"REIMS ");
    image[15] = 2;
    put32(&mut image, 20, 36);
    put64(&mut image, 24, xsdt.into());
    checksum(&mut image[..20], 8);
    checksum(&mut image[..36], 32);
    Ok(image)
}
