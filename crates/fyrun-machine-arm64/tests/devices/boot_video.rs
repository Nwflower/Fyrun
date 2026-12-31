//! Physical BootArgs.Video pixels, independently of a native desktop.
#![deny(unsafe_code)]
use crate::common::{RAM_BASE, read_bytes, read_u32, read_u64};
use fyrun_gpu_reims::MockReimsGpuBackend;
use fyrun_machine_arm64::platform::{
    AdtNode, Arm64Machine, Arm64MachineBackends, Arm64MachineConfig, BootVideo, XnuBootSpec,
    XnuImage,
    boot_video::{
        BootVideoDescriptor, BootVideoScanout, capture_boot_video_ppm, snapshot_boot_video_rgb,
    },
};
use fyrun_types::{Gpa, GuestMemory};
use std::sync::Arc;

const RAM: u64 = 16 << 20;
const MODE: BootVideoDescriptor = BootVideoDescriptor {
    gpa: RAM_BASE + 0x40000,
    width: 2,
    height: 2,
    row_bytes: 12,
    scale: 1,
};

#[test]
fn color_bars_padding_alpha_and_dirty_frames() {
    let machine = Arm64Machine::new(Arm64MachineConfig::vmapple(RAM)).unwrap();
    let mem = machine.memory().as_ref();
    mem.write_gpa(
        Gpa(MODE.gpa),
        &[
            0, 0, 255, 0, 0, 255, 0, 1, 7, 7, 7, 7, 255, 0, 0, 128, 3, 2, 1, 255, 9, 9, 9, 9,
        ],
    )
    .unwrap();
    let mut bgra = Vec::new();
    MODE.read_bgra(mem, &mut bgra).unwrap();
    assert_eq!(
        bgra,
        [0, 0, 255, 255, 0, 255, 0, 255, 255, 0, 0, 255, 3, 2, 1, 255]
    );
    let rgb = [255, 0, 0, 0, 255, 0, 0, 0, 255, 1, 2, 3];
    assert_eq!(snapshot_boot_video_rgb(mem, MODE).unwrap(), rgb);
    let mut ppm = Vec::new();
    capture_boot_video_ppm(mem, MODE, &mut ppm).unwrap();
    assert_eq!(ppm, [&b"P6\n2 2\n255\n"[..], &rgb].concat());
    assert!(capture_boot_video_ppm(mem, MODE, &mut [0u8; 4][..]).is_err());

    let mut video = BootVideoScanout::new(MODE);
    let first = video.scan(mem).unwrap().unwrap();
    assert_eq!(
        *first.rgba,
        [255, 0, 0, 255, 0, 255, 0, 255, 0, 0, 255, 255, 1, 2, 3, 255]
    );
    assert!(video.scan(mem).unwrap().is_none());
    mem.write_gpa(Gpa(MODE.gpa + 7), &[2, 3, 4, 5, 6]).unwrap();
    assert!(video.scan(mem).unwrap().is_none());
    mem.write_gpa(Gpa(MODE.gpa + 12), &[42]).unwrap();
    let next = video.scan(mem).unwrap().unwrap();
    assert_eq!(next.generation, first.generation + 1);
    assert_eq!(&next.rgba[8..12], &[0, 0, 42, 255]);
    assert_eq!(first.rgba[10], 255);
    assert!(video.scan(mem).unwrap().is_none());
}

#[test]
fn invalid_layouts_never_publish_partial_pixels() {
    let machine = Arm64Machine::new(Arm64MachineConfig::vmapple(RAM)).unwrap();
    assert!(machine.boot_video().is_err());
    for desc in [
        BootVideoDescriptor {
            gpa: RAM_BASE + RAM - 23,
            ..MODE
        },
        BootVideoDescriptor {
            gpa: u64::MAX - 10,
            ..MODE
        },
        BootVideoDescriptor {
            row_bytes: u64::MAX,
            ..MODE
        },
        BootVideoDescriptor {
            row_bytes: 7,
            ..MODE
        },
        BootVideoDescriptor { width: 0, ..MODE },
        BootVideoDescriptor { height: 0, ..MODE },
        BootVideoDescriptor { scale: 0, ..MODE },
    ] {
        let mut out = Vec::new();
        assert!(capture_boot_video_ppm(machine.memory().as_ref(), desc, &mut out).is_err());
        assert!(out.is_empty());
    }
    assert!(
        BootVideoDescriptor::try_from(BootVideo {
            depth: 16,
            width: 1,
            height: 1,
            stride: 2,
            ..Default::default()
        })
        .is_err()
    );
}

#[test]
fn display_is_a_direct_child_only_for_an_attached_backend() {
    for attached in [false, true] {
        let cfg = Arm64MachineConfig::vmapple(RAM);
        let pool = (cfg.platform.pool_room_base, cfg.platform.pool_room_size);
        let mut backends = Arm64MachineBackends::default();
        if attached {
            backends.gpu_backend_factory = Some(Box::new(move |host| {
                Ok(Arc::new(MockReimsGpuBackend::new(host, true, pool)?))
            }));
        }
        let mut m = Arm64Machine::new_with_backends(cfg, backends).unwrap();
        let load = RAM_BASE + 0x80000;
        let args = m
            .load_xnu_boot(&XnuBootSpec {
                image: XnuImage::Raw {
                    data: &[0; 4],
                    load_gpa: load,
                    entry_gpa: load,
                },
                virt_base: RAM_BASE,
                adt_gpa: 0,
                boot_args_gpa: 0,
                command_line: "serial=3 debug=0x14e -v rd=md0 -s",
                random_seed: [1; 64],
                ecid: 1,
                machine_type: 0,
                boot_flags: 0,
                video: BootVideo::default(),
            })
            .unwrap()
            .x[0];
        let mem = m.memory();
        let desc = m.boot_video().unwrap();
        assert_eq!(desc.gpa, m.xnu_headless_vram().unwrap().start);
        assert_eq!(desc.gpa, read_u64(mem, args + 40));
        assert_eq!(
            (desc.width, desc.height, desc.row_bytes, desc.scale),
            (640, 1136, 2560, 2)
        );
        let len = read_u32(mem, args + 104) as usize;
        eprintln!("attached={attached} raw ADT bytes={len}");
        assert!(len <= 16 * 1024);
        let tree = AdtNode::decode(&read_bytes(mem, read_u64(mem, args + 96), len)).unwrap();
        let io = tree.child("arm-io").unwrap();
        let pci = io.child("pcie").unwrap();
        assert!(pci.child("reims-vgpu").is_some());
        assert!(pci.child("reims-display0").is_none());
        let display = io.child("reims-display0");
        assert_eq!(display.is_some(), attached);
        if let Some(node) = display {
            assert_eq!(node.properties.len(), 2);
            assert_eq!(
                node.property("device_type"),
                Some(&b"display-subsystem\0"[..])
            );
        }
    }
}
