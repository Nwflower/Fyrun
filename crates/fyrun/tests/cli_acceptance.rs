//! Live acceptance of vertical slice S4: Linux boots on the pure-workspace Q35 WHP machine,
//! reads a RAW and a QCOW2 image through NVMe, and puts bytes from that disk on the display.
//!
//! Run the ignored end-to-end test with:
//! ```text
//! python tools/checks/cargo_slot.py -- cargo test --locked --release -p fyrun \
//!     --test cli_acceptance s4_vertical_slice -- --ignored --nocapture
//! ```

#[cfg(all(windows, target_arch = "x86_64"))]
mod win_s4 {
    use std::fs::{self, File};
    use std::path::{Path, PathBuf};
    use std::process::{Command, Stdio};
    use std::time::Duration;

    use fyrun_core::sha256;
    use fyrun_host::fill_random;
    use fyrun_storage::{Qcow2ReadBackend, RawImageBackend, inspect_image};
    use fyrun_testkit::process::ManagedChild;
    use fyrun_types::{BlockBackend, DiskFormat};

    fn guest_images_dir() -> Option<PathBuf> {
        let Some(dir) = std::env::var_os("FYRUN_TEST_IMAGES_DIR") else {
            eprintln!("SKIP s4_vertical_slice: set FYRUN_TEST_IMAGES_DIR");
            return None;
        };
        let path = PathBuf::from(dir);
        if !path.join("linux").is_file() || !path.join("hd-media-initrd.gz").is_file() {
            eprintln!(
                "SKIP s4_vertical_slice: missing linux or hd-media-initrd.gz in {}",
                path.display()
            );
            return None;
        }
        Some(path)
    }
    const DISK_LEN: usize = 16 << 20;
    const NONCE_AT: usize = 2048 * 512;
    const NONCE_LEN: usize = 32;
    const FRAME_AT: usize = 4 << 20;
    const WIDTH: usize = 1280;
    const HEIGHT: usize = 720;
    const PIXELS: usize = WIDTH * HEIGHT;
    const FRAME_LEN: usize = PIXELS * 4;
    const CLUSTER: usize = 1 << 16;
    const CHANCE_MATCHES: usize = 3;
    const CMDLINE: &str = "console=ttyS0,115200n8 rdinit=/bin/sh vt.global_cursor_default=0";

    const SCRIPT: [&str; 5] = [
        "mount -t proc p /proc; mount -t sysfs s /sys; mount -t devtmpfs d /dev; stty -echo; dmesg -n 1",
        "modprobe virtio-gpu; modprobe nvme; n=/dev/nvme0n1; for i in 1 2 3 4 5; do [ -b $n ] || sleep 1; done",
        "s=/sys/block/nvme0n1; echo S4 node=$(ls $n 2>/dev/null); echo S4 size=$(cat $s/size); echo S4 ro=$(cat $s/ro); \
         echo S4 nonce=$(dd if=$n bs=512 skip=2048 count=1 2>/dev/null | head -c 32); \
         echo S4 sha=$(sha256sum $n | head -c 64)",
        "g=/sys/class/graphics/fb0; echo S4 fb=$(cat $g/virtual_size),$(cat $g/stride); \
         dd if=$n of=/dev/fb0 bs=4096 skip=1024 count=900; echo S4 dd=$?; \
         echo S4 irq=$(grep nvme0q /proc/interrupts); echo S4 cpus=$(grep -c ^processor /proc/cpuinfo)",
        "sleep 1; poweroff -f",
    ];

    fn open_ro_image(path: &Path) -> Result<Box<dyn BlockBackend>, fyrun_types::VmmError> {
        let info = inspect_image(path)?;
        Ok(match info.format {
            DiskFormat::RawSparse => Box::new(RawImageBackend::open_read_only(path, 512)?),
            DiskFormat::Qcow2V3 => Box::new(Qcow2ReadBackend::open_read_only(path)?),
        })
    }

    fn random(len: usize) -> Vec<u8> {
        let mut out = vec![0; len];
        fill_random(&mut out).expect("host entropy");
        out
    }

    fn hex(bytes: &[u8]) -> String {
        bytes.iter().map(|b| format!("{b:02x}")).collect()
    }

    fn sha256_hex(data: &[u8]) -> String {
        hex(&sha256::digest(data))
    }

    fn disk_contents() -> Vec<u8> {
        let mut disk = vec![0; DISK_LEN];
        let nonce = hex(&random(NONCE_LEN / 2));
        disk[NONCE_AT..NONCE_AT + NONCE_LEN].copy_from_slice(nonce.as_bytes());
        disk[FRAME_AT..FRAME_AT + FRAME_LEN].copy_from_slice(&random(FRAME_LEN));
        disk
    }

    fn qcow2_image(disk: &[u8]) -> Vec<u8> {
        const COPIED: u64 = 1 << 63;
        const REFCOUNT_TABLE: usize = CLUSTER;
        const REFCOUNT_BLOCK: usize = 2 * CLUSTER;
        const L1: usize = 3 * CLUSTER;
        const L2: usize = 4 * CLUSTER;
        const DATA: usize = 5 * CLUSTER;

        fn put(image: &mut [u8], at: usize, bytes: &[u8]) {
            image[at..at + bytes.len()].copy_from_slice(bytes);
        }

        let used: Vec<(usize, &[u8])> = disk
            .chunks(CLUSTER)
            .enumerate()
            .filter(|(_, data)| data.iter().any(|&b| b != 0))
            .collect();
        let mut image = vec![0; DATA + used.len() * CLUSTER];
        for (at, value) in [
            (0, 0x5146_49FB),
            (4, 3),
            (20, CLUSTER.trailing_zeros()),
            (36, 1),
            (56, 1),
            (96, 4),
            (100, 104),
        ] {
            put(&mut image, at, &value.to_be_bytes());
        }
        for (at, value) in [
            (24, disk.len() as u64),
            (40, L1 as u64),
            (48, REFCOUNT_TABLE as u64),
            (REFCOUNT_TABLE, REFCOUNT_BLOCK as u64),
            (L1, L2 as u64 | COPIED),
        ] {
            put(&mut image, at, &value.to_be_bytes());
        }
        for cluster in 0..image.len() / CLUSTER {
            put(
                &mut image,
                REFCOUNT_BLOCK + 2 * cluster,
                &1u16.to_be_bytes(),
            );
        }
        for (slot, (index, data)) in used.into_iter().rev().enumerate() {
            let host = DATA + slot * CLUSTER;
            put(
                &mut image,
                L2 + 8 * index,
                &(host as u64 | COPIED).to_be_bytes(),
            );
            put(&mut image, host, data);
        }
        image
    }

    fn decode_png(png: &[u8]) -> (usize, usize, Vec<u8>) {
        let word = |at: usize| u32::from_be_bytes(png[at..at + 4].try_into().unwrap()) as usize;
        assert_eq!(&png[..8], b"\x89PNG\r\n\x1a\n");
        assert_eq!(&png[12..16], b"IHDR");
        let (width, height) = (word(16), word(20));
        assert_eq!(png[24..29], [8, 6, 0, 0, 0], "RGBA8, not interlaced");

        let mut zlib = Vec::new();
        let mut at = 8;
        while at < png.len() {
            let len = word(at);
            if &png[at + 4..at + 8] == b"IDAT" {
                zlib.extend_from_slice(&png[at + 8..at + 8 + len]);
            }
            at += 12 + len;
        }

        let mut raw = Vec::new();
        let mut at = 2;
        loop {
            let (header, len) = (zlib[at], u16::from_le_bytes([zlib[at + 1], zlib[at + 2]]));
            assert_eq!(header & !1, 0, "stored DEFLATE block");
            raw.extend_from_slice(&zlib[at + 5..at + 5 + usize::from(len)]);
            at += 5 + usize::from(len);
            if header == 1 {
                break;
            }
        }
        let row = 1 + 4 * width;
        assert_eq!(raw.len(), row * height);
        let pixels = raw.chunks(row).flat_map(|line| {
            assert_eq!(line[0], 0, "filter None");
            &line[1..]
        });
        (width, height, pixels.copied().collect())
    }

    fn matching_pixels(rgba: &[u8], frame: &[u8]) -> usize {
        let (rgba, frame) = (rgba.as_chunks::<4>().0, frame.as_chunks::<4>().0);
        rgba.iter()
            .zip(frame)
            .filter(|(out, src)| out[..3] == [src[2], src[1], src[0]])
            .count()
    }

    struct Workspace(PathBuf);

    impl Workspace {
        fn new(name: &str) -> Self {
            let dir = repo().join(format!(".debug/tmp/{name}-{}", std::process::id()));
            fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }

        fn write(&self, name: &str, data: &[u8]) -> PathBuf {
            let path = self.0.join(name);
            fs::write(&path, data).unwrap();
            path
        }
    }

    impl Drop for Workspace {
        fn drop(&mut self) {
            if std::thread::panicking() {
                eprintln!("kept {}", self.0.display());
            } else if let Err(e) = fs::remove_dir_all(&self.0) {
                eprintln!("removing {}: {e}", self.0.display());
            }
        }
    }

    fn repo() -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .unwrap()
            .parent()
            .unwrap()
            .to_path_buf()
    }

    fn release_executable() -> PathBuf {
        let cargo = std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into());
        let status = Command::new(cargo)
            .args(["build", "--locked", "--release", "--bin", "fyrun"])
            .current_dir(repo())
            .status()
            .unwrap();
        assert!(status.success(), "release build failed");
        repo().join(".debug/target/release/fyrun.exe")
    }

    fn live_processes(exe: &Path) -> usize {
        let query = format!(
            "@(Get-Process fyrun -ErrorAction SilentlyContinue | \
             Where-Object Path -eq (Resolve-Path '{}').Path).Count",
            exe.display()
        );
        let out = Command::new("powershell")
            .args(["-NoProfile", "-NonInteractive", "-Command", &query])
            .output()
            .unwrap();
        assert!(out.status.success(), "{out:?}");
        String::from_utf8_lossy(&out.stdout).trim().parse().unwrap()
    }

    struct BootRun {
        serial: String,
        log: String,
        rgba: Vec<u8>,
        zombies: usize,
    }

    impl BootRun {
        fn field(&self, key: &str) -> &str {
            let tag = format!("S4 {key}=");
            let at = self
                .serial
                .rfind(&tag)
                .unwrap_or_else(|| panic!("no {tag:?} in serial output:\n{}", self.serial));
            self.serial[at + tag.len()..].lines().next().unwrap().trim()
        }

        fn nvme_interrupts(&self) -> u64 {
            self.field("irq")
                .split_whitespace()
                .skip(1)
                .map_while(|count| count.parse::<u64>().ok())
                .sum()
        }
    }

    fn boot(
        exe: &Path,
        guest_images: &Path,
        dir: &Workspace,
        name: &str,
        cpus: usize,
        image: Option<&Path>,
    ) -> BootRun {
        let [out, err, png] =
            ["serial.log", "vmm.log", "png"].map(|s| dir.0.join(format!("{name}.{s}")));
        let mut cmd = Command::new(exe);
        cmd.args(["boot", "--kernel"])
            .arg(guest_images.join("linux"))
            .arg("--initrd")
            .arg(guest_images.join("hd-media-initrd.gz"))
            .args(["--cmdline", CMDLINE, "--cpus", &cpus.to_string()])
            .args(["--memory-mib", "1024", "--gpu-backend", "2d"])
            .args(["--non-interactive", "--verbose", "--timeout-secs", "90"])
            .arg("--screenshot-out")
            .arg(&png)
            .args(["--send-delay-ms", "50"]);
        if let Some(image) = image {
            cmd.arg("--nvme").arg(image);
        }
        for (step, line) in SCRIPT.iter().enumerate() {
            let wait_for = match step {
                0 => "~ # ".to_owned(),
                _ => format!("next-{step}"),
            };
            let send = format!("{wait_for}={line}; echo next''-{}\\r", step + 1);
            cmd.args(["--send-after", &send]);
        }
        cmd.stdin(Stdio::null())
            .stdout(File::create(&out).unwrap())
            .stderr(File::create(&err).unwrap());
        let outcome = ManagedChild::spawn(&mut cmd)
            .unwrap()
            .wait_or_terminate(Duration::from_secs(120))
            .unwrap();

        let read = |path: &Path| String::from_utf8_lossy(&fs::read(path).unwrap()).into_owned();
        let (serial, log) = (read(&out), read(&err));
        assert!(!outcome.timed_out, "{name}: VMM hung\n{log}");
        assert_eq!(outcome.exit_code, Some(0), "{name}: {log}");
        assert!(log.contains("stopped: reason=PowerOff"), "{name}: {log}");
        assert!(outcome.confirmed_dead_after_drop);
        let zombies = live_processes(exe);
        assert_eq!(zombies, 0, "{name}: VMM process left behind");
        let brought_up = format!("Brought up 1 node, {cpus} CPU");
        assert!(serial.contains(&brought_up), "{name}: {serial}");

        let (width, height, rgba) = decode_png(&fs::read(&png).unwrap());
        assert_eq!((width, height), (WIDTH, HEIGHT));
        let boot = BootRun {
            serial,
            log,
            rgba,
            zombies,
        };
        assert_eq!(boot.field("cpus"), cpus.to_string());
        assert_eq!(boot.field("fb"), "1280,720,5120");
        boot
    }

    fn summarize(name: &str, boot: &BootRun, matched: usize) {
        let line = |text: &str, needle: &str| {
            text.lines()
                .find(|l| l.contains(needle))
                .unwrap_or("?")
                .trim()
                .to_owned()
        };
        println!(
            "S4 {name}: pixels={matched}/{PIXELS} size={} ro={} nonce={} sha256={} nvme_irqs={} zombies={}\n  \
             {}\n  {}\n  {}",
            boot.field("size"),
            boot.field("ro"),
            boot.field("nonce"),
            boot.field("sha"),
            boot.nvme_interrupts(),
            boot.zombies,
            line(&boot.serial, "Brought up"),
            line(&boot.serial, "as init process"),
            line(&boot.log, "stopped: reason="),
        );
    }

    #[test]
    #[ignore = "boots Linux on WHP; requires FYRUN_TEST_IMAGES_DIR"]
    fn s4_vertical_slice_boot_nvme_display() {
        let Some(guest_images) = guest_images_dir() else {
            return;
        };
        let exe = release_executable();
        let dir = Workspace::new("s4");
        let disk = disk_contents();
        let frame = &disk[FRAME_AT..FRAME_AT + FRAME_LEN];
        let nonce = std::str::from_utf8(&disk[NONCE_AT..NONCE_AT + NONCE_LEN]).unwrap();
        let sha = sha256_hex(&disk);
        let raw = dir.write("disk.raw", &disk);
        let qcow2 = dir.write("disk.qcow2", &qcow2_image(&disk));
        println!("S4 host: nonce={nonce} sha256={sha}");

        for (name, cpus, image) in [("raw-2cpu", 2, &raw), ("qcow2-1cpu", 1, &qcow2)] {
            let before = fs::read(image).unwrap();
            let guest = boot(&exe, &guest_images, &dir, name, cpus, Some(image));
            let matched = matching_pixels(&guest.rgba, frame);
            summarize(name, &guest, matched);
            assert_eq!(guest.field("node"), "/dev/nvme0n1");
            assert_eq!(guest.field("size"), (DISK_LEN / 512).to_string());
            assert_eq!(guest.field("ro"), "1");
            assert_eq!(guest.field("nonce"), nonce);
            assert_eq!(guest.field("sha"), sha);
            assert_eq!(guest.field("dd"), "0");
            assert!(guest.nvme_interrupts() > 0, "{}", guest.field("irq"));
            assert_eq!(matched, PIXELS, "{name}: display differs from the disk");
            assert!(before == fs::read(image).unwrap(), "{name}: image modified");
        }

        let control = boot(&exe, &guest_images, &dir, "control", 2, None);
        let matched = matching_pixels(&control.rgba, frame);
        summarize("control-no-nvme", &control, matched);
        for key in ["node", "size", "ro", "nonce", "sha", "irq"] {
            assert_eq!(control.field(key), "", "{key} without NVMe");
        }
        assert_ne!(control.field("dd"), "0");
        assert!(
            matched <= CHANCE_MATCHES,
            "{matched} pixels match without NVMe"
        );
    }

    #[test]
    fn image_format_is_detected_and_both_formats_read_the_same() {
        let dir = Workspace::new("nvme-image");
        let disk = disk_contents();
        let encoded = qcow2_image(&disk);
        assert!(encoded.len() < disk.len() / 2, "zero clusters are sparse");
        for (name, data, format) in [
            ("disk.img", &disk, DiskFormat::RawSparse),
            ("disk.qcow2", &encoded, DiskFormat::Qcow2V3),
        ] {
            let image = open_ro_image(&dir.write(name, data)).unwrap();
            let caps = image.caps();
            assert_eq!((caps.format, caps.read_only), (format, true));
            assert_eq!(caps.capacity_bytes, DISK_LEN as u64);
            let mut read = vec![0; DISK_LEN];
            image.read_at(0, &mut read).unwrap();
            assert!(read == disk, "{name}");
        }
        for bad in [&b""[..], b"QF", b"QFI\xFB", &[0; 513]] {
            assert!(open_ro_image(&dir.write("bad.img", bad)).is_err());
        }
        assert!(open_ro_image(&dir.0.join("missing.img")).is_err());
    }
}
