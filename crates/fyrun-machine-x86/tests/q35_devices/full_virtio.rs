use crate::common::{endpoints::*, virtio_io::*};
use fyrun_devices::{
    PciSlot::{self, *},
    pc::VirtualClock,
    virtio::{gpu_proto::*, *},
};
use fyrun_types::{
    BusAccessResult::*, DisplayMode, Gpa, GuestArch, ReimsGpuConfig, VmStateSection, VmmError,
};
use std::{
    io::Cursor,
    sync::{Arc, atomic::Ordering},
};

use fyrun_gpu_reims::MockReimsGpuBackend;
use fyrun_hypervisor::MockHypervisorVm;
use fyrun_machine_x86::*;

struct Clock;
impl VirtualClock for Clock {
    fn now_ns(&self) -> u64 {
        0
    }
}
fn machine() -> Machine {
    Machine::with_platform(
        Topology::new(
            X86GuestProfile::LinuxGpu.blueprint(1).unwrap(),
            4 << 20,
            None,
        )
        .unwrap(),
        Arc::new(MockHypervisorVm::default()),
        Boot::Manual,
        PlatformOptions {
            clock: Arc::new(Clock),
            ..Default::default()
        },
    )
    .unwrap()
}
fn write(m: &Machine, addr: u64, v: u32) {
    assert_eq!(m.bus().mmio_write(Gpa(addr), &v.to_le_bytes()), Handled);
}
fn base(slot: PciSlot) -> u64 {
    0xc000_0000 + (slot as u64) * 65536
}
fn map(m: &Machine, slot: PciSlot) {
    write(m, cfg(slot) + 16, base(slot) as u32);
    write(m, cfg(slot) + 4, 6);
}
fn save(m: &mut Machine) -> (Vec<u8>, Vec<VmStateSection>) {
    let mut s = Cursor::new(vec![]);
    let info = m.save(&mut s).unwrap();
    (s.into_inner(), info)
}
fn payload(bytes: &[u8], info: &[VmStateSection], name: &str) -> std::ops::Range<usize> {
    let mut end = bytes.len() - 8;
    for section in info.iter().rev() {
        let start = end - section.payload_len as usize;
        if section.device_kind == name {
            return start..end;
        }
        end = start - 20 - section.device_kind.len() - section.instance_id.len();
    }
    panic!("missing {name}")
}

#[test]
fn all_slots_and_disjoint_target_bars() {
    let mut m = machine();
    attach(
        &mut m,
        Arc::new(RamDisk::default()),
        Arc::new(Nic::default()),
    );
    m.attach_nvme(NvmeOpenCore, Arc::new(RamDisk::default()), 23)
        .unwrap();
    m.attach_gpu(
        ReimsGpuConfig {
            guest_arch: GuestArch::X86_64,
            displays: vec![DisplayMode {
                width: 640,
                height: 480,
                refresh_hz: 60,
            }],
            pool_base: Gpa(0),
            pool_size: 0,
            enable_dirty_scanout_watch: false,
            enable_route_doorbell: false,
        },
        Default::default(),
        Box::new(|host| Ok(Arc::new(MockReimsGpuBackend::new(host, true, (Gpa(0), 0))?))),
    )
    .unwrap();
    let c = cfg(ReimsGraphics);
    assert_eq!(reg(&m, c), 0x52471234);
    for (off, val) in [
        (16, 0x91000000),
        (24, 0x40000000),
        (32, 0x90000000),
        (36, 0x80000000),
        (4, 6),
    ] {
        write(&m, c + off, val);
    }
    m.attach_virtio_gpu(DISPLAY).unwrap();
    m.attach_virtio_keyboard().unwrap();
    m.attach_virtio_tablet().unwrap();
    m.attach_host_rng().unwrap();
    assert!(m.attach_virtio_gpu(DISPLAY).is_err());
    assert!(m.attach_virtio_keyboard().is_err());
    assert!(m.attach_virtio_tablet().is_err());
    assert!(m.attach_host_rng().is_err());
    let extra = [VirtioBlk2, VirtioBlk3, VirtioBlk4];
    for slot in extra {
        m.attach_virtio_blk_at(slot, Arc::new(RamDisk::default()), [slot as u8; 20])
            .unwrap();
    }
    for (slot, id, class, size) in DEVICES
        .into_iter()
        .chain(extra.map(|s| (s, 0x10421af4, 0x010000, 0x8000)))
        .chain([
            (NvmeOpenCore, 0x00101b36, 0x010802, 0x4000),
            (VirtioGpu, 0x10501af4, 0x038000, 0x8000),
            (VirtioInputKeyboard, 0x10521af4, 0x098000, 0x8000),
            (VirtioInputTablet, 0x10521af4, 0x098000, 0x8000),
            (VirtioRng, 0x10441af4, 0x00ff00, 0x8000),
        ])
    {
        assert_eq!(reg(&m, cfg(slot)), id);
        assert_eq!(reg(&m, cfg(slot) + 8) >> 8, class);
        map(&m, slot);
        assert!(
            m.bus()
                .snapshot()
                .unwrap()
                .mmio()
                .entries()
                .iter()
                .any(|e| e.base.0 == base(slot) && e.size == size)
        );
    }
    let rng = cfg(VirtioRng);
    for collision in [
        base(VirtioGpu),
        0x40000000,
        0x80000000,
        0x90000000,
        0x91000000,
        0xe0000000,
    ] {
        assert_eq!(
            m.bus()
                .mmio_write(Gpa(rng + 16), &(collision as u32).to_le_bytes()),
            Fault
        );
        assert_eq!(reg(&m, rng + 16), base(VirtioRng) as u32);
    }
    let (target, info) = save(&mut m);
    write(&m, c + 4, 0);
    write(&m, rng + 16, 0x80000000);
    let (before, local) = save(&mut m);
    let mut bad = target.clone();
    bad[payload(&target, &info, "virtio-rng")]
        .copy_from_slice(&before[payload(&before, &local, "virtio-rng")]);
    let generation = m.bus().generation().unwrap();
    let error = m.restore(&mut Cursor::new(bad)).unwrap_err();
    assert!(error.to_string().contains("ReimsGraphics BAR5"), "{error}");
    assert_eq!(m.bus().generation().unwrap(), generation);
    assert!(before == save(&mut m).0);
    m.restore(&mut Cursor::new(target)).unwrap();
    m.close().unwrap();
}

#[test]
fn backed_display_pending_input_rng_and_late_undo() {
    let mut m = machine();
    let nic = Arc::new(Nic::default());
    m.attach_virtio_net(nic.clone(), [2, 0, 0, 0, 0, 1])
        .unwrap();
    let gpu = m.attach_virtio_gpu(DISPLAY).unwrap();
    let keyboard = m.attach_virtio_keyboard().unwrap();
    let tablet = m.attach_virtio_tablet().unwrap();
    m.attach_virtio_rng(Pattern).unwrap();
    display(&m);
    let frame = m.gpu_display(0).unwrap();
    keyboard.send_key(30, true).unwrap();
    tablet.send_pointer(123, 456, 0).unwrap();
    setup(&m, VirtioRng, 0);
    assert_eq!(receive(&m, VirtioRng, 1), [0xa5; 8]);
    check_ready(&gpu).unwrap();
    let (saved, info) = save(&mut m);
    render(&m, [9, 8, 7, 6]);
    setup(&m, VirtioInputKeyboard, 0);
    setup(&m, VirtioInputTablet, 0);
    assert_eq!(
        receive(&m, VirtioInputKeyboard, 2)[..8],
        [1, 0, 30, 0, 1, 0, 0, 0]
    );
    assert_eq!(
        receive(&m, VirtioInputTablet, 3)[4..8],
        123u32.to_le_bytes()
    );
    write(&m, cfg(VirtioRng) + 16, 0xb0000000);
    check_ready(&gpu).unwrap();
    let before = save(&mut m).0;
    let generation = m.bus().generation().unwrap();
    for name in [
        "virtio-keyboard",
        "virtio-tablet",
        "virtio-rng",
        "virtio-gpu",
    ] {
        let mut bad = saved.clone();
        let section = &mut bad[payload(&saved, &info, name)];
        if name == "virtio-gpu" {
            // Valid transport checksum, invalid backing GPA in the real 2D01 payload.
            let offset = section.windows(4).position(|b| b == b"2D01").unwrap() + 28;
            section[offset..offset + 8].copy_from_slice(&0xe0000000u64.to_le_bytes());
            let (body, sum) = section.split_at_mut(section.len() - 4);
            let hash = body[1..].iter().fold(2166136261u32, |h, b| {
                (h ^ u32::from(*b)).wrapping_mul(16777619)
            });
            sum.copy_from_slice(&hash.to_le_bytes());
        } else {
            section[1] ^= 1;
        }
        assert!(m.restore(&mut Cursor::new(bad)).is_err());
        assert_eq!(m.bus().generation().unwrap(), generation);
        assert!(save(&mut m).0 == before);
    }
    nic.fail_mac.store(true, Ordering::SeqCst);
    let error = m.restore(&mut Cursor::new(&saved)).unwrap_err();
    assert!(
        error.to_string().contains("injected net resume failure"),
        "{error}"
    );
    assert_eq!(reg(&m, cfg(VirtioRng) + 16), 0xb0000000);
    assert_eq!(m.gpu_display(0).unwrap().rgba[0], 9);
    assert!(save(&mut m).0 == before);
    m.restore(&mut Cursor::new(&saved)).unwrap();
    assert_eq!(gpu.gpu_display(0).unwrap(), frame);
    assert_eq!(receive(&m, VirtioRng, 1), [0xa5; 8]);
    setup(&m, VirtioInputKeyboard, 0);
    setup(&m, VirtioInputTablet, 0);
    assert_eq!(receive(&m, VirtioInputKeyboard, 2)[2], 30);
    assert_eq!(
        receive(&m, VirtioInputTablet, 3)[12..16],
        456u32.to_le_bytes()
    );
    render(&m, [4, 5, 6, 7]);
}

#[test]
fn active_3d_context_refuses_save_and_undo_before_writing() {
    let mut m = machine();
    let gpu = m
        .attach_virtio_gpu_with_backend(DISPLAY, |_| Ok(Box::new(ContextBackend(false))))
        .unwrap();
    let old = save(&mut m).0;
    setup(&m, VirtioGpu, VIRGL as u32);
    gpu_cmd(&m, CTX_CREATE, &[0; 18]);
    assert!(
        check_ready(&gpu)
            .unwrap_err()
            .to_string()
            .contains("active 3D")
    );
    let mut out = Cursor::new(vec![]);
    assert!(
        m.save(&mut out)
            .unwrap_err()
            .to_string()
            .contains("active 3D")
    );
    assert!(out.into_inner().is_empty());
    let generation = m.bus().generation().unwrap();
    assert!(
        m.restore(&mut Cursor::new(&old))
            .unwrap_err()
            .to_string()
            .contains("active 3D")
    );
    assert_eq!(m.bus().generation().unwrap(), generation);
    gpu_cmd(&m, CTX_DESTROY, &[]);
    check_ready(&gpu).unwrap();
    m.restore(&mut Cursor::new(old)).unwrap();
    m.close().unwrap();
}

#[test]
fn native_adapters_validate_and_release_host_workers() -> Result<(), VmmError> {
    use fyrun_host::net::{HostNet, NetConfig};
    let mac = [2, 0, 0, 0, 0, 1];
    let host = HostNet::bind(&NetConfig::default()).unwrap();
    let net = HostNetBackend::new(host.clone());
    assert!(net.link_up().unwrap());
    assert!(net.set_mac([0; 6]).is_err());
    net.set_mac(mac).unwrap();
    assert_eq!(net.receive().unwrap(), None);
    assert_eq!(net.send(&[0; 60]).unwrap(), SendOutcome::Sent);
    assert_eq!(host.stats().tx_frames, 1);
    drop(net);
    assert!(!host.link_up());

    let audio = HostAudioBackend::new(AudioDirection::Output).unwrap();
    let fmt = AudioFormat {
        sample_rate_hz: 48000,
        channels: 2,
        bits_per_sample: 24,
    };
    assert!(audio.open_stream(fmt).is_err());
    assert!(audio.read_frames(&mut [0; 8]).is_err());
    assert!(audio.write_frames(&[0; 8]).is_err());
    #[cfg(windows)]
    for bits in [16, 32] {
        let output = AudioFormat {
            bits_per_sample: bits,
            ..fmt
        };
        match audio.open_stream(output) {
            Ok(()) => {}
            Err(VmmError::Device(msg))
                if msg == "GetDefaultAudioEndpoint: HRESULT 0x80070490"
                    && std::env::var_os("REIMS_REQUIRE_AUDIO_HW").is_none() =>
            {
                eprintln!("UNCOVERED_PLATFORM: no active default render endpoint ({msg})");
                break;
            }
            Err(e) => return Err(e),
        }
        let stride = usize::from(bits) / 4;
        assert_eq!(audio.write_frames(&[0; 3]).unwrap(), 0);
        assert!((1..=480).contains(&audio.write_frames(&vec![0; 480 * stride + 1]).unwrap()));
        audio.close_stream()?;
    }
    audio.close_stream()?;
    drop(audio);
    let net = HostNet::bind(&NetConfig::default()).unwrap();
    let mut m = MachineBuilder::new(machine())
        .host_net(net.clone(), mac)
        .unwrap()
        .host_audio(AudioDirection::Input)
        .unwrap()
        .host_audio(AudioDirection::Output)
        .unwrap()
        .virtio_rng(HostRngBackend)
        .unwrap()
        .build();
    for slot in [VirtioNet, VirtioSoundOut, VirtioSoundIn, VirtioRng] {
        assert_eq!(reg(&m, cfg(slot)) & 65535, 0x1af4);
    }
    let stream = save(&mut m).0;
    m.restore(&mut Cursor::new(stream)).unwrap();
    m.close().unwrap();
    assert!(!net.link_up());
    Ok(())
}

#[test]
fn rpc_exports_flushed_png_and_routes_input_before_usb() {
    use fyrun_control::protocol::handle_request_line;
    use std::fs;
    let mut m = machine();
    m.attach_xhci().unwrap();
    let m = MachineBuilder::new(m)
        .virtio_gpu(DISPLAY)
        .unwrap()
        .virtio_input(VirtioInput::Keyboard)
        .unwrap()
        .virtio_input(VirtioInput::Tablet)
        .unwrap()
        .build();
    display(&m);
    let png = m.gpu_display(0).unwrap().encode_png().unwrap();
    let handler = MachineControlHandle::new(m);
    let rpc = |method: &str, params: &str, expected: &str| {
        let line = format!(r#"{{"method":"{method}","id":5,"params":{params}}}"#);
        let reply = handle_request_line(&line, &handler);
        assert!(reply.contains(expected), "{reply}");
    };
    rpc("display.info", "null", r#""active":true"#);
    rpc(
        "input.key",
        r#"{"code":0,"pressed":true}"#,
        "E_INVALID_PARAMS",
    );
    rpc("input.key", r#"{"code":30,"pressed":true}"#, r#""ok":true"#);
    rpc(
        "input.pointer",
        r#"{"x":9,"y":17,"scroll":-1}"#,
        r#""ok":true"#,
    );
    let dir = format!("../../.debug/tmp/scanout-{}", std::process::id());
    fs::create_dir_all(&dir).unwrap();
    let path = format!("{dir}/frame.png");
    let params = format!(r#"{{"path":"{path}"}}"#);
    rpc("display.screenshot", &params, r#""ok":true"#);
    rpc("display.screenshot", &params, "E_VM_STATE");
    #[cfg(windows)]
    for (name, reason) in [
        (
            r"\\localhost\share\frame.png",
            "expected a local output path",
        ),
        (r"\\.\NUL", "expected a local output path"),
        (r"\\?\C:\frame.png", "expected a local output path"),
        ("frame.png:extra", "alternate data stream"),
        ("CON", "DOS device"),
        ("NUL", "DOS device"),
        ("nul.png", "DOS device"),
    ] {
        let target = std::path::Path::new(&dir).join(name);
        rpc(
            "display.screenshot",
            &format!(r#"{{"path":{target:?}}}"#),
            reason,
        );
    }
    let bytes = fs::read(&path).unwrap();
    fs::remove_file(path).unwrap();
    fs::remove_dir(dir).unwrap(); // No .partial or unexpected output survived.
    assert_eq!(&bytes[..8], b"\x89PNG\r\n\x1a\n");
    assert_eq!(bytes, png);
    let m = handler.into_machine().unwrap();
    setup(&m, VirtioInputKeyboard, 0);
    setup(&m, VirtioInputTablet, 0);
    assert_eq!(receive(&m, VirtioInputKeyboard, 2)[2], 30);
    assert_eq!(
        receive(&m, VirtioInputTablet, 5)[28..32],
        (-1i32).to_le_bytes()
    );
}
