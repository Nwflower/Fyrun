//! Real CLI children, bounded waits, and on-wire checks independent of host hardware.
use fyrun_host::{
    IpcAddress, IpcListener, IpcStream,
    net::{NetSend, SwitchPort},
    usb::*,
    wireless::{Advertising, Queue, Reception, Transmission, WirelessBusPeer},
};
use fyrun_testkit::process::ManagedChild;
use std::{
    fs::{self, File},
    io::{self, Write},
    path::PathBuf,
    process::{Command, Stdio},
    sync::atomic::{AtomicU32, Ordering},
    time::{Duration, Instant},
};

const TIMEOUT: Duration = Duration::from_secs(10);

fn until<T>(mut check: impl FnMut() -> Option<T>) -> T {
    let start = Instant::now();
    loop {
        if let Some(value) = check() {
            return value;
        }
        assert!(start.elapsed() < TIMEOUT, "IPC timed out");
        std::thread::sleep(Duration::from_millis(3));
    }
}

struct Rig(PathBuf);
impl Rig {
    fn new() -> Self {
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .unwrap()
            .parent()
            .unwrap()
            .join(format!(
                ".debug/tmp/waved-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
        fs::create_dir_all(&path).unwrap();
        Self(path)
    }
    fn endpoint(&self, suffix: &str) -> String {
        #[cfg(windows)]
        {
            format!(
                r"\\.\pipe\{}-{suffix}",
                self.0.file_name().unwrap().to_str().unwrap()
            )
        }
        #[cfg(target_os = "linux")]
        {
            self.0.join(suffix).to_str().unwrap().into()
        }
    }
    fn spawn(&self, args: &[&str], input: Stdio, id: &str) -> ManagedChild {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_fyrun"));
        cmd.args(args)
            .stdin(input)
            .stdout(File::create(self.0.join(format!("{id}.out"))).unwrap())
            .stderr(File::create(self.0.join(format!("{id}.err"))).unwrap());
        ManagedChild::spawn(&mut cmd).unwrap()
    }
    fn wait(&self, child: ManagedChild, code: i32, id: &str) -> String {
        let run = child.wait_or_terminate(TIMEOUT).unwrap();
        let err = fs::read_to_string(self.0.join(format!("{id}.err"))).unwrap();
        assert!(run.confirmed_dead_after_drop && !run.timed_out, "{err}");
        assert_eq!(run.exit_code, Some(code), "{err}");
        err
    }
    fn check(&self, args: &[&str], code: i32) -> String {
        self.wait(self.spawn(args, Stdio::null(), "vm"), code, "vm")
    }
    fn hub(&self, kind: &str, nat: bool) -> Hub {
        let name = self.endpoint(kind);
        let mut args = vec!["hub", kind, "--listen", &name];
        if nat {
            args.push("--nat");
        }
        let (rx, tx) = io::pipe().unwrap();
        let mut child = self.spawn(&args, rx.into(), kind);
        let ready: serde_json::Value = until(|| {
            let bytes = fs::read(self.0.join(format!("{kind}.out"))).unwrap();
            assert!(
                child.try_wait().unwrap().is_none(),
                "{:?}",
                fs::read_to_string(self.0.join(format!("{kind}.err")))
            );
            bytes
                .ends_with(b"\n")
                .then(|| serde_json::from_slice(&bytes).unwrap())
        });
        assert_eq!(
            ready,
            serde_json::json!({"event":"ready","kind":kind,"listen":name,"pid":child.pid()})
        );
        Hub {
            child,
            tx,
            addr: address(&name),
            name,
            kind: kind.into(),
        }
    }
    fn stop(&self, mut hub: Hub, quit: bool) {
        if quit {
            hub.tx.write_all(b"ignored\nquit\r\n").unwrap();
        } else {
            drop(hub.tx);
        }
        self.wait(hub.child, 0, &hub.kind);
        if let IpcAddress::UnixSocket(path) = &hub.addr {
            assert!(!path.exists());
        }
        drop(IpcListener::bind(&hub.addr).unwrap());
    }
}

fn address(name: &str) -> IpcAddress {
    if cfg!(windows) {
        IpcAddress::NamedPipe(name.into())
    } else {
        IpcAddress::UnixSocket(name.into())
    }
}

struct Hub {
    child: ManagedChild,
    tx: io::PipeWriter,
    addr: IpcAddress,
    name: String,
    kind: String,
}
impl Drop for Rig {
    fn drop(&mut self) {
        if let Err(e) = fs::remove_dir_all(&self.0) {
            eprintln!("remove fixtures: {e}");
        }
    }
}

// IPv6 multicast DNS query for the AAAA record of vm.local.
fn mdns() -> Vec<u8> {
    let query = b"\0\0\0\0\0\x01\0\0\0\0\0\0\x02vm\x05local\0\0\x1c\0\x01";
    let n = (8 + query.len()) as u16;
    let mut frame = vec![
        0x33, 0x33, 0, 0, 0, 0xfb, 2, 0, 0, 0, 0, 1, 0x86, 0xdd, 0x60, 0, 0, 0,
    ];
    frame.extend(n.to_be_bytes());
    frame.extend([17, 255]);
    for ip in ["fe80::1", "ff02::fb"] {
        frame.extend(ip.parse::<std::net::Ipv6Addr>().unwrap().octets());
    }
    frame.extend([0x14, 0xe9, 0x14, 0xe9]);
    frame.extend(n.to_be_bytes());
    frame.extend([0, 0]);
    frame.extend(query);
    let mut sum = u32::from(n) + 17;
    for b in frame[22..].chunks(2) {
        sum += (u32::from(b[0]) << 8) + u32::from(b.get(1).copied().unwrap_or(0));
    }
    while sum > 0xffff {
        sum = (sum & 0xffff) + (sum >> 16);
    }
    frame[60..62].copy_from_slice(&(!(sum as u16)).to_be_bytes());
    frame
}

#[test]
fn switch_ipv6_mdns_with_and_without_nat() {
    let rig = Rig::new();
    for nat in [false, true] {
        let hub = rig.hub("net-switch", nat);
        rig.check(&["hub", "net-switch", "--listen", &hub.name], 1);
        let a = SwitchPort::connect(&hub.addr, nat).unwrap();
        let b = SwitchPort::connect(&hub.addr, nat).unwrap();
        assert_eq!(a.guest_ip().is_some(), nat);
        assert_eq!(a.send_frame(&mdns()).unwrap(), NetSend::Sent);
        assert_eq!(until(|| b.receive_frame().unwrap()), mdns());
        a.shutdown().unwrap();
        b.shutdown().unwrap();
        rig.stop(hub, nat);
    }
}

#[test]
fn wireless_ble_scan_and_awdl_data() {
    let rig = Rig::new();
    let hub = rig.hub("wireless-bus", false);
    let id = [2, 0, 0, 0, 0, 1];
    let a = WirelessBusPeer::connect(&hub.addr, id).unwrap();
    let b = WirelessBusPeer::connect(&hub.addr, [2, 0, 0, 0, 0, 2]).unwrap();
    assert!(
        b.try_batch(vec![
            Transmission::Subscribe(true),
            Transmission::Scan {
                enabled: true,
                filter_duplicates: true
            }
        ])
        .unwrap()
    );
    b.flush(TIMEOUT).unwrap();
    let ad = Advertising {
        kind: 0,
        random: false,
        address: id,
        channels: 7,
        interval: 32,
        data: vec![2, 1, 6],
    };
    assert!(
        a.try_batch(vec![
            Transmission::Advertise(Some(ad)),
            Transmission::Data(mdns())
        ])
        .unwrap()
    );
    let Reception::H4(bytes) = until(|| b.try_recv(Queue::Bluetooth).unwrap()) else {
        panic!("expected H4 advertising report")
    };
    assert_eq!(&bytes[..2], &[4, 0x3e]);
    assert_eq!(&bytes[7..13], &id);
    assert_eq!(&bytes[13..17], &[3, 2, 1, 6]);
    assert_eq!(
        until(|| b.try_recv(Queue::Data).unwrap()),
        Reception::Data(mdns())
    );
    a.shutdown().unwrap();
    b.shutdown().unwrap();
    rig.stop(hub, true);
}

struct Gadget;
impl HostUsbTransport for Gadget {
    fn speed(&self) -> HostUsbSpeed {
        HostUsbSpeed::Full
    }
    fn hotplug(&mut self) -> HostUsbResult<()> {
        Ok(())
    }
    fn unplug(&mut self) -> HostUsbResult<()> {
        Ok(())
    }
    fn cancel(&mut self, _: Option<u8>) -> HostUsbResult<()> {
        Ok(())
    }
    fn reset(&mut self) -> HostUsbResult<()> {
        Ok(())
    }
    fn transfer(&mut self, op: HostUsbTransfer, data: &mut [u8]) -> HostUsbResult<usize> {
        assert_eq!(op, HostUsbTransfer::Bulk(0x81));
        data.copy_from_slice(b"USB");
        Ok(data.len())
    }
}

#[test]
fn usb_relay_transfers_bytes_and_releases_listener() {
    let rig = Rig::new();
    let hub = rig.hub("usb-cable", false);
    let mut gadget =
        VirtualUsbCableGadget::connect(&hub.addr, HostUsbSpeed::Full, b"descriptor").unwrap();
    let host_addr = address(&format!("{}.host", hub.name));
    let listener = IpcListener::bind(&host_addr).unwrap();
    let mut request = IpcStream::connect(&hub.addr, TIMEOUT).unwrap();
    request.write_all(b"RHU1").unwrap();
    let mut host = VirtualUsbCableHost::accept(&listener, TIMEOUT).unwrap();
    assert_eq!(host.descriptors(), b"descriptor");
    let mut data = [0; 3];
    assert_eq!(host.bulk(0x81, &mut data), Err(HostUsbError::Nak));
    until(|| gadget.serve_one(&mut Gadget).unwrap().then_some(()));
    let n = until(|| match host.bulk(0x81, &mut data) {
        Err(HostUsbError::Nak) => None,
        r => Some(r.unwrap()),
    });
    assert_eq!(n, 3);
    assert_eq!(&data, b"USB");
    drop((host, listener, gadget, request));
    rig.stop(hub, false);
}

// A failed comparison traps via HVC #1 before writing any success marker.
fn guest() -> Vec<u8> {
    use fyrun_devices::PciSlot;
    use fyrun_machine_arm64::platform::{ECAM_BASE, PL011_BASE};
    fn mov(reg: u32, value: u32) -> [u32; 2] {
        [
            0x52800000 | (value & 0xffff) << 5 | reg,
            0x72a00000 | (value >> 16) << 5 | reg,
        ]
    }
    fn require(code: &mut Vec<u32>, base: u32, off: u32, word: u32) {
        code.push(0xb9400001 | ((off / 4) << 10) | (base << 5)); // ldr w1
        code.extend(mov(2, word));
        code.extend([0x6b02003f, 0x54000040, 0xd4000022]); // cmp, b.eq +8, hvc #1
    }
    let mut code = vec![];
    require(&mut code, 0, 0, 0x00020002);
    require(&mut code, 0, 24, 16 << 20);
    require(&mut code, 0, 108, 0x762d);
    code.push(0xf9403003); // ldr x3,[x0,#96] (identity mapping for raw images)
    require(&mut code, 3, 8, u32::from_le_bytes(*b"name"));
    require(&mut code, 3, 44, u32::from_le_bytes(*b"devi"));
    for (slot, id) in [
        (PciSlot::VirtioFs, 0x105a1af4),
        (PciSlot::VirtioConsole, 0x10431af4),
    ] {
        code.extend(mov(3, ECAM_BASE as u32 | ((slot as u32) << 15)));
        require(&mut code, 3, 0, id);
    }
    code.extend(mov(3, PL011_BASE as u32));
    for &b in b"BootArgs+ADT" {
        code.extend(mov(1, b.into()));
        code.push(0x39000061); // strb w1,[x3]
    }
    code.extend(mov(0, 0x84000008)); // PSCI SYSTEM_OFF
    code.push(0xd4000002);
    code.into_iter().flat_map(u32::to_le_bytes).collect()
}

#[test]
fn xnu_handoff_and_peripherals_on_both_arm64_entry_points() {
    let rig = Rig::new();
    let rf = rig.hub("wireless-bus", false);
    let switch = rig.hub("net-switch", true);
    let cable = rig.hub("usb-cable", false);
    let image = rig.0.join("guest.bin");
    fs::write(&image, guest()).unwrap();
    for entry in [
        &["arm64", "--xnu-boot"][..],
        &["run", "--xnu-boot", "--arch", "arm64"],
    ] {
        let gadget =
            VirtualUsbCableGadget::connect(&cable.addr, HostUsbSpeed::Full, b"USB").unwrap();
        let export = format!("data={}:ro", rig.0.display());
        let net = format!("switch:{}:nat", switch.name);
        let mut args = entry.to_vec();
        args.extend([
            "--image",
            image.to_str().unwrap(),
            "--memory-mib",
            "16",
            "--cmdline",
            "-v",
            "--virtio-fs",
            &export,
            "--virtio-console",
            "vm.agent",
            "--usb-uac",
            "--usb-trackpad",
            "--wireless-bus",
            &rf.name,
            "--net-mode",
            &net,
            "--usb-cable",
            &cable.name,
            "--budget",
            "5000",
        ]);
        let err = rig.check(&args, 0);
        assert!(err.contains("SystemOff"), "{err}");
        assert_eq!(fs::read(rig.0.join("vm.out")).unwrap(), b"BootArgs+ADT");
        drop(gadget);
    }
    rig.stop(cable, true);
    rig.stop(switch, true);
    rig.stop(rf, false);
}

#[test]
fn syntax_precedes_runtime_errors() {
    let rig = Rig::new();
    let image = rig.0.join("guest.bin");
    fs::write(&image, guest()).unwrap();
    let file = image.to_str().unwrap();
    for cmd in ["arm64", "run"] {
        for (flag, value) in [
            ("--virtio-fs", "bad"),
            ("--virtio-fs", "=dir"),
            ("--virtio-fs", "ok=:ro"),
            ("--virtio-fs", "a=dir:rw"),
            ("--net-mode", "switch:"),
            ("--net-mode", "bridge:"),
            ("--net-mode", "invalid"),
            ("--virtio-console", ""),
            ("--wireless-bus", ".."),
        ] {
            rig.check(
                &[
                    cmd,
                    "--kernel",
                    "absent",
                    "--reims-gpu-lib",
                    "missing",
                    flag,
                    value,
                ],
                2,
            );
        }
        assert!(
            rig.check(&[cmd, "--kernel", file, "--reims-gpu-lib", "missing"], 1)
                .contains("--reims-gpu-lib")
        );
        rig.check(&[cmd, "--kernel", "absent", "--usb-uac", "--usb-uac"], 2);
        rig.check(
            &[
                cmd,
                "--kernel",
                "absent",
                "--wireless-bus",
                "same",
                "--usb-cable",
                "same",
            ],
            2,
        );
    }
    for line in [
        "hub unknown --listen local",
        "hub usb-cable --listen local --nat",
        "hub net-switch --nat",
        "run --kernel k --net-mode nat --virtio-net",
        "arm64 --image k --net-mode nat --net-nat",
        "arm64 --image k --xnu-boot --dtb-out out",
        "arm64 --image k --xnu-boot --load-addr 0x100001000",
        "run --kernel k --gpu-dylib missing --reims-gpu-lib missing",
    ] {
        rig.check(&line.split_whitespace().collect::<Vec<_>>(), 2);
    }

    rig.check(
        &[
            "arm64",
            "--image",
            image.to_str().unwrap(),
            "--virtio-fs",
            "tag=missing-dir",
        ],
        1,
    );
    rig.check(
        &[
            "run",
            "--kernel",
            "k",
            "--wireless-bus",
            &rig.endpoint("missing"),
        ],
        1,
    );
    assert!(rig.check(&["hub", "--help"], 0).contains("wireless-bus"));
}

#[cfg(all(windows, target_arch = "x86_64"))]
#[test]
fn q35_wired_radio_and_usb_reach_reset_vector() {
    let rig = Rig::new();
    let rf = rig.hub("wireless-bus", false);
    let sw = rig.hub("net-switch", false);
    let image = rig.0.join("reset.bin");
    let mut code = [0xff; 4096];
    // Reset control port 0xcf9, full reset request.
    code[4080..4086].copy_from_slice(&[0xba, 0xf9, 0x0c, 0xb0, 6, 0xee]);
    fs::write(&image, code).unwrap();
    rig.check(
        &[
            "run",
            "--firmware-code",
            image.to_str().unwrap(),
            "--memory-mib",
            "32",
            "--xhci",
            "--usb-uac",
            "--usb-trackpad",
            "--virtio-console",
            "agent",
            "--virtio-fs",
            &format!("data={}:ro", rig.0.display()),
            "--net-mode",
            &format!("switch:{}", sw.name),
            "--wireless-bus",
            &rf.name,
            "--timeout-secs",
            "3",
        ],
        10,
    );
    rig.stop(rf, true);
    rig.stop(sw, false);
}
