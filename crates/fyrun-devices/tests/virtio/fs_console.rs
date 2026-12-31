use super::support::*;
use std::{fs, path::PathBuf};

struct Export(PathBuf);
impl Export {
    fn new() -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../.debug")
            .join(format!(
                "fs-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, SeqCst)
            ));
        fs::create_dir(&dir).unwrap();
        fs::create_dir(dir.join("share")).unwrap();
        Self(dir)
    }
    fn local(&self, ro: bool) -> LocalDirFsBackend {
        LocalDirFsBackend::new(self.0.join("share"), ro)
            .unwrap()
            .with_capacity(|_| Ok([1024, 800, 700]))
    }
    fn guest(&self, ro: bool, dax: Option<u64>) -> Guest {
        Guest::new(|m, i| VirtioPci::fs(m, i, 19, self.local(ro), "共享", 2, dax).unwrap())
    }
}
impl Drop for Export {
    fn drop(&mut self) {
        fs::remove_dir_all(&self.0).unwrap();
    }
}
fn u32_at(data: &[u8], i: usize) -> u32 {
    u32::from_le_bytes(data[i..i + 4].try_into().unwrap())
}
fn u64_at(data: &[u8], i: usize) -> u64 {
    u64::from_le_bytes(data[i..i + 8].try_into().unwrap())
}

fn audit(g: &Guest, id: u32, sub: u32, len: u32, queues: u64, dax: bool) {
    let d = &g.d;
    assert_eq!(d.config_read(0, 4).unwrap(), id << 16 | 0x1af4);
    assert_eq!(d.config_read(46, 2).unwrap(), sub);
    assert_ne!(d.offered_features() & VERSION_1, 0);
    d.config_write(4, 2, 6).unwrap();
    assert_eq!(read(d, 18, 2), queues);
    assert_eq!(d.config_read(0x34, 1).unwrap(), 0x40);
    assert_eq!(d.config_read(0x40, 1).unwrap(), 0x11);
    let mut ptr = d.config_read(0x41, 1).unwrap() as u16;
    for (kind, size, offset, region) in [
        (1, 16, COMMON, 56),
        (2, 20, NOTIFY, 16.max(4 * queues as u32)),
        (3, 16, ISR, 1),
        (4, 16, DEVICE, len),
        (5, 20, 0, 0),
        (8, 24, 0, 0),
    ] {
        if kind == 8 && !dax {
            break;
        }
        assert_eq!(d.config_read(ptr, 1).unwrap(), 9);
        assert_eq!(d.config_read(ptr + 2, 2).unwrap(), kind << 8 | size);
        assert_eq!(
            d.config_read(ptr + 4, 4).unwrap(),
            if kind == 8 { 4 } else { 0 }
        );
        assert_eq!(d.config_read(ptr + 8, 4).unwrap(), offset as u32);
        assert_eq!(d.config_read(ptr + 12, 4).unwrap(), region);
        if kind == 8 {
            assert_eq!(d.config_read(ptr + 16, 4).unwrap(), 0);
            assert_eq!(d.config_read(ptr + 20, 4).unwrap(), 2);
        }
        ptr = d.config_read(ptr + 1, 1).unwrap() as u16;
    }
    assert_eq!(ptr, 0);
}

#[test]
fn filesystem_identity_tags_bar_sizing_and_reset() {
    let root = Export::new();
    for (tag, n, dax) in [
        ("", 1, None),
        ("a\0b", 1, None),
        ("share", 0, None),
        ("share", 1, Some(20480)),
        (&"共".repeat(13), 1, None),
    ] {
        assert!(
            VirtioPci::fs(
                ram(),
                Arc::new(Irq::default()),
                19,
                root.local(false),
                tag,
                n,
                dax
            )
            .is_err()
        );
    }
    let plain = root.guest(false, None);
    audit(&plain, 0x105a, 26, 40, 3, false);
    assert_eq!(plain.d.slot(), PciSlot::VirtioFs);
    assert_eq!(plain.d.config_read(0x20, 4).unwrap(), 0);
    let g = root.guest(false, Some(1 << 33));
    let d = &g.d;
    audit(&g, 0x105a, 26, 40, 3, true);
    assert_eq!(&read(d, DEVICE, 8).to_le_bytes()[..6], "共享".as_bytes());
    assert_eq!(read(d, DEVICE + 32, 4), 0);
    assert_eq!(read(d, DEVICE + 36, 4), 2);
    d.config_write(0x20, 4, u32::MAX).unwrap();
    d.config_write(0x24, 4, u32::MAX).unwrap();
    assert_eq!(d.config_read(0x20, 4).unwrap(), 12);
    assert_eq!(d.config_read(0x24, 4).unwrap(), 0xffff_fffe);
    d.config_write(0x24, 4, 6).unwrap();
    d.reset().unwrap();
    assert_eq!(d.bar4_gpa().unwrap(), Some(6 << 32));
    roundtrip(d);
}

fn packet(op: u32, node: u64, b: &[u8]) -> Vec<u8> {
    let mut v = words(&[40 + b.len() as u32, op]);
    v.extend(0x1122_3344_5566_7788u64.to_le_bytes());
    v.extend(node.to_le_bytes());
    v.resize(40, 0);
    v.extend(b);
    v
}
fn call(g: &Guest, op: u32, node: u64, b: &[u8], errno: i32) -> Vec<u8> {
    let q = if matches!(op, 2 | 42 | 36) {
        0
    } else if op == 15 {
        2
    } else {
        1
    };
    let msg = packet(op, node, b);
    let silent = matches!(op, 2 | 42);
    let response = g.submit(q, &msg, if silent { 0 } else { 8192 });
    if silent {
        assert!(response.is_empty());
        return response;
    }
    assert_eq!(u32_at(&response, 0) as usize, response.len());
    assert_eq!(u32_at(&response, 4) as i32, -errno, "op {op}");
    assert_eq!(response[8..16], msg[8..16]);
    response[16..].to_vec()
}
fn init(g: &Guest) {
    g.start();
    let out = call(g, 26, 0, &words(&[7, 38, 65536, u32::MAX]), 0);
    assert_eq!(out.len(), 64);
    assert_eq!(&out[..8], words(&[7, 31]));
    assert_eq!(u32_at(&out, 20), 131072);
    assert_eq!(u32_at(&out, 28), 32);
}
fn io(fh: u64, n: u32) -> Vec<u8> {
    let mut b = fh.to_le_bytes().to_vec();
    b.extend(words(&[0, 0, n]));
    b.resize(40, 0);
    b
}

fn save(d: &VirtioPci) -> Vec<u8> {
    let mut bytes = vec![];
    d.save_to(&mut bytes).unwrap();
    bytes
}
fn resign(bytes: &mut Vec<u8>) {
    let check = bytes.iter().fold(2166136261u32, |a, x| {
        (a ^ u32::from(*x)).wrapping_mul(16777619)
    });
    bytes.extend(check.to_le_bytes());
}
fn roundtrip(d: &VirtioPci) {
    assert!(d.save_to(&mut Vec::new()).is_err());
    d.quiesce().unwrap();
    let good = save(d);
    let mut bad = good.clone();
    bad[18] ^= 1;
    let mut tail = good[..good.len() - 4].to_vec();
    tail.push(0);
    resign(&mut tail);
    let mut corrupt = good[..good.len() - 4].to_vec();
    let last = corrupt.len() - 1;
    corrupt[last] = 255;
    resign(&mut corrupt);
    for b in [&bad, &tail, &corrupt] {
        assert!(d.load_from(1, &mut b.as_slice()).is_err());
        assert_eq!(save(d), good);
    }
    d.load_from(1, &mut good.as_slice()).unwrap();
    assert_eq!(save(d), good);
    d.resume().unwrap();
    assert!(d.load_from(1, &mut good.as_slice()).is_err());
}

#[test]
fn fuse_real_export_lifecycle_and_live_handle_restore() {
    let root = Export::new();
    let g = root.guest(false, None);
    init(&g);
    let dir = u64_at(
        &call(&g, 9, 1, &[&words(&[0o755, 0])[..], b"dir\0"].concat(), 0),
        0,
    );
    let create = [&words(&[2, 0o644, 0, 0])[..], b"abc\0"].concat();
    let file = call(&g, 35, dir, &create, 0);
    let ino = u64_at(&file, 0);
    let fh = u64_at(&file, 128);
    assert_eq!(u64_at(&call(&g, 1, dir, b"abc\0", 0), 0), ino);
    let write = [&io(fh, 5)[..], b"hello"].concat();
    assert_eq!(call(&g, 16, ino, &write, 0), words(&[5, 0]));
    call(&g, 20, ino, &io(fh, 0)[..16], 0);
    call(&g, 25, ino, &io(fh, 0)[..24], 0);
    roundtrip(&g.d);
    assert_eq!(call(&g, 15, ino, &io(fh, 9), 0), b"hello");
    assert_eq!(u64_at(&call(&g, 3, ino, &[0; 16], 0), 24), 5);
    let mut set = words(&[1 | 8 | 16 | 32, 0, 0, 0, 2]);
    set.resize(88, 0);
    set[32..40].copy_from_slice(&1_600_000_000u64.to_le_bytes());
    set[40..48].copy_from_slice(&1_700_000_000u64.to_le_bytes());
    set[68..72].copy_from_slice(&0o600u32.to_le_bytes());
    let attr = call(&g, 4, ino, &set, 0);
    assert_eq!(u64_at(&attr, 24), 2);
    assert_eq!(u64_at(&attr, 48), 1_700_000_000);
    assert_eq!(u32_at(&attr, 76), 0o100600);
    assert_eq!(fs::read(root.0.join("share/dir/abc")).unwrap(), b"he");
    call(&g, 18, ino, &io(fh, 0)[..24], 0);
    let reopened = u64_at(&call(&g, 14, ino, &[0; 8], 0), 0);
    assert_eq!(call(&g, 15, ino, &io(reopened, 3), 0), b"he");
    call(&g, 18, ino, &io(reopened, 0)[..24], 0);
    let dh = u64_at(&call(&g, 27, dir, &[0; 8], 0), 0);
    for (op, skip) in [(28, 0), (44, 128)] {
        let page = call(&g, op, dir, &io(dh, 512), 0);
        assert_eq!(page.len(), skip + 32);
        assert_eq!(&page[skip + 24..skip + 27], b"abc");
        assert_eq!(u64_at(&page, skip + 8), 1);
        if op == 44 {
            assert_eq!(u64_at(&page, 0), ino);
        }
    }
    call(&g, 29, dir, &io(dh, 0)[..24], 0);
    call(&g, 45, dir, &[&io(dir, 0)[..16], b"abc\0xyz\0"].concat(), 0);
    call(
        &g,
        12,
        dir,
        &[&dir.to_le_bytes()[..], b"xyz\0file\0"].concat(),
        0,
    );
    call(&g, 1, dir, b"abc\0", 2);
    call(&g, 11, 1, b"dir\0", 39);
    call(&g, 10, dir, b"file\0", 0);
    call(&g, 11, 1, b"dir\0", 0);
    let stats = call(&g, 17, 1, &[], 0);
    assert_eq!(stats.len(), 80);
    assert_eq!(u64_at(&stats, 16), 700);
    call(&g, 2, ino, &3u64.to_le_bytes(), 0);
    call(
        &g,
        42,
        0,
        &[
            &1u64.to_le_bytes()[..],
            &dir.to_le_bytes(),
            &1u64.to_le_bytes(),
        ]
        .concat(),
        0,
    );
    assert_eq!(u64_at(&call(&g, 17, 1, &[], 0), 32), 65535);
    call(&g, 36, 0, &[0; 8], 11);
    call(&g, 38, 0, &[], 0);
    call(&g, 17, 1, &[], 71);
}

#[test]
fn hostile_names_headers_readonly_and_reference_lifetime() {
    let root = Export::new();
    let share = root.0.join("share");
    fs::write(share.join("a"), b"safe").unwrap();
    fs::create_dir(root.0.join("outside")).unwrap();
    let target = root.0.join("outside").canonicalize().unwrap();
    #[cfg(windows)]
    std::os::windows::fs::symlink_dir(target, share.join("escape")).unwrap();
    #[cfg(unix)]
    std::os::unix::fs::symlink(target, share.join("escape")).unwrap();
    let g = root.guest(false, None);
    init(&g);
    for name in ["../", "..", "/a", "a/b", "a\0b", "escape"] {
        call(&g, 1, 1, format!("{name}\0").as_bytes(), 13);
    }
    #[cfg(windows)]
    for name in ["..\\a", "a:ads", "NUL.txt", "a."] {
        call(&g, 1, 1, format!("{name}\0").as_bytes(), 13);
    }
    for n in 0..40 {
        let r = g.submit(1, &packet(3, 1, &[0; 16])[..n], 128);
        if n < 16 {
            assert!(r.is_empty());
        } else {
            assert_eq!(u32_at(&r, 4) as i32, -22);
        }
    }
    let create = [&words(&[2, 0o644, 0, 0])[..], b"new\0"].concat();
    g.submit(1, &packet(35, 1, &create), 24);
    assert!(!share.join("new").exists());
    call(&g, 35, 1, &[&create[..16], b"a\0"].concat(), 17);
    call(&g, 99, 1, &[], 38);
    call(&g, 14, 1, &[0; 8], 21);
    let ino = u64_at(&call(&g, 1, 1, b"a\0", 0), 0);
    call(&g, 27, ino, &[0; 8], 20);
    call(&g, 1, 1, b"a\0", 0);
    call(&g, 2, ino, &1u64.to_le_bytes(), 0);
    call(&g, 3, ino, &[0; 16], 0);
    call(&g, 2, ino, &1u64.to_le_bytes(), 0);
    call(&g, 3, ino, &[0; 16], 2);
    let ro = root.guest(true, None);
    init(&ro);
    call(&ro, 35, 1, &create, 30);
    call(&ro, 10, 1, b"a\0", 30);
    call(&ro, 4, 1, &[0; 88], 30);
    assert_eq!(fs::read(share.join("a")).unwrap(), b"safe");
}

#[derive(Default)]
struct Sink {
    blocked: AtomicBool,
    tx: Mutex<Vec<(u32, Vec<u8>)>>,
}
impl ConsoleBackend for Sink {
    fn send(&self, id: u32, b: &[u8]) -> Res<SendOutcome> {
        if self.blocked.load(SeqCst) {
            return Ok(SendOutcome::WouldBlock);
        }
        self.tx.lock().unwrap().push((id, b.to_vec()));
        Ok(SendOutcome::Sent)
    }
}
fn console() -> (Guest, Arc<Sink>) {
    let sink = Arc::new(Sink::default());
    let g = Guest::new(|m, i| VirtioPci::console(m, i, 19, sink.clone(), 8, 80, 25).unwrap());
    (g, sink)
}
fn tx(g: &Guest, i: u16, b: &[u8]) {
    g.put(0x30000, b);
    g.desc(base(i), 0x30000, b.len() as u32, 0, 0);
    g.post(i, 0);
    g.kick(i);
}
fn rx(g: &Guest, i: u16, n: u32) -> Vec<u8> {
    let old = g.idx(used(i));
    g.desc(base(i), 0x50000, n, 2, 0);
    g.post(i, 0);
    g.kick(i);
    assert_eq!(g.idx(used(i)), old + 1);
    g.get(0x50000, g.len(i, old) as usize)
}

#[test]
fn single_port_burst_pending_rx_tx_and_rollback() {
    let (g, sink) = console();
    audit(&g, 0x1043, 3, 12, 18, false);
    assert_eq!(g.d.slot(), PciSlot::VirtioConsole);
    assert_eq!(read(&g.d, DEVICE + 4, 4), 8);
    setup(&g.d, VERSION_1 | CONSOLE_SIZE);
    sink.blocked.store(true, SeqCst);
    tx(&g, 1, b"once");
    assert_eq!(g.idx(used(1)), 0);
    let burst: Vec<_> = (0..CONSOLE_BUFFER + 1).map(|i| i as u8).collect();
    assert_eq!(g.d.console_write(0, &burst).unwrap(), CONSOLE_BUFFER);
    assert_eq!(g.d.console_write(0, b"x").unwrap(), 0);
    roundtrip(&g.d);
    sink.blocked.store(false, SeqCst);
    g.d.poll().unwrap();
    assert_eq!(g.idx(used(1)), 1);
    assert_eq!(*sink.tx.lock().unwrap(), [(0, b"once".to_vec())]);
    let mut got = rx(&g, 0, 13);
    assert_eq!(g.d.console_write(0, &burst[CONSOLE_BUFFER..]).unwrap(), 1);
    while got.len() < burst.len() {
        got.extend(rx(&g, 0, 4096));
    }
    assert_eq!(got, burst);
    g.desc(base(0), 0x50000, 4, 2, 0);
    g.post(0, 0);
    g.kick(0);
    g.d.console_write(0, b"late").unwrap();
    assert_eq!(g.get(0x50000, 4), b"late");
}

#[test]
fn multiport_guest_agent_controls_and_high_queue_numbers() {
    let (g, sink) = console();
    let name = "org.qemu.guest_agent.0";
    g.d.console_add_port(7, name).unwrap();
    g.start();
    tx(&g, 3, &words(&[u32::MAX, 1 << 16]));
    assert_eq!(rx(&g, 2, 64), words(&[0, 1]));
    assert_eq!(rx(&g, 2, 64), words(&[7, 1]));
    tx(&g, 3, &words(&[7, 3 | 1 << 16]));
    roundtrip(&g.d);
    assert_eq!(
        rx(&g, 2, 64),
        [&words(&[7, 7])[..], name.as_bytes()].concat()
    );
    assert_eq!(rx(&g, 2, 64), words(&[7, 6 | 1 << 16]));
    tx(&g, 3, &words(&[7, 6 | 1 << 16]));
    assert_eq!(g.d.console_write(7, b"ping").unwrap(), 4);
    assert_eq!(rx(&g, 16, 128), b"ping");
    sink.blocked.store(true, SeqCst);
    tx(&g, 17, b"pong");
    assert!(g.d.console_remove_port(7).is_err());
    sink.blocked.store(false, SeqCst);
    g.d.poll().unwrap();
    assert_eq!(*sink.tx.lock().unwrap(), [(7, b"pong".to_vec())]);
    tx(&g, 3, &words(&[0, 3 | 1 << 16]));
    assert_eq!(rx(&g, 2, 64), words(&[0, 4 | 1 << 16]));
    assert_eq!(rx(&g, 2, 64), words(&[0, 6 | 1 << 16]));
    g.d.console_resize(120, 40).unwrap();
    assert_eq!(rx(&g, 2, 64), words(&[0, 5, 120 | 40 << 16]));
    assert_eq!(read(&g.d, DEVICE, 4), 120 | 40 << 16);
    g.d.console_set_open(7, false).unwrap();
    assert_eq!(rx(&g, 2, 64), words(&[7, 6]));
    g.d.console_remove_port(7).unwrap();
    assert_eq!(rx(&g, 2, 64), words(&[7, 2]));
    assert!(g.d.console_write(7, b"offline").is_err());
    g.d.reset().unwrap();
    assert_eq!(read(&g.d, DEVICE + 4, 4), 8);
}

#[test]
fn hiprio_completes_during_reentrant_normal_backend_io() {
    thread_local! { static DEVICE:std::cell::RefCell<Option<Guest>>=const {std::cell::RefCell::new(None)}; }
    let root = Export::new();
    fs::write(root.0.join("share/a"), b"a").unwrap();
    let local = root.local(false).with_capacity(|_| {
        DEVICE.with_borrow(|g| {
            let g = g.as_ref().unwrap();
            call(g, 36, 0, &1u64.to_le_bytes(), 11);
            call(g, 2, 2, &1u64.to_le_bytes(), 0);
            assert!(g.d.quiesce().is_err());
        });
        Ok([1; 3])
    });
    let g = Guest::new(|m, i| VirtioPci::fs(m, i, 19, local, "reentrant", 1, None).unwrap());
    init(&g);
    assert_eq!(u64_at(&call(&g, 1, 1, b"a\0", 0), 0), 2);
    DEVICE.set(Some(Guest {
        d: g.d.clone(),
        m: g.m.clone(),
        irq: g.irq.clone(),
    }));
    call(&g, 17, 1, &[], 0);
    DEVICE.set(None);
    call(&g, 3, 2, &[0; 16], 2);
    roundtrip(&g.d);
}

#[test]
fn restore_rejects_missing_export_entry_and_replaces_console_state() {
    let root = Export::new();
    let path = root.0.join("share/file");
    fs::write(&path, b"v1").unwrap();
    let g = root.guest(false, None);
    init(&g);
    call(&g, 1, 1, b"file\0", 0);
    g.d.quiesce().unwrap();
    let saved = save(&g.d);
    let target = root.guest(false, None);
    target.d.quiesce().unwrap();
    let before = save(&target.d);
    fs::remove_file(&path).unwrap();
    assert!(target.d.load_from(1, &mut saved.as_slice()).is_err());
    assert_eq!(save(&target.d), before);
    fs::write(&path, b"v1").unwrap();
    target.d.load_from(1, &mut saved.as_slice()).unwrap();
    assert_eq!(save(&target.d), saved);

    let (g, _) = console();
    setup(&g.d, VERSION_1 | CONSOLE_SIZE);
    g.d.console_write(0, b"saved").unwrap();
    g.d.quiesce().unwrap();
    let state = save(&g.d);
    g.d.resume().unwrap();
    g.d.console_resize(90, 40).unwrap();
    g.d.console_write(0, b"later").unwrap();
    g.d.quiesce().unwrap();
    g.d.load_from(1, &mut state.as_slice()).unwrap();
    g.d.resume().unwrap();
    assert_eq!(read(&g.d, DEVICE, 4), 80 | 25 << 16);
    assert_eq!(rx(&g, 0, 32), b"saved");
}
