//! Synthetic restore payloads, no guest assets required.
#![deny(unsafe_code)]
use crate::common::{RAM_BASE, read_bytes, read_u32, read_u64};
use fyrun_machine_arm64::platform::{
    AdtNode, Arm64Machine, Arm64MachineConfig, XnuBootSpec, XnuImage, XnuPayloads,
    xnu_payloads::{build_trustcache_container, unwrap_im4p_or_raw},
};
use fyrun_types::VmmError;

const KERNEL: u64 = RAM_BASE + 0x80000;
const RAM: u64 = 16 << 20;
const PAGE: u64 = 0x4000;

fn wrap(kind: &[u8; 4], payload: &[u8]) -> Vec<u8> {
    fn tlv(tag: u8, data: &[u8]) -> Vec<u8> {
        let mut out = vec![tag];
        match data.len() {
            0..128 => out.push(data.len() as u8),
            128..256 => out.extend([0x81, data.len() as u8]),
            _ => {
                out.push(0x82);
                out.extend(u16::try_from(data.len()).unwrap().to_be_bytes());
            }
        }
        out.extend(data);
        out
    }
    tlv(
        0x30,
        &[
            tlv(22, b"IM4P"),
            tlv(22, kind),
            tlv(22, b"1"),
            tlv(4, payload),
        ]
        .concat(),
    )
}

#[test]
fn restore_envelopes_and_raw_modules() {
    let disk = [0x30; 4096];
    assert_eq!(unwrap_im4p_or_raw(&disk, &[*b"rdsk"]).unwrap(), disk);
    for kind in [*b"rdsk", *b"rtsc", *b"trst"] {
        for n in [4, 128, 4096] {
            let raw = vec![42; n];
            assert_eq!(
                unwrap_im4p_or_raw(&wrap(&kind, &raw), &[kind]).unwrap(),
                raw
            );
            assert_eq!(unwrap_im4p_or_raw(&raw, &[kind]).unwrap(), raw);
        }
    }
}

#[test]
fn malformed_envelopes_fail_closed() {
    let good = wrap(b"rdsk", b"data");
    let parse = |b: &[u8]| unwrap_im4p_or_raw(b, &[*b"rdsk"]).is_err();
    for end in 8..good.len() {
        assert!(parse(&good[..end]));
    }
    for prefix in [
        &[0x30, 0x80][..],
        &[0x30, 0x81, good[1]],
        &[0x30, 0x82, 0, good[1]],
        &[0x30, 0x83, 0, 0, good[1]],
        &[0x30, 0x84, 0, 0, 0, good[1]],
    ] {
        assert!(parse(&[prefix, &good[2..]].concat()));
    }
    assert!(parse(&wrap(b"trst", b"data")));
    assert!(parse(&[good.as_slice(), &[0]].concat()));
    for i in [1, 8, 14, 17, 18] {
        let mut bad = good.clone();
        bad[i] ^= 1;
        assert!(parse(&bad));
    }
}

#[test]
fn raw_disks_require_an_exact_marker_to_trigger_der() {
    for prefix in [
        &b"\x30\x84\x16\x04IM4P"[..],
        b"\x30\x84abcd\x16\x04IM4X",
        b"\x30\x04IM4P",
        b"\x30\x85abcde\x16\x04IM4P",
    ] {
        let mut disk = vec![0; 4096];
        disk[..prefix.len()].copy_from_slice(prefix);
        assert_eq!(unwrap_im4p_or_raw(&disk, &[*b"rdsk"]).unwrap(), disk);
    }
    let good = wrap(b"rdsk", b"data");
    for end in 1..8 {
        assert_eq!(
            unwrap_im4p_or_raw(&good[..end], &[*b"rdsk"]).unwrap(),
            &good[..end]
        );
    }
}

fn module(version: u32, count: u32, size: usize) -> Vec<u8> {
    let mut raw = vec![0; size];
    raw[..4].copy_from_slice(&version.to_le_bytes());
    raw[20..24].copy_from_slice(&count.to_le_bytes());
    raw
}

#[test]
fn offsets_are_relative_and_modules_are_packed() {
    let first = module(1, 1, 46);
    let second = module(2, 1, 48);
    let out =
        build_trustcache_container(&[&wrap(b"rtsc", &first), &wrap(b"trst", &second)]).unwrap();
    assert_eq!(&out[..12], &[2, 0, 0, 0, 12, 0, 0, 0, 58, 0, 0, 0]);
    assert_eq!(&out[12..58], first);
    assert_eq!(&out[58..], second);
}

#[test]
fn restore_module_lengths_match_both_26b131_layouts() {
    for (v, count, size) in [(1, 1058, 23300), (2, 18480, 443544)] {
        let raw = module(v, count, size);
        assert_eq!(build_trustcache_container(&[&raw]).unwrap().len(), size + 8);
    }
}

#[test]
fn rejects_invalid_module_headers_counts_and_tables() {
    assert!(build_trustcache_container(&[]).is_err());
    for (version, size) in [(1, 46), (2, 48)] {
        let raw = module(version, 1, size);
        for n in 0..size {
            assert!(build_trustcache_container(&[&raw[..n]]).is_err());
        }
        for bad in [
            module(version, 1, size + 1),
            module(version, u32::MAX, 24),
            module(3, 0, 24),
            wrap(b"rdsk", &raw),
        ] {
            assert!(build_trustcache_container(&[&raw, &bad]).is_err());
        }
    }
}

fn spec(pa: u64) -> XnuBootSpec<'static> {
    XnuBootSpec {
        image: XnuImage::Raw {
            data: &[0; 4],
            load_gpa: pa,
            entry_gpa: pa,
        },
        virt_base: RAM_BASE,
        adt_gpa: 0,
        boot_args_gpa: 0,
        command_line: "rd=md0",
        random_seed: [7; 64],
        ecid: 1,
        machine_type: 0,
        boot_flags: 0,
        video: Default::default(),
    }
}

fn tree(machine: &Arm64Machine, args: u64) -> AdtNode {
    let mem = machine.memory();
    AdtNode::decode(&read_bytes(
        mem,
        read_u64(mem, args + 96),
        read_u32(mem, args + 104) as usize,
    ))
    .unwrap()
}

fn payloads() -> XnuPayloads {
    XnuPayloads {
        ramdisk: Some(wrap(b"rdsk", &[0x55; 4096])),
        trustcaches: vec![module(1, 1, 46)],
    }
}

#[test]
fn binary_map_and_protected_extents() {
    let mut m = Arm64Machine::new(Arm64MachineConfig::vmapple(RAM)).unwrap();
    let args = m
        .load_xnu_boot_with_payloads(&spec(KERNEL), payloads())
        .unwrap()
        .x[0];
    let info = m.xnu_boot_info().unwrap();
    let root = tree(&m, args);
    let map = root.child("chosen").unwrap().child("memory-map").unwrap();
    let (tc, n) = info.trustcache.unwrap();
    assert_eq!((tc, n), (KERNEL - PAGE, 54));
    assert!(tc >= RAM_BASE && tc + n <= KERNEL);
    assert_eq!(
        read_bytes(m.memory(), tc, 54),
        [vec![1, 0, 0, 0, 8, 0, 0, 0], module(1, 1, 46)].concat()
    );
    let (disk, len) = info.ramdisk.unwrap();
    let adt_end = read_u64(m.memory(), args + 96) + u64::from(read_u32(m.memory(), args + 104));
    assert_eq!((disk, len), (adt_end.next_multiple_of(PAGE), 4096));
    assert_eq!(read_bytes(m.memory(), disk, 4096), [0x55; 4096]);
    let top = read_u64(m.memory(), args + 32);
    assert_eq!(top, disk + PAGE);
    assert_eq!(top, info.top_of_kernel_data);
    assert!(top <= m.xnu_headless_vram().unwrap().start);
    for (key, pa, size) in [("TrustCache", tc, n), ("RAMDisk", disk, len)] {
        assert_eq!(
            map.property(key).unwrap(),
            [pa.to_le_bytes(), size.to_le_bytes()].concat()
        );
    }
    let args = m.load_xnu_boot(&spec(KERNEL)).unwrap().x[0];
    let root = tree(&m, args);
    let map = root.child("chosen").unwrap().child("memory-map").unwrap();
    for key in ["TrustCache", "RAMDisk"] {
        assert!(map.property(key).is_none());
    }
}

#[test]
fn invalid_layout_preserves_previous_handoff() {
    let mut m = Arm64Machine::new(Arm64MachineConfig::vmapple(RAM)).unwrap();
    m.load_xnu_boot(&spec(KERNEL)).unwrap();
    let old = m.xnu_boot_info();
    for (pa, size, reason) in [
        (RAM_BASE, 4096, "pre-kernel"),
        (KERNEL, 4095, "4 KiB"),
        (KERNEL, 14 << 20, "usable RAM"),
    ] {
        let mut inputs = payloads();
        inputs.ramdisk = Some(vec![1; size]);
        assert!(
            matches!(m.load_xnu_boot_with_payloads(&spec(pa),inputs), Err(VmmError::InvalidConfig(s)) if s.contains(reason))
        );
        assert_eq!(old, m.xnu_boot_info());
    }
}
