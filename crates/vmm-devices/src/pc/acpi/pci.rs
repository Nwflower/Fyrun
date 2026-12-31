use super::{
    aml::*,
    encode::{put64, table},
};
use crate::pc::{PlatformConfig, invalid};
use std::collections::BTreeSet;
use vmm_contracts::{MemoryLayout, VmmError};

pub(super) fn mcfg(m: MemoryLayout) -> Vec<u8> {
    let mut t = table(b"MCFG", 1, 60);
    put64(&mut t, 44, m.pcie_ecam_base);
    t[55] = (m.pcie_ecam_size / MemoryLayout::MIB - 1) as u8;
    t
}

fn window(v: &mut Vec<u8>, kind: u8, base: u64, size: u64, width: usize) {
    let (tag, attr) = match width {
        2 => (0x88, if kind == 1 { 3 } else { 0 }),
        4 => (0x87, 1),
        _ => (0x8a, 1),
    };
    v.extend([tag, (3 + 5 * width) as u8, 0, kind, 12, attr]);
    for field in [0, base, base + size - 1, 0, size] {
        v.extend(&field.to_le_bytes()[..width]);
    }
}

pub(super) fn root(c: &PlatformConfig) -> Result<Vec<u8>, VmmError> {
    let m = c.memory;
    let mut pci = name(b"_HID", integer(0x080a_d041));
    pci.extend(name(b"_CID", integer(0x030a_d041)));
    for id in [b"_ADR", b"_UID", b"_SEG", b"_BBN"] {
        pci.extend(name(id, integer(0)));
    }
    let mut crs = Vec::new();
    window(&mut crs, 2, 0, m.pcie_ecam_size / MemoryLayout::MIB, 2);
    window(&mut crs, 1, 0, 0xcf8, 2);
    window(&mut crs, 1, 0xd00, 0xf300, 2);
    window(&mut crs, 0, m.pci_mmio32_base, m.pci_mmio32_size, 4);
    if let Some(w) = c.mmio64 {
        window(&mut crs, 0, w.base, w.size, 8);
    }
    pci.extend(name(b"_CRS", resource(crs)));
    let mut ecam = name(b"_HID", integer(0x020c_d041));
    let mut mem = vec![0x86, 9, 0, 1];
    mem.extend((m.pcie_ecam_base as u32).to_le_bytes());
    mem.extend((m.pcie_ecam_size as u32).to_le_bytes());
    ecam.extend(name(b"_CRS", resource(mem)));
    pci.extend(device(b"RES0", ecam));

    let mut names = BTreeSet::from([*b"LPCB", *b"RES0", *b"PRTA", *b"PRTP", *b"FWCF", *b"PICF"]);
    let mut addresses = BTreeSet::from([(31, 0)]);
    for child in &c.pci_children {
        let id = child.name;
        if !id[0].is_ascii_uppercase()
            || !id
                .iter()
                .all(|x| x.is_ascii_uppercase() || x.is_ascii_digit() || *x == b'_')
            || id.starts_with(b"LNK")
            || !names.insert(id)
            || child.slot >= 32
            || child.function >= 8
            || !addresses.insert((child.slot, child.function))
        {
            return Err(invalid("invalid or conflicting PCI0 child"));
        }
        let mut body = name(
            b"_ADR",
            integer((u32::from(child.slot) << 16) | u32::from(child.function)),
        );
        if let Some(cid) = &child.compatible_id {
            if cid.is_empty() || cid.len() > 55 || !cid.bytes().all(|x| x.is_ascii_graphic()) {
                return Err(invalid("invalid AML compatible ID"));
            }
            body.extend(name(b"_CID", string(cid)));
        }
        pci.extend(device(&id, body));
    }
    Ok(pci)
}
