mod aml;
mod darwin;
pub mod direct;
mod dsdt;
mod encode;
mod fadt;
mod loader;
mod madt;
mod pci;
mod prt;

use super::{PlatformConfig, fw_cfg::Catalog};
use encode::{put32, put64, table};
use loader::{Loader, RSDP, TABLES};
use vmm_contracts::VmmError;

struct Image {
    tables: Vec<u8>,
    loader: Loader,
}
impl Image {
    fn append(&mut self, bytes: Vec<u8>, pointers: &[(u32, u8)]) -> u32 {
        let start = self.tables.len().next_multiple_of(8);
        self.tables.resize(start, 0);
        let start = start as u32;
        for &(offset, width) in pointers {
            self.loader.pointer(TABLES, start + offset, width);
        }
        self.loader
            .checksum(TABLES, start + 9, start, bytes.len() as u32);
        self.tables.extend(bytes);
        start
    }
    fn root(&mut self, entries: &[u32], width: u8) -> u32 {
        let id = if width == 4 { b"RSDT" } else { b"XSDT" };
        let mut data = table(id, 1, 36 + entries.len() * usize::from(width));
        let mut pointers = Vec::new();
        for (i, &entry) in entries.iter().enumerate() {
            let at = 36 + i * usize::from(width);
            put32(&mut data, at, entry);
            pointers.push((at as u32, width));
        }
        self.append(data, &pointers)
    }
}

pub(super) fn build(
    c: &PlatformConfig,
    catalog: &mut Catalog,
    apple: bool,
) -> Result<(), VmmError> {
    // FACS at offset zero inherits the allocation's 64-byte alignment. It has no checksum.
    let mut facs = vec![0; 64];
    facs[..4].copy_from_slice(b"FACS");
    put32(&mut facs, 4, 64);
    facs[32] = 2;
    let mut image = Image {
        tables: facs,
        loader: Loader::new(),
    };
    let mode = if apple {
        dsdt::Mode::Apple
    } else {
        dsdt::Mode::Firmware
    };
    let dsdt = image.append(dsdt::build(c, mode)?, &[]);
    let fadt = image.append(
        fadt::build(c.pm, dsdt),
        &[(36, 4), (40, 4), (132, 8), (140, 8)],
    );
    let madt = image.append(madt::build(c.cpu.count()?), &[]);
    let mcfg = image.append(pci::mcfg(c.memory), &[]);
    let mut entries = vec![fadt, madt, mcfg];
    if let Some(h) = c.hpet {
        let mut data = table(b"HPET", 1, 56);
        put32(&mut data, 36, h.block_id);
        data[41] = 64;
        put64(&mut data, 44, h.base);
        data[53..55].copy_from_slice(&h.min_tick.to_le_bytes());
        entries.push(image.append(data, &[]));
    }
    let rsdt = image.root(&entries, 4);
    let mut rsdp = vec![0; if c.legacy_rsdp { 20 } else { 36 }];
    rsdp[..8].copy_from_slice(b"RSD PTR ");
    rsdp[9..15].copy_from_slice(b"REIMS ");
    put32(&mut rsdp, 16, rsdt);
    image.loader.pointer(RSDP, 16, 4);
    if !c.legacy_rsdp {
        let xsdt = image.root(&entries, 8);
        rsdp[15] = 2;
        put32(&mut rsdp, 20, 36);
        put64(&mut rsdp, 24, u64::from(xsdt));
        image.loader.pointer(RSDP, 24, 8);
    }
    image.loader.checksum(RSDP, 8, 0, 20);
    if !c.legacy_rsdp {
        image.loader.checksum(RSDP, 32, 0, 36);
    }
    catalog.add_file(TABLES, image.tables, false)?;
    catalog.add_file(RSDP, rsdp, false)?;
    catalog.add_file("etc/table-loader", image.loader.0, false)
}
