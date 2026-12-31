#![deny(unsafe_code)]

use fyrun_devices::pc::{
    CpuTopology, FirmwareTables, PlatformConfig, bluetooth_nvram, build_apple_firmware_tables,
    build_firmware_tables, direct_acpi,
    smbios::{AppleModel, AppleProfile, EntryPoint, install},
};
use std::collections::BTreeSet;

const SMBIOS: &str = "etc/smbios/smbios-tables";
const ACPI: &str = "etc/acpi/tables";

fn le32(bytes: &[u8], at: usize) -> u32 {
    u32::from_le_bytes(bytes[at..at + 4].try_into().unwrap())
}

fn sum(bytes: &[u8]) -> u8 {
    bytes.iter().copied().fold(0, u8::wrapping_add)
}

fn find(bytes: &[u8], pattern: &[u8]) -> usize {
    bytes
        .windows(pattern.len())
        .position(|w| w == pattern)
        .unwrap()
}

struct Record<'a> {
    data: &'a [u8],
    strings: &'a [u8],
}

impl Record<'_> {
    fn string(&self, at: usize) -> &str {
        let i = usize::from(self.data[at]);
        assert_ne!(i, 0);
        let s = self.strings.split(|&b| b == 0).nth(i - 1).unwrap();
        assert!(!s.is_empty());
        std::str::from_utf8(s).unwrap()
    }
}

fn records(f: &FirmwareTables) -> Vec<Record<'_>> {
    let mut stream = f.catalog.file(SMBIOS).unwrap();
    let mut handles = BTreeSet::new();
    let mut result = Vec::new();
    while !stream.is_empty() {
        let (data, rest) = stream.split_at(stream[1] as usize);
        assert!(handles.insert(&data[2..4]));
        let end = find(rest, &[0, 0]);
        result.push(Record {
            data,
            strings: &rest[..end],
        });
        stream = &rest[end + 2..];
        assert_eq!(data[0] == 127, stream.is_empty());
    }
    result
}

fn one<'a>(rows: &'a [Record<'a>], kind: u8) -> &'a Record<'a> {
    let mut iter = rows.iter().filter(|r| r.data[0] == kind);
    let row = iter.next().unwrap();
    assert!(iter.next().is_none());
    row
}

#[test]
fn platform_models_and_firmware_features() {
    for (model, product, board, chassis) in [
        (
            AppleModel::MacPro7_1,
            "MacPro7,1",
            "Mac-27AD2F918AE68F61",
            7,
        ),
        (
            AppleModel::IMacPro1_1,
            "iMacPro1,1",
            "Mac-7BA5B2D9E42DDD94",
            13,
        ),
        (AppleModel::IMac19_1, "iMac19,1", "Mac-AA95B1DDAB278B95", 13),
        (
            AppleModel::MacBookPro16_1,
            "MacBookPro16,1",
            "Mac-E1008331FDC96864",
            9,
        ),
    ] {
        let profile = AppleProfile::new(model, 0);
        let f = build_apple_firmware_tables(&PlatformConfig::default(), &profile).unwrap();
        let rows = records(&f);
        for kind in 0..=3 {
            assert_eq!(one(&rows, kind).string(4), "Apple Inc.");
        }
        assert_eq!(one(&rows, 1).string(5), product);
        assert_eq!(one(&rows, 2).string(5), board);
        assert_eq!(one(&rows, 3).data[5], chassis);
        assert_eq!(one(&rows, 4).string(4), "CPU0");
        let cpu = one(&rows, 4).data;
        for at in [18, 20, 22] {
            assert_ne!(&cpu[at..at + 2], &[0, 0]);
        }
        let dimm = one(&rows, 17).data;
        assert_eq!(&dimm[4..6], &one(&rows, 16).data[2..4]);
        assert_eq!((dimm[14], dimm[18]), (9, 26));
        for at in [21, 32] {
            assert_eq!(&dimm[at..at + 2], &2666u16.to_le_bytes());
        }
        let fv = one(&rows, 128);
        assert_eq!(fv.data.len(), 96);
        assert!(fv.strings.is_empty());
        assert_eq!(&fv.data[4..8], &[0; 4]);
        assert_eq!(&fv.data[16..88], &[0; 72]);
        for at in [8, 12] {
            let flags = u64::from(le32(fv.data, at)) | (u64::from(le32(fv.data, at + 80)) << 32);
            assert_eq!(flags, 0x8_0208_0000);
        }
        let ep = install(
            f.catalog.file("etc/smbios/smbios-anchor").unwrap(),
            0x100000,
        )
        .unwrap();
        assert_eq!((sum(&ep), sum(&ep[16..])), (0, 0));
        assert_eq!(u16::from_le_bytes([ep[28], ep[29]]) as usize, rows.len());
        assert_eq!(
            u16::from_le_bytes([ep[22], ep[23]]) as usize,
            f.catalog.file(SMBIOS).unwrap().len()
        );
    }
}

#[test]
fn platform_identity_is_repeatable_and_debug_redacted() {
    let config = PlatformConfig {
        uuid: [0xaa; 16],
        smbios: EntryPoint::Ep30,
        ..Default::default()
    };
    let profile = AppleProfile::new(AppleModel::MacPro7_1, 0);
    let build = |seed| {
        build_apple_firmware_tables(&config, &AppleProfile::new(profile.model, seed)).unwrap()
    };
    let f = build(0);
    assert_eq!(f, build(0));
    let rows = records(&f);
    let serial = one(&rows, 1).string(7);
    let mlb = one(&rows, 2).string(7);
    let uuid = &one(&rows, 1).data[8..24];
    assert_eq!(serial, "A8397B1DCDAF");
    assert_eq!(mlb, "V6E789E6AA1B965F4");
    assert_eq!(
        uuid,
        &[
            0x4f, 0x45, 0x09, 0x80, 0x18, 0x5d, 0xc4, 0x86, 0xac, 0x81, 0x4c, 0x72, 0xa8, 0xb8,
            0x8b, 0xf8
        ]
    );
    let other = build(u64::MAX);
    let different = records(&other);
    assert_ne!(one(&different, 1).string(7), serial);
    assert_ne!(one(&different, 2).string(7), mlb);
    assert_ne!(&one(&different, 1).data[8..24], uuid);
    assert!(format!("{profile:?}").contains("[REDACTED]"));
    for debug in [format!("{profile:?}"), format!("{f:?}")] {
        for field in [serial, mlb] {
            assert!(!debug.contains(field));
            let bytes = format!("{:?}", field.as_bytes());
            assert!(!debug.contains(&bytes[1..bytes.len() - 1]));
        }
        let bytes = format!("{uuid:?}");
        assert!(!debug.contains(&bytes[1..bytes.len() - 1]));
    }
}

#[test]
fn platform_processor_type_uses_active_threads_across_sockets() {
    let profile = AppleProfile::new(AppleModel::IMacPro1_1, 42);
    for (sockets, cores, threads, expected) in [
        (1, 1, 1, 0x0601u16),
        (1, 2, 1, 0x0601),
        (1, 2, 2, 0x0601),
        (1, 3, 2, 0x0601),
        (1, 7, 1, 0x0601),
        (2, 2, 2, 0x0f01),
        (1, 8, 1, 0x0f01),
        (1, 8, 2, 0x0f01),
    ] {
        let c = PlatformConfig {
            cpu: CpuTopology {
                sockets,
                cores,
                threads,
                apic_limit: 32,
            },
            apple_processor_type: Some(0x0701),
            ..Default::default()
        };
        let f = build_apple_firmware_tables(&c, &profile).unwrap();
        let rows = records(&f);
        let cpu = one(&rows, 131);
        assert_eq!(cpu.data.len(), 8);
        assert_eq!(&cpu.data[4..6], &expected.to_le_bytes());
        assert_eq!(&cpu.data[6..], &[0, 0]);
        assert!(cpu.strings.is_empty());
        let cpus = rows.iter().filter(|r| r.data[0] == 4).collect::<Vec<_>>();
        assert_eq!(cpus.len(), sockets as usize);
        for cpu in cpus {
            assert_eq!(&cpu.data[35..38], &[cores, cores, cores * threads]);
        }
    }
}

#[test]
fn platform_legacy_builders_keep_original_inputs() {
    let c = PlatformConfig {
        product: "Custom Q35".into(),
        uuid: [0x55; 16],
        apple_processor_type: Some(0x0701),
        ..Default::default()
    };
    let f = build_firmware_tables(&c).unwrap();
    let rows = records(&f);
    assert_eq!(one(&rows, 0).string(4), "Reims");
    assert_eq!(one(&rows, 1).string(5), c.product);
    assert_eq!(&one(&rows, 1).data[8..24], &c.uuid);
    assert_eq!(&one(&rows, 131).data[4..], &[1, 7]);
    assert!(!rows.iter().any(|r| r.data[0] == 128));
    let default = build_firmware_tables(&PlatformConfig::default()).unwrap();
    assert!(
        !records(&default)
            .iter()
            .any(|r| matches!(r.data[0], 128 | 131))
    );
    for image in [f.catalog.file(ACPI).unwrap(), &direct_acpi(&c).unwrap()] {
        assert!(!image.windows(6).any(|w| w == b"Darwin"));
    }
}

#[test]
fn platform_bluetooth_nvram_exact_binary_defaults() {
    assert_eq!(
        bluetooth_nvram::APPLE_GUID,
        "7C436110-AB2A-4BBB-A880-FE41995C9F82"
    );
    assert_eq!(
        bluetooth_nvram::DEFAULTS,
        [
            ("bluetoothExternalDongleFailed", &[0][..]),
            ("bluetoothInternalControllerInfo", &[0; 14][..]),
        ]
    );
}

// Consume one bounded AML object. The encoded length includes the length bytes themselves.
fn package<'a>(input: &mut &'a [u8], op: &[u8]) -> &'a [u8] {
    let data = input.strip_prefix(op).unwrap();
    let extra = usize::from(data[0] >> 6);
    let mut size = usize::from(data[0] & 0x3f);
    if extra > 0 {
        assert_eq!(size & 0x30, 0);
        for i in 0..extra {
            size |= usize::from(data[1 + i]) << (4 + 8 * i);
        }
    }
    *input = &data[size..];
    &data[1 + extra..size]
}

fn named_package<'a>(bytes: &'a [u8], op: &[u8], name: &[u8; 4]) -> &'a [u8] {
    let at = find(bytes, name);
    for width in 1..=4 {
        let pos = at - width;
        if bytes[..pos].ends_with(op) && usize::from(bytes[pos] >> 6) + 1 == width {
            let mut input = &bytes[pos - op.len()..];
            let body = package(&mut input, op);
            return body.strip_prefix(name).unwrap();
        }
    }
    panic!("missing AML container for {name:?}")
}

const DARWIN: &[u8] = b"_OSI\x0dDarwin\0";

fn check_status(input: &mut &[u8]) {
    let mut method = package(input, &[0x14]).strip_prefix(b"_STA\0").unwrap();
    let branch = package(&mut method, &[0xa0]);
    assert_eq!(branch.strip_prefix(DARWIN).unwrap(), b"\xa4\x0a\x0f");
    assert_eq!(method, b"\xa4\0");
}

#[test]
fn platform_darwin_dsdt_checksum_and_scoped_methods() {
    let profile = AppleProfile::new(AppleModel::MacPro7_1, 9);
    let f = build_apple_firmware_tables(&PlatformConfig::default(), &profile).unwrap();
    let tables = f.catalog.file(ACPI).unwrap();
    let start = find(tables, b"DSDT");
    let length = le32(tables, start + 4) as usize;
    let mut dsdt = tables[start..start + length].to_vec();
    let commands = f.catalog.file("etc/table-loader").unwrap();
    let (commands, remainder) = commands.as_chunks::<128>();
    assert!(remainder.is_empty());
    let mut checksums = commands.iter().filter(|&op| {
        le32(op, 0) == 3
            && op[4..].starts_with(b"etc/acpi/tables\0")
            && le32(op, 64) as usize == start
    });
    let op = checksums.next().unwrap();
    assert!(checksums.next().is_none());
    assert_eq!(le32(op, 68) as usize, length);
    let at = le32(op, 60) as usize - start;
    assert_eq!((at, dsdt[at]), (9, 0));
    dsdt[at] = sum(&dsdt).wrapping_neg();
    assert_eq!(sum(&dsdt), 0);

    let device = &[0x5b, 0x82];
    let mut scope = named_package(&dsdt[36..], &[0x10], b"_SB_");
    let pci = package(&mut scope, device).strip_prefix(b"PCI0").unwrap();
    let lpc = named_package(pci, device, b"LPCB");
    let mut ec = named_package(lpc, device, b"EC__")
        .strip_prefix(b"\x08_HID\x0dPNP0C09\0")
        .unwrap();
    check_status(&mut ec);
    assert!(ec.is_empty());

    let processor = &[0x5b, 0x83];
    let mut cpu = package(&mut scope, processor)
        .strip_prefix(b"CPU0\0\0\0\0\0\0\x08_HID\x0dACPI0007\0\x08_UID\0")
        .unwrap();
    for id in 1..4 {
        let dev = package(&mut scope, processor);
        assert_eq!(&dev[..4], format!("CPU{id}").as_bytes());
        assert_eq!(&dev[4..10], &[id, 0, 0, 0, 0, 0]);
        let mut tail = dev[10..]
            .strip_prefix(b"\x08_HID\x0dACPI0007\0\x08_UID")
            .unwrap();
        tail = if id == 1 {
            tail.strip_prefix(&[1]).unwrap()
        } else {
            tail.strip_prefix(&[10, id]).unwrap()
        };
        check_status(&mut tail);
        assert!(tail.is_empty());
    }
    assert!(scope.is_empty());
    check_status(&mut cpu);
    let mut dsm = package(&mut cpu, &[0x14])
        .strip_prefix(b"_DSM\x04")
        .unwrap();
    assert!(cpu.is_empty());
    let mut darwin = package(&mut dsm, &[0xa0]).strip_prefix(DARWIN).unwrap();
    let mut plugin = package(&mut darwin, &[0xa0])
        .strip_prefix(b"\x93\x68")
        .unwrap();
    assert!(darwin.is_empty());
    let uuid = package(&mut plugin, &[0x11]);
    assert_eq!(
        uuid,
        b"\x0a\x10\xc6\xb7\xb5\xa0\x18\x13\x1c\x44\xb0\xc9\xfe\x69\x5e\xaf\x94\x9b"
    );
    let mut query = package(&mut plugin, &[0xa0])
        .strip_prefix(b"\x93\x6a\0\xa4")
        .unwrap();
    assert_eq!(package(&mut query, &[0x11]), &[1, 3]);
    assert!(query.is_empty());
    let mut call = package(&mut plugin, &[0xa0])
        .strip_prefix(b"\x93\x6a\x01\xa4")
        .unwrap();
    assert_eq!(package(&mut call, &[0x12]), b"\x02\x0dplugin-type\0\x01");
    assert!(call.is_empty() && plugin.is_empty());
    let mut fallback = dsm.strip_prefix(b"\xa4").unwrap();
    assert_eq!(package(&mut fallback, &[0x11]), &[1, 0]);
    assert!(fallback.is_empty());
}
