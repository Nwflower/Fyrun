use fyrun_devices::pc::{
    fw_cfg::Catalog,
    smbios::{EntryPoint, install},
    *,
};
use std::collections::{BTreeMap, BTreeSet};

const TABLES: &str = "etc/acpi/tables";
const RSDP: &str = "etc/acpi/rsdp";
const ANCHOR: &str = "etc/smbios/smbios-anchor";
const SMB: &str = "etc/smbios/smbios-tables";
const BASE: usize = 0x7abc_0000;
fn num(data: &[u8], at: usize, len: usize) -> usize {
    let mut b = [0; 8];
    b[..len].copy_from_slice(&data[at..at + len]);
    u64::from_le_bytes(b) as usize
}
fn sum(b: &[u8]) -> u8 {
    b.iter().copied().fold(0, u8::wrapping_add)
}
fn field(b: &[u8]) -> &str {
    std::str::from_utf8(b.split(|x| *x == 0).next().unwrap()).unwrap()
}
fn relocate(catalog: &Catalog) -> (Vec<u8>, Vec<u8>) {
    let commands = catalog.file("etc/table-loader").unwrap();
    assert_eq!(commands.len() % 128, 0);
    let mut files = BTreeMap::new();
    for op in commands.as_chunks::<128>().0 {
        let file = field(&op[4..60]);
        match num(op, 0, 4) {
            1 => {
                let (align, zone) = if file == TABLES { (64, 1) } else { (16, 2) };
                assert_eq!((num(op, 60, 4), op[64]), (align, zone));
                assert!(
                    files
                        .insert(file, catalog.file(file).unwrap().to_vec())
                        .is_none()
                );
            }
            2 => {
                assert_eq!(field(&op[60..116]), TABLES);
                let off = num(op, 116, 4);
                let width = op[120] as usize;
                assert!(matches!(width, 4 | 8));
                let bytes = files.get_mut(file).unwrap();
                let pointer = BASE + num(bytes, off, width);
                bytes[off..off + width].copy_from_slice(&pointer.to_le_bytes()[..width]);
            }
            3 => {
                let (off, start, len) = (num(op, 60, 4), num(op, 64, 4), num(op, 68, 4));
                let bytes = files.get_mut(file).unwrap();
                assert_eq!(bytes[off], 0);
                bytes[off] = sum(&bytes[start..start + len]).wrapping_neg();
            }
            _ => panic!("unknown loader operation"),
        }
    }
    (files.remove(TABLES).unwrap(), files.remove(RSDP).unwrap())
}
fn sdt(tables: &[u8], address: usize) -> &[u8] {
    let t = &tables[address - BASE..];
    let t = &t[..num(t, 4, 4)];
    assert_eq!(sum(t), 0, "{:?}", &t[..4]);
    t
}
fn find(b: &[u8], pattern: &[u8]) -> usize {
    b.windows(pattern.len()).position(|w| w == pattern).unwrap()
}
fn pkg(data: &[u8]) -> (&[u8], &[u8]) {
    assert_eq!(data[0], 0x12);
    let extra = (data[1] >> 6) as usize;
    let size = if extra == 0 {
        data[1] as usize
    } else {
        (data[1] & 15) as usize + (num(data, 2, extra) << 4)
    };
    (&data[2 + extra..1 + size], &data[1 + size..])
}
fn integer(data: &mut &[u8]) -> usize {
    let width = match data[0] {
        0 | 1 => 0,
        10 => 1,
        12 => 4,
        _ => panic!("bad integer"),
    };
    let value = if width == 0 {
        data[0] as usize
    } else {
        num(data, 1, width)
    };
    *data = &data[1 + width..];
    value
}
fn check_aml(t: &[u8], s5: u8) {
    for needle in [
        &b"PCI0"[..],
        b"\x08_ADR\0",
        b"LPCB",
        b"SMC_\x08_HID\x0c\x06\x10\0\x01",
        b"\x08_STA\x0a\x0b",
        b"\x47\x01\0\x03\0\x03\x01\x20\x22\x40\0",
        b"FWCF",
        b"QEMU0002",
        b"_PIC",
        b"_PRT",
    ] {
        find(t, needle);
    }
    let (sleep, _) = pkg(&t[find(t, b"\x08_S5_") + 5..]);
    assert_eq!(integer(&mut &sleep[1..]), s5 as usize);
    for name in [b"\x08PRTA", b"\x08PRTP"] {
        let (body, _) = pkg(&t[find(t, name) + 5..]);
        assert_eq!(body[0], 128);
        let mut rest = &body[1..];
        for slot in 0..32 {
            for pin in 0..4 {
                let (entry, next) = pkg(rest);
                rest = next;
                assert_eq!(entry[0], 4);
                let mut args = &entry[1..];
                assert_eq!(integer(&mut args), ((slot as usize) << 16) | 65535);
                assert_eq!(integer(&mut args), pin as usize);
                let irq = routing::gsi(slot, pin).unwrap();
                if name[4] == b'A' {
                    assert_eq!(integer(&mut args), 0);
                    assert_eq!(integer(&mut args), irq as usize);
                    assert!(args.is_empty());
                } else {
                    assert_eq!(args, [b'L', b'N', b'K', b'A' + irq as u8 - 16, 0]);
                }
            }
        }
        assert!(rest.is_empty());
    }
}
fn verify(c: &PlatformConfig) {
    let f = build_firmware_tables(c).unwrap();
    assert_eq!(f, build_firmware_tables(c).unwrap());
    let (tables, r) = relocate(&f.catalog);
    assert_eq!(&r[..8], b"RSD PTR ");
    assert_eq!(sum(&r[..20]), 0);
    assert_eq!(sum(&r), 0);
    let root = sdt(&tables, num(&r, 16, 4));
    assert_eq!(&root[..4], b"RSDT");
    let pointers: Vec<_> = root[36..]
        .as_chunks::<4>()
        .0
        .iter()
        .map(|e| num(e, 0, 4))
        .collect();
    if c.legacy_rsdp {
        assert_eq!((r.len(), r[15]), (20, 0));
        assert!(!tables.windows(4).any(|w| w == b"XSDT"));
    } else {
        assert_eq!((r.len(), r[15], num(&r, 20, 4)), (36, 2, 36));
        let x = sdt(&tables, num(&r, 24, 8));
        assert_eq!(&x[..4], b"XSDT");
        assert!(
            x[36..]
                .as_chunks::<8>()
                .0
                .iter()
                .map(|e| num(e, 0, 8))
                .eq(pointers.iter().copied())
        );
    }
    assert_eq!(pointers.len(), 3 + usize::from(c.hpet.is_some()));
    let fadt = sdt(&tables, pointers[0]);
    assert_eq!(&fadt[..4], b"FACP");
    assert_eq!(num(fadt, 36, 4), num(fadt, 132, 8));
    assert_eq!(num(fadt, 36, 4) % 64, 0);
    let facs = num(fadt, 36, 4) - BASE;
    assert_eq!(&tables[facs..facs + 4], b"FACS");
    assert_eq!(num(fadt, 40, 4), num(fadt, 140, 8));
    let dsdt = sdt(&tables, num(fadt, 40, 4));
    assert_eq!(&dsdt[..4], b"DSDT");
    check_aml(dsdt, c.pm.s5);
    if !c.pci_children.is_empty() {
        find(dsdt, b"WLAN");
        find(dsdt, b"test0001");
    }
    for (off, delta) in [(56, 0), (64, 4), (76, 8)] {
        assert_eq!(num(fadt, off, 4), c.pm.base as usize + delta);
    }
    assert_eq!(num(fadt, 112, 4) & 256 != 0, c.pm.timer_32bit);
    assert_eq!(num(fadt, 48, 4), 0); // ACPI-only, no SMI command port
    assert_ne!(num(fadt, 112, 4) & (1 << 5), 0); // no fixed sleep button
    assert_eq!((num(fadt, 120, 8), fadt[128]), (0xcf9, 15));
    let madt = sdt(&tables, pointers[1]);
    assert_eq!(&madt[..4], b"APIC");
    let mut pos = 44;
    for id in 0..c.cpu.count().unwrap() as u8 {
        assert_eq!(&madt[pos..pos + 8], &[0, 8, id, id, 1, 0, 0, 0]);
        pos += 8;
    }
    assert_eq!(num(madt, pos + 4, 4), 0xfec00000);
    assert_eq!(num(madt, pos + 16, 4), 2);
    assert_eq!(num(madt, pos + 26, 4), 9);
    assert_eq!(&madt[pos + 32..pos + 38], &[4, 6, 0xff, 0x05, 0x00, 1]);
    let m = sdt(&tables, pointers[2]);
    assert_eq!(&m[..4], b"MCFG");
    assert_eq!(num(m, 44, 8), c.memory.pcie_ecam_base as usize);
    assert_eq!(m[55], 255);
    if let Some(h) = c.hpet {
        let t = sdt(&tables, pointers[3]);
        assert_eq!(&t[..4], b"HPET");
        assert_eq!(num(t, 44, 8), h.base as usize);
    } else {
        assert!(!tables.windows(4).any(|w| w == b"HPET"));
    }
}
#[test]
fn dual_root_default_q35() {
    verify(&PlatformConfig::default());
}
#[test]
fn legacy_root_custom_ecam_hpet_and_extension() {
    let mut c = PlatformConfig {
        legacy_rsdp: true,
        hpet: Some(Hpet {
            base: 0xfed00000,
            block_id: 0x8086a201,
            min_tick: 128,
        }),
        pm: PmConfig {
            base: 0x700,
            s5: 5,
            timer_32bit: true,
        },
        ..Default::default()
    };
    c.memory.pcie_ecam_base = 0xb0000000;
    assert!(build_firmware_tables(&c).is_err());
    c.memory.pci_mmio32_size = 0x70000000;
    c.mmio64 = Some(Window {
        base: 1 << 36,
        size: 1 << 34,
    });
    c.pci_children.push(PciChild {
        name: *b"WLAN",
        slot: 28,
        function: 0,
        compatible_id: Some("test0001".into()),
    });
    verify(&c);
    c.pci_children.push(c.pci_children[0].clone());
    assert!(build_firmware_tables(&c).is_err());
}
fn records(mut t: &[u8]) -> Vec<&[u8]> {
    let mut out = Vec::new();
    let mut ids = BTreeSet::new();
    while !t.is_empty() {
        let size = t[1] as usize;
        let end = size + find(&t[size..], &[0, 0]) + 2;
        assert!(ids.insert(num(t, 2, 2)));
        out.push(&t[..end]);
        t = &t[end..];
    }
    out
}
#[test]
fn smbios_handle_graph_capacity_and_checksums() {
    let d = Dimm {
        mib: 4096,
        memory_type: 26,
        form_factor: 9,
        speed_mt_s: 3200,
    };
    let c = PlatformConfig {
        dimms: vec![d, Dimm { mib: 0, ..d }],
        apple_processor_type: Some(0x701),
        cpu: CpuTopology {
            sockets: 2,
            cores: 2,
            threads: 2,
            apic_limit: 8,
        },
        ..Default::default()
    };
    let f = build_firmware_tables(&c).unwrap();
    let t = f.catalog.file(SMB).unwrap();
    let ep = f.catalog.file(ANCHOR).unwrap();
    let rows = records(t);
    assert_eq!(
        rows.iter().map(|r| r[0]).collect::<Vec<_>>(),
        [0, 1, 2, 3, 4, 4, 16, 17, 17, 19, 19, 32, 131, 127]
    );
    assert_eq!(num(rows[2], 11, 2), num(rows[3], 2, 2));
    for row in &rows[4..6] {
        assert_eq!(&row[35..38], &[2, 2, 4]);
    }
    let handle = num(rows[6], 2, 2);
    assert_eq!(num(rows[6], 13, 2), 2);
    for r in &rows[7..9] {
        assert_eq!(num(r, 4, 2), handle);
    }
    assert_eq!(num(rows[7], 12, 2), 4096);
    assert_eq!(
        (rows[7][14], rows[7][18], num(rows[7], 21, 2)),
        (9, 26, 3200)
    );
    assert_eq!(num(rows[8], 12, 2), 0);
    let mut total = 0;
    for (i, r) in rows[9..11].iter().enumerate() {
        assert_eq!(num(r, 12, 2), handle);
        assert_eq!(num(r, 4, 4) * 1024, i << 32);
        total += (1 + num(r, 8, 4) - num(r, 4, 4)) * 1024;
    }
    assert_eq!(total, c.ram_bytes as usize);
    assert_eq!(num(rows[12], 4, 2), 0x701);
    assert_eq!(&ep[..8], b"_SM_\0\x1f\x02\x08");
    assert_eq!(&ep[16..22], b"_DMI_\0");
    assert_eq!(num(ep, 22, 2), t.len());
    assert_eq!(num(ep, 24, 4), 0);
    assert_eq!(num(ep, 28, 2), rows.len());
    let ready = install(ep, BASE as u64).unwrap();
    assert_eq!((sum(&ready), sum(&ready[16..])), (0, 0));
    assert_eq!(num(&ready, 24, 4), BASE);
    assert!(install(ep, 1 << 32).is_err());
}
#[test]
fn smbios_30_explicit_and_auto_address_or_size() {
    let d = Dimm {
        mib: 0,
        memory_type: 2,
        form_factor: 9,
        speed_mt_s: 0,
    };
    let mut dimms = vec![d; 1400];
    dimms[0].mib = 4096;
    for c in [
        PlatformConfig {
            smbios: EntryPoint::Ep30,
            ..Default::default()
        },
        PlatformConfig {
            smbios_address: 1 << 32,
            ..Default::default()
        },
        PlatformConfig {
            dimms,
            ..Default::default()
        },
    ] {
        let f = build_firmware_tables(&c).unwrap();
        let ep = f.catalog.file(ANCHOR).unwrap();
        assert_eq!(&ep[..9], b"_SM3_\0\x18\x03\0");
        assert_eq!(num(ep, 16, 8), 0);
        assert_eq!(num(ep, 12, 4), f.catalog.file(SMB).unwrap().len());
        let ready = install(ep, 1 << 35).unwrap();
        assert_eq!(sum(&ready), 0);
        assert_eq!(num(&ready, 16, 8), 1 << 35);
    }
    let c = PlatformConfig {
        smbios: EntryPoint::Ep21,
        smbios_address: 1 << 32,
        ..Default::default()
    };
    assert!(build_firmware_tables(&c).is_err());
}

#[test]
fn extended_capacity_and_high_address_ranges() {
    let c = PlatformConfig {
        ram_bytes: 5 << 40,
        ..Default::default()
    };
    let f = build_firmware_tables(&c).unwrap();
    let t = records(f.catalog.file(SMB).unwrap());
    let array = t.iter().find(|r| r[0] == 16).unwrap();
    assert_eq!(num(array, 7, 4), 1 << 31);
    assert_eq!(num(array, 15, 8), 5 << 40);
    let dimm = t.iter().find(|r| r[0] == 17).unwrap();
    assert_eq!(num(dimm, 12, 2), 0x7fff);
    assert_eq!(num(dimm, 28, 4), 5 << 20);
    let high = t.iter().rfind(|r| r[0] == 19).unwrap();
    assert_eq!(num(high, 4, 8), usize::MAX);
    assert_eq!(num(high, 15, 8), 1 << 32);
    assert_eq!(num(high, 23, 8) + 1, (5 << 40) + (3 << 30));
}
#[test]
fn rejects_inconsistent_configuration() {
    let mut c = PlatformConfig::default();
    c.cpu.apic_limit = 2;
    assert!(build_firmware_tables(&c).is_err());
    c.cpu.apic_limit = 4;
    c.pm.base = 0x510;
    assert!(build_firmware_tables(&c).is_err());
    c.pm.base = 0x600;
    c.product = "bad\0id".into();
    assert!(build_firmware_tables(&c).is_err());
    c.product = "Q35".into();
    c.dimms.push(Dimm {
        mib: 1,
        memory_type: 2,
        form_factor: 9,
        speed_mt_s: 0,
    });
    assert!(build_firmware_tables(&c).is_err());
}
