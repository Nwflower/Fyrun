use fyrun_control::protocol::ControlHandler;
use fyrun_devices::{
    PciSlot,
    pc::{Window, routing::slot_gsi},
    virtio::GpuDisplayConfig,
};
use fyrun_machine_x86::{
    Boot, Machine, MachineControlHandle, PlatformOptions, Topology, X86GuestProfile,
};
use fyrun_types::{DiskFormat, GuestArch, VcpuRunControl as Run, VmConfig};
use std::{
    fs,
    path::{Path, PathBuf},
    sync::mpsc::Receiver,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

const CMDLINE: &str = "console=ttyS0,115200n8 rdinit=/bin/sh vt.global_cursor_default=0";
const RAM_BYTES: u64 = 1024 << 20;
const DISK_LEN: usize = 16 << 20;
const NONCE_AT: usize = 2048 * 512;
const NONCE_LEN: usize = 32;
const FRAME_AT: usize = 4 << 20;
const WIDTH: usize = 1280;
const HEIGHT: usize = 720;
const PIXELS: usize = WIDTH * HEIGHT;
const FRAME_LEN: usize = PIXELS * 4;
const TIMEOUT: Duration = Duration::from_secs(60);

struct TempDisk(PathBuf);
impl TempDisk {
    fn write(data: &[u8]) -> Self {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../.debug/tmp");
        let dir = root.join(format!("whp-linux-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("disk.raw");
        fs::write(&path, data).unwrap();
        Self(dir)
    }
    fn path(&self) -> PathBuf {
        self.0.join("disk.raw")
    }
}
impl Drop for TempDisk {
    fn drop(&mut self) {
        if !std::thread::panicking() {
            let _ = fs::remove_dir_all(&self.0);
        }
    }
}

fn fill_random(buf: &mut [u8]) {
    let seed = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos() as u64;
    let mut state = seed ^ (u64::from(std::process::id()) << 32) ^ 0x9e37_79b9_7f4a_7c15;
    for b in buf.iter_mut() {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        *b = (state >> 24) as u8;
    }
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn matching_pixels(rgba: &[u8], bgrx: &[u8]) -> usize {
    let (out, src) = (rgba.as_chunks::<4>().0, bgrx.as_chunks::<4>().0);
    out.iter()
        .zip(src)
        .filter(|(o, s)| o[..3] == [s[2], s[1], s[0]])
        .count()
}

fn decode_png(bytes: &[u8]) -> (usize, usize, Vec<u8>) {
    assert_eq!(&bytes[..8], b"\x89PNG\r\n\x1a\n");
    let (mut width, mut height, mut zlib) = (0usize, 0usize, Vec::new());
    let mut at = 8;
    while at < bytes.len() {
        let len =
            u32::from_be_bytes([bytes[at], bytes[at + 1], bytes[at + 2], bytes[at + 3]]) as usize;
        let kind = &bytes[at + 4..at + 8];
        let data = &bytes[at + 8..at + 8 + len];
        if kind == b"IHDR" {
            width = u32::from_be_bytes([data[0], data[1], data[2], data[3]]) as usize;
            height = u32::from_be_bytes([data[4], data[5], data[6], data[7]]) as usize;
        } else if kind == b"IDAT" {
            zlib.extend_from_slice(data);
        } else if kind == b"IEND" {
            break;
        }
        at += 12 + len;
    }
    let mut raw = Vec::new();
    let mut pos = 2;
    loop {
        let (header, len) = (
            zlib[pos],
            u16::from_le_bytes([zlib[pos + 1], zlib[pos + 2]]),
        );
        assert_eq!(header & !1, 0, "expected stored DEFLATE block");
        raw.extend_from_slice(&zlib[pos + 5..pos + 5 + usize::from(len)]);
        pos += 5 + usize::from(len);
        if header == 1 {
            break;
        }
    }
    let row = 1 + 4 * width;
    assert_eq!(raw.len(), row * height);
    let rgba = raw
        .chunks(row)
        .flat_map(|line| {
            assert_eq!(line[0], 0, "expected PNG filter None");
            &line[1..]
        })
        .copied()
        .collect();
    (width, height, rgba)
}

fn wait_for(
    com: &Receiver<u8>,
    log: &mut Vec<u8>,
    needle: &str,
    deadline: Instant,
    handle: &MachineControlHandle,
) -> bool {
    loop {
        log.extend(com.try_iter());
        let text = String::from_utf8_lossy(log);
        assert!(
            !text.contains("IO-APIC + timer doesn't work!"),
            "guest panicked with IO-APIC timer error:\n{text}"
        );
        assert!(
            !text.contains("Kernel panic - not syncing"),
            "guest kernel panic:\n{text}"
        );
        if text.contains(needle) {
            return true;
        }
        if handle.status().state != "running" || Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn field<'a>(text: &'a str, key: &str) -> &'a str {
    let prefix = format!("S4 {key}=");
    let Some(at) = text.rfind(&prefix) else {
        return "";
    };
    text[at + prefix.len()..]
        .lines()
        .next()
        .unwrap_or("")
        .trim()
}

#[test]
#[ignore = "live Win10 WHP Debian 6.12 direct-boot acceptance test"]
fn debian_6_12_direct_boot_nvme_gpu_poweroff() {
    let Some(images) = std::env::var_os("FYRUN_TEST_IMAGES_DIR").map(PathBuf::from) else {
        eprintln!(
            "SKIP debian_6_12_direct_boot_nvme_gpu_poweroff: set FYRUN_TEST_IMAGES_DIR to a directory containing linux and initrd.gz"
        );
        return;
    };
    let images = images.as_path();
    let bzimage = fs::read(images.join("linux")).unwrap();
    let initrd = fs::read(images.join("hd-media-initrd.gz")).unwrap();

    let mut disk = vec![0u8; DISK_LEN];
    let mut nonce_raw = [0u8; NONCE_LEN / 2];
    fill_random(&mut nonce_raw);
    let nonce = hex(&nonce_raw);
    disk[NONCE_AT..NONCE_AT + NONCE_LEN].copy_from_slice(nonce.as_bytes());
    fill_random(&mut disk[FRAME_AT..FRAME_AT + FRAME_LEN]);
    let temp = TempDisk::write(&disk);

    let topology = Topology::new(
        X86GuestProfile::LinuxGpu.blueprint(2).unwrap(),
        RAM_BYTES,
        None,
    )
    .unwrap();
    let config = VmConfig {
        arch: GuestArch::X86_64,
        vcpu_count: 2,
        enable_x2apic: false,
        intercept_msr_gp: false,
        cpuid_policy: vec![],
    };
    let options = PlatformOptions {
        mmio64: Some(Window {
            base: 1 << 32,
            size: (1 << 40) - (1 << 32),
        }),
        ..Default::default()
    };
    let _serial = crate::WHP_SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let mut m = Machine::whp_with_platform(
        topology,
        config,
        Boot::Linux {
            bzimage: &bzimage,
            initrd: &initrd,
            cmdline: CMDLINE,
        },
        options,
    )
    .unwrap();
    let nvme_gsi = slot_gsi(PciSlot::NvmeSystem, 0).unwrap();
    m.attach_image(
        PciSlot::NvmeSystem,
        temp.path(),
        DiskFormat::RawSparse,
        nvme_gsi,
    )
    .unwrap();
    m.attach_virtio_gpu(GpuDisplayConfig {
        width: WIDTH as u32,
        height: HEIGHT as u32,
        scanouts: 1,
    })
    .unwrap();
    let com = m.take_com1().unwrap();
    let handle = MachineControlHandle::new(m);
    let start = Instant::now();
    let deadline = start + TIMEOUT;
    handle.vm_resume().unwrap();

    let mut log = Vec::new();
    let shell_ready = wait_for(&com, &mut log, "can't access tty", deadline, &handle)
        || wait_for(&com, &mut log, "/ #", deadline, &handle);
    if !shell_ready {
        let _ = handle.vm_pause();
        log.extend(com.try_iter());
        panic!(
            "guest did not reach /bin/sh in {:?} (state={}):\n{}",
            start.elapsed(),
            handle.status().state,
            String::from_utf8_lossy(&log)
        );
    }

    let script = [
        "mount -t proc p /proc; mount -t sysfs s /sys; mount -t devtmpfs d /dev; stty -echo; dmesg -n 1",
        "modprobe virtio-gpu; modprobe nvme; n=/dev/nvme0n1; for i in 1 2 3 4 5; do [ -b $n ] || sleep 1; done",
        "s=/sys/block/nvme0n1; echo S4 node=$(ls $n 2>/dev/null); echo S4 size=$(cat $s/size); echo S4 ro=$(cat $s/ro); echo S4 nonce=$(dd if=$n bs=512 skip=2048 count=1 2>/dev/null | head -c 32)",
        "g=/sys/class/graphics/fb0; echo S4 fb=$(cat $g/virtual_size),$(cat $g/stride); dd if=$n of=/dev/fb0 bs=4096 skip=1024 count=900; echo S4 dd=$?; echo S4 irq=$(grep nvme0q /proc/interrupts); echo S4 cpus=$(grep -c ^processor /proc/cpuinfo)",
        "sleep 1; poweroff -f",
    ];
    let mut captured_frame = (0usize, 0usize, Vec::new(), 0u64);
    for (idx, cmd) in script.iter().enumerate() {
        let marker = format!("next-{idx}");
        let line = format!("{cmd}; echo {marker}\n");
        handle.serial_write(line.as_bytes()).unwrap();
        if idx + 1 < script.len() {
            assert!(
                wait_for(&com, &mut log, &marker, deadline, &handle),
                "timed out waiting for {marker}:\n{}",
                String::from_utf8_lossy(&log)
            );
            if idx == 3 {
                // Capture before `poweroff -f` resets the VirtIO-GPU device.
                let flush_deadline = Instant::now() + Duration::from_secs(3);
                let mut best = 0usize;
                while Instant::now() < flush_deadline {
                    std::thread::sleep(Duration::from_millis(100));
                    let Some(info) = handle.display_info() else {
                        continue;
                    };
                    if !info.active {
                        continue;
                    }
                    let png_path = temp.0.join(format!("frame-{}.png", info.frame_count));
                    handle
                        .display_screenshot(png_path.to_str().unwrap())
                        .unwrap();
                    let png = fs::read(&png_path).unwrap();
                    let _ = fs::remove_file(&png_path);
                    let (w, h, rgba) = decode_png(&png);
                    let matched = matching_pixels(&rgba, &disk[FRAME_AT..FRAME_AT + FRAME_LEN]);
                    if matched >= best {
                        best = matched;
                        captured_frame = (w, h, rgba, info.frame_count);
                    }
                    if matched == PIXELS {
                        break;
                    }
                }
            }
        }
    }

    while handle.status().state == "running" && Instant::now() < deadline {
        log.extend(com.try_iter());
        std::thread::sleep(Duration::from_millis(20));
    }
    log.extend(com.try_iter());
    let elapsed = start.elapsed();
    let mut m = handle.into_machine().unwrap();
    let outcome = m.join().unwrap();
    let text = String::from_utf8_lossy(&log);
    let (w, h, rgba, frame_count) = captured_frame;
    let matched = if w == WIDTH && h == HEIGHT {
        matching_pixels(&rgba, &disk[FRAME_AT..FRAME_AT + FRAME_LEN])
    } else {
        0
    };
    let kernel_line = text
        .lines()
        .find(|l| l.contains("Linux version"))
        .unwrap_or("?");
    let smp_line = text
        .lines()
        .find(|l| l.contains("Brought up"))
        .unwrap_or("?");
    let irq_text = field(&text, "irq");
    let nvme_irqs: u64 = irq_text
        .split_whitespace()
        .skip(1)
        .map_while(|count| count.parse::<u64>().ok())
        .sum();
    eprintln!(
        "debian_6_12 elapsed={elapsed:?} outcome={outcome:?} com1_bytes={} pixels={matched}/{PIXELS} \
         frame_count={frame_count} fb={} node={} size={} ro={} nonce={} dd={} cpus={} nvme_irqs={nvme_irqs} irq={irq_text}\n  \
         {kernel_line}\n  {smp_line}",
        log.len(),
        field(&text, "fb"),
        field(&text, "node"),
        field(&text, "size"),
        field(&text, "ro"),
        field(&text, "nonce"),
        field(&text, "dd"),
        field(&text, "cpus"),
    );
    assert!(
        !text.contains("IO-APIC + timer doesn't work!"),
        "IO-APIC panic in output"
    );
    assert_eq!(outcome, Run::Shutdown, "expected ACPI poweroff shutdown");
    assert_eq!(field(&text, "cpus"), "2");
    assert_eq!(field(&text, "node"), "/dev/nvme0n1");
    assert_eq!(field(&text, "size"), (DISK_LEN / 512).to_string());
    assert_eq!(field(&text, "ro"), "1");
    assert_eq!(field(&text, "nonce"), nonce);
    assert_eq!(field(&text, "dd"), "0");
    assert!(nvme_irqs > 0, "expected NVMe interrupts: {irq_text}");
    if matched != PIXELS {
        eprintln!(
            "--- COM1 tail ---\n{}",
            &text[text.len().saturating_sub(4000)..]
        );
    }
    assert_eq!(matched, PIXELS, "VirtIO-GPU frame mismatch");
    m.close().unwrap();
}
