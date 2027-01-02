//! End-to-end integration tests for `fyrun img` (zero external `qemu-img`).

use fyrun_storage::{BackingPolicy, BlockBackend, Qcow2Backend};
use fyrun_testkit::{process::ManagedChild, x86::OwnedTempDir};
use serde_json::Value;
use std::{
    fs::{self, File},
    path::Path,
    process::{Command, Stdio},
    time::Duration,
};

fn scratch() -> OwnedTempDir {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../.debug/tmp");
    OwnedTempDir::create(&dir, "cli_img").unwrap()
}
fn run_at(cwd: Option<&Path>, args: &[&str], code: i32) -> String {
    let logs = scratch();
    let file = |name| File::create(logs.path().join(name)).unwrap();
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_fyrun"));
    cmd.args(args)
        .stdin(Stdio::null())
        .stdout(file("out"))
        .stderr(file("err"));
    if let Some(d) = cwd {
        cmd.current_dir(d);
    }
    let child = ManagedChild::spawn(&mut cmd).unwrap();
    let result = child.wait_or_terminate(Duration::from_secs(30)).unwrap();
    let stdout = fs::read_to_string(logs.path().join("out")).unwrap();
    let err = fs::read_to_string(logs.path().join("err")).unwrap();
    assert!(!result.timed_out, "hung: {args:?} {err}");
    assert!(result.confirmed_dead_after_drop, "survivor: {args:?}");
    assert_eq!(result.exit_code, Some(code), "{args:?}\n{stdout}\n{err}");
    stdout
}
fn run(code: i32, args: &[&str]) -> String {
    run_at(None, args, code)
}
fn img(sub: &str, args: &[&str], code: i32) -> String {
    run(code, &[&["img", sub][..], args].concat())
}
fn create(args: &[&str], code: i32) {
    img("create", args, code);
}
fn convert(args: &[&str], code: i32) {
    img("convert", args, code);
}
fn ps(p: &Path) -> &str {
    p.to_str().expect("utf8 path")
}
fn info_json(p: &Path) -> Value {
    serde_json::from_str(&run(0, &["img", "info", "--json", ps(p)])).expect("valid JSON")
}
fn mkdir(dir: &Path, name: &str) -> std::path::PathBuf {
    let path = dir.join(name);
    fs::create_dir(&path).unwrap();
    path
}
fn patterned(size: usize, seed: usize) -> Vec<u8> {
    let mut v = vec![0u8; size];
    for off in [0usize, 4096, 65536, 131_072, size - 4096] {
        for i in 0..2048 {
            v[off + i] = ((i * 31 + off + seed) % 251 + 1) as u8;
        }
    }
    v
}
#[test]
fn create_qcow2_variants_and_info() {
    let dir = scratch();
    let tmp = dir.path();
    let q = &tmp.join("default.qcow2").display().to_string();
    create(&[q, "2M"], 0);
    let text = run(0, &["img", "info", q]);
    assert!(text.contains("format: qcow2") && text.contains("cluster_size: 65536"));
    let map = |p: &str| serde_json::from_str::<Vec<Value>>(&img("map", &["--json", p], 0)).unwrap();
    let empty = map(q);
    assert_eq!(empty.len(), 1);
    assert_eq!(empty[0]["present"], false);
    assert_eq!(empty[0]["zero"], true);
    let info = info_json(Path::new(q));
    assert_eq!(info["format"], "qcow2");
    assert_eq!(info["virtual_size"], 2 * 1024 * 1024);
    assert_eq!(info["cluster_size"], 65536);
    assert_eq!(info["version"], 3);
    assert!(info["backing_file"].is_null());
    let c12 = tmp.join("c12.qcow2");
    create(&["--cluster-bits", "12", ps(&c12), "1KiB"], 0);
    assert_eq!(info_json(&c12)["cluster_size"], 4096);
    let base = tmp.join("base.raw");
    create(&["-f", "raw", ps(&base), "1mib"], 0);
    let ov = tmp.join("overlay.qcow2");
    create(&["--backing", "base.raw", ps(&ov), "1G"], 0);
    assert_eq!(map(ps(&base))[0]["data"], false);
    fs::write(&base, vec![5; 1 << 20]).unwrap();
    assert_eq!(map(ps(&base))[0]["data"], true);
    let rows = map(ps(&ov));
    assert_eq!(rows[0]["depth"], 1);
    assert_eq!(rows[0]["length"], 1 << 20);
    assert_eq!(rows[1]["start"], 1 << 20);
    for path in [q.as_str(), ps(&ov)] {
        let disk = Qcow2Backend::open_read_write(path).unwrap();
        disk.write_at(0, &[8; 512]).unwrap();
        drop(disk);
        let row = &map(path)[0];
        assert_eq!(row["depth"], 0);
        assert_eq!(row["data"], true);
    }
    let oi = info_json(&ov);
    assert_eq!(oi["backing_file"], "base.raw");
    assert_eq!(oi["virtual_size"], 1024 * 1024 * 1024);
    let hdr = fs::read(&ov).unwrap();
    assert_eq!(&hdr[128..136], b"base.raw");
    assert!(hdr[136..65536].iter().all(|&x| x == 0), "stale backing");
    for bits in ["8", "22", "abc"] {
        let bad = &tmp.join("badbits.qcow2").display().to_string();
        create(&["--cluster-bits", bits, bad, "1M"], 2);
        assert!(!Path::new(bad).exists());
    }
}
#[test]
fn create_raw_and_overwrite_safety() {
    let dir = scratch();
    let tmp = dir.path();
    let r = &tmp.join("disk.raw").display().to_string();
    create(&["-f", "raw", r, "1M"], 0);
    assert_eq!(fs::metadata(r).unwrap().len(), 1024 * 1024);
    let ri = info_json(Path::new(r));
    assert_eq!(ri["format"], "raw");
    assert!(ri["cluster_size"].is_null() && ri["version"].is_null());
    for bad_size in ["513", "0", "0K", "10X", "18446744073709551615K", "-512"] {
        let b = &tmp.join("bad.raw").display().to_string();
        create(&["-f", "raw", b, bad_size], 2);
        assert!(!Path::new(b).exists());
    }
    create(&["-f", "raw", "--backing", "b", r, "1M"], 2);
    create(&["-f", "raw", "--cluster-bits", "12", r, "1M"], 2);
    create(&["-f", "raw", r, "2M"], 1);
    assert_eq!(fs::metadata(r).unwrap().len(), 1024 * 1024);
    create(&["-f", "raw", "--overwrite", r, "2M"], 0);
    assert_eq!(fs::metadata(r).unwrap().len(), 2 * 1024 * 1024);
    let qc = tmp.join("keep.qcow2");
    create(&[ps(&qc), "1M"], 0);
    let before = fs::read(&qc).unwrap();
    create(&["--overwrite", "--backing", "nope.raw", ps(&qc), "2M"], 1);
    assert_eq!(fs::read(&qc).unwrap(), before);
    assert_eq!(fs::read_dir(tmp).unwrap().count(), 2);
}
#[test]
fn info_errors_and_help_exit_codes() {
    let dir = scratch();
    let tmp = dir.path();
    for h in ["--help", "-h"] {
        assert!(run(0, &["img", h]).contains("fyrun img create"));
    }
    run(2, &["img"]);
    run(2, &["img", "bogus"]);
    run(2, &["img", "create", "--nope", "x", "1M"]);
    run(2, &["img", "info"]);
    run(1, &["img", "info", ps(&tmp.join("missing"))]);
    run(0, &["--help"]);
    let bad = tmp.join("corrupt.qcow2");
    fs::write(&bad, b"QFI\xfb\x00\x00\x00\x03").unwrap();
    run(1, &["img", "info", ps(&bad)]);
}
#[test]
fn convert_roundtrip_and_same_file_safety() {
    let dir = scratch();
    let tmp = dir.path();
    let src = tmp.join("src.raw");
    let expected = patterned(4 * 1024 * 1024, 7);
    fs::write(&src, &expected).unwrap();
    let (qb, bb) = (tmp.join("mid.qcow2"), tmp.join("back.raw"));
    let (s, q, b) = (ps(&src), ps(&qb), ps(&bb));
    convert(&["-O", "qcow2", s, q], 0);
    convert(&["-O", "raw", q, b], 0);
    assert_eq!(fs::read(b).unwrap(), expected);
    let w = &tmp.join("wrong.raw").display().to_string();
    convert(&["-f", "qcow2", "-O", "raw", s, w], 2);
    assert!(!Path::new(w).exists());
    convert(&["-O", "raw", q, b], 1);
    convert(&["-O", "raw", "--overwrite", q, b], 0);
    assert_eq!(fs::read(b).unwrap(), expected);
    let x = &tmp.join("x").display().to_string();
    convert(&["-O", "raw", "--cluster-bits", "12", q, x], 2);
    convert(&[q, x], 2);
    convert(&["-O", "qcow2", x, ps(&tmp.join("z"))], 1);
    convert(&["-O", "raw", s, s], 2);
    convert(&["--overwrite", "-O", "raw", s, s], 2);
    #[cfg(windows)]
    {
        let upper = tmp.join("SRC.RAW");
        convert(&["--overwrite", "-O", "qcow2", s, ps(&upper)], 2);
    }
    assert_eq!(fs::read(&src).unwrap(), expected);
    assert_eq!(fs::read_dir(tmp).unwrap().count(), 3);
}
#[test]
fn convert_same_format_and_backing_regressions() {
    let dir = scratch();
    let tmp = dir.path();
    let (da, db) = (mkdir(tmp, "A"), mkdir(tmp, "B"));
    let (ba, bb) = (da.join("base.raw"), db.join("base.raw"));
    let (ya, yb) = (patterned(1024 * 1024, 11), patterned(1024 * 1024, 99));
    fs::write(&ba, &ya).unwrap();
    fs::write(&bb, &yb).unwrap();
    let ov = da.join("overlay.qcow2");
    let o = ps(&ov);
    let args = ["img", "create", "--backing", "base.raw", o, "1M"];
    run_at(Some(&db), &args, 0);
    assert_eq!(info_json(&ov)["backing_file"], "base.raw");
    let fr = da.join("flat.raw");
    convert(&["-O", "raw", o, ps(&fr)], 0);
    assert_eq!(fs::read(&fr).unwrap(), ya);
    let cq = db.join("copy.qcow2");
    convert(&["-O", "qcow2", "--cluster-bits", "13", o, ps(&cq)], 0);
    let ci = info_json(&cq);
    assert!(ci["backing_file"].is_null() && ci["cluster_size"] == 8192);
    let cr = db.join("copy.raw");
    convert(&["-O", "raw", ps(&cq), ps(&cr)], 0);
    assert_eq!(fs::read(&cr).unwrap(), ya);
    assert_ne!(fs::read(&cr).unwrap(), yb);
    let rc = tmp.join("copy.raw");
    convert(&["-O", "raw", ps(&ba), ps(&rc)], 0);
    assert_eq!(fs::read(&rc).unwrap(), ya);
    let flat_dst = tmp.join("flat.raw");
    convert(&["-O", "qcow2", o, ps(&flat_dst)], 0);
    let fi = info_json(&flat_dst);
    assert!(fi["format"] == "qcow2" && fi["backing_file"].is_null());
    let a_before = fs::read(&ba).unwrap();
    convert(&["--overwrite", "-O", "raw", o, ps(&ba)], 2);
    convert(&["--overwrite", "-O", "qcow2", o, ps(&ba)], 2);
    assert_eq!(fs::read(&ba).unwrap(), a_before);
}
#[test]
fn create_backing_chain_self_and_ancestor_protection() {
    let dir = scratch();
    let tmp = dir.path();
    let sub = mkdir(tmp, "sub");
    let raw_bytes = patterned(1024 * 1024, 5);
    fs::write(sub.join("disk.raw"), &raw_bytes).unwrap();
    let reject = |name, dst| {
        let args = ["img", "create", "--backing", name, "--overwrite", dst, "1M"];
        run_at(Some(tmp), &args, 2);
    };
    reject("disk.raw", "sub/disk.raw");
    assert_eq!(fs::read(sub.join("disk.raw")).unwrap(), raw_bytes);
    fs::write(tmp.join("disk.qcow2"), b"decoy").unwrap();
    let dq = sub.join("disk.qcow2");
    create(&[ps(&dq), "1M"], 0);
    let dq_before = fs::read(&dq).unwrap();
    reject("disk.qcow2", "sub/disk.qcow2");
    assert_eq!(fs::read(&dq).unwrap(), dq_before);
    fs::write(sub.join("base.raw"), patterned(1024 * 1024, 3)).unwrap();
    let (o1, o2) = (sub.join("ov1.qcow2"), sub.join("ov2.qcow2"));
    create(&["--backing", "base.raw", ps(&o1), "1M"], 0);
    create(&["--backing", "ov1.qcow2", ps(&o2), "1M"], 0);
    let o1_before = fs::read(&o1).unwrap();
    reject("ov2.qcow2", ps(&o1));
    assert_eq!(fs::read(&o1).unwrap(), o1_before);
    // Resolve backing relative to the destination, even with a decoy in cwd.
    let (adir, bdir) = (mkdir(tmp, "adir"), mkdir(tmp, "bdir"));
    fs::write(adir.join("base.raw"), patterned(1024 * 1024, 77)).unwrap();
    fs::write(bdir.join("base.raw"), patterned(1024 * 1024, 200)).unwrap();
    let aov = adir.join("ov.qcow2");
    let args = ["img", "create", "--backing", "base.raw", ps(&aov), "1M"];
    run_at(Some(&bdir), &args, 0);
    let out_raw = tmp.join("adir_flat.raw");
    convert(&["-O", "raw", ps(&aov), ps(&out_raw)], 0);
    let base = fs::read(adir.join("base.raw")).unwrap();
    assert_eq!(fs::read(&out_raw).unwrap(), base);
    let (ghost, okp) = (tmp.join("ghost.qcow2"), tmp.join("ok.qcow2"));
    let args = ["--overwrite", "--backing", "ghost.qcow2", ps(&ghost), "1M"];
    create(&args, 2);
    assert!(!ghost.exists());
    create(&["--backing", "missing.raw", ps(&okp), "1M"], 1);
    assert!(!okp.exists());
}
#[test]
fn symlink_open_path_backing_protection() {
    let dir = scratch();
    let tmp = dir.path();
    let (da, db) = (mkdir(tmp, "A"), mkdir(tmp, "B"));
    let (ya, yb) = (patterned(1024 * 1024, 21), patterned(1024 * 1024, 42));
    fs::write(da.join("base.raw"), &ya).unwrap();
    fs::write(db.join("base.raw"), &yb).unwrap();
    let ov = da.join("overlay.qcow2");
    create(&["--backing", "base.raw", ps(&ov), "1M"], 0);
    let link = db.join("link.qcow2");
    #[cfg(windows)]
    let made = std::os::windows::fs::symlink_file(r"..\A\overlay.qcow2", &link);
    #[cfg(unix)]
    let made = std::os::unix::fs::symlink("../A/overlay.qcow2", &link);
    match made {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => return,
        Err(e) => panic!("symlink: {e}"),
    }
    let bb = db.join("base.raw");
    convert(&["--overwrite", "-O", "qcow2", ps(&link), ps(&bb)], 2);
    let args = ["--overwrite", "--backing", "link.qcow2", ps(&bb), "1M"];
    create(&args, 2);
    assert_eq!(fs::read(&bb).unwrap(), yb);
    let flat = tmp.join("link_flat.raw");
    convert(&["-O", "raw", ps(&link), ps(&flat)], 0);
    assert_eq!(fs::read(&flat).unwrap(), yb);
}
#[test]
fn snapshot_lifecycle_and_growth() {
    let dir = scratch();
    let path = dir.path().join("disk");
    let p = ps(&path);
    create(&["--cluster-bits", "9", p, "512"], 0);
    let open = || Qcow2Backend::open_read_write(&path).unwrap();
    open().write_at(0, &[1; 512]).unwrap();
    run(0, &["img", "snapshot", "create", "first", p]);
    open().write_at(0, &[2; 512]).unwrap();
    run(0, &["img", "resize", p, "+3M"]);
    assert_eq!(info_json(&path)["virtual_size"], 512 + (3 << 20));
    let list = || {
        let out = run(0, &["img", "snapshot", "list", "--json", p]);
        serde_json::from_str::<Vec<Value>>(&out).unwrap()
    };
    let rows = list();
    assert_eq!(rows[0]["name"], "first");
    assert_eq!(rows[0]["id"], "1");
    assert_eq!(rows[0]["vm_state_size"], 0);
    for key in ["date_sec", "date_nsec", "icount"] {
        assert!(rows[0].get(key).is_some());
    }
    let before = fs::read(p).unwrap();
    img("compact", &[p], 1);
    img("resize", &[p, "1K"], 1);
    assert_eq!(fs::read(p).unwrap(), before);
    run(0, &["img", "snapshot", "apply", "first", p]);
    let mut data = [0; 512];
    open().read_at(0, &mut data).unwrap();
    assert_eq!(data, [1; 512]);
    run(0, &["img", "snapshot", "delete", "first", p]);
    for action in ["-c", "-a", "-d"] {
        run(0, &["img", "snapshot", action, "alias", p]);
    }
    assert!(list().is_empty());
    run(0, &["img", "check", p]);
}
#[test]
fn explicit_backing_root_allows_external_overlay_and_confines_base() {
    let dir = scratch();
    let tmp = dir.path();
    let (root, work) = (mkdir(tmp, "bases"), mkdir(tmp, "work"));
    let base = root.join("base.qcow2");
    let dst = work.join("overlay");
    let (b, d) = (ps(&base), ps(&dst));
    let nested = root.join("nested");
    let root = ps(&root);
    create(&[b, "1M"], 0);
    let bytes = patterned(1 << 20, 17);
    let open = || Qcow2Backend::open_read_write(b).unwrap();
    open().write_at(0, &bytes).unwrap();
    create(&["--backing", b, d, "1M"], 1);
    create(&["--backing", b, "--backing-root", ps(&work), d, "1M"], 1);
    create(&["--backing-root", root, d, "1M"], 2);
    create(&[ps(&nested), "1M"], 0);
    fs::write(work.join("outside"), [0; 512]).unwrap();
    Qcow2Backend::rebase_backing(&nested, Some("../work/outside"), Some("raw")).unwrap();
    let nested = ps(&nested);
    create(&["--backing", nested, "--backing-root", root, d, "1M"], 1);
    assert!(!dst.exists());
    create(&["--backing", b, "--backing-root", root, d, "1M"], 0);
    assert_eq!(info_json(&dst)["backing_file"], b);
    run(0, &["img", "check", d]);
    let policy = BackingPolicy::WithinRoots(vec![tmp.to_owned()]);
    let disk = Qcow2Backend::open_with_backing_policy(d, false, policy).unwrap();
    let mut read = vec![0; bytes.len()];
    disk.read_at(0, &mut read).unwrap();
    assert_eq!(read, bytes);
}
#[test]
fn check_json_catches_corrupt_headers_and_refcount_leaks() {
    let dir = scratch();
    let path = dir.path().join("check");
    let p = ps(&path);
    create(&[p, "1M"], 0);
    let check = |code| {
        let out = img("check", &["-q", "--json", p], code);
        serde_json::from_str::<Value>(&out).unwrap()
    };
    let report = check(0);
    assert_eq!(report["format"], "qcow2");
    assert_eq!(report["valid"], true);
    assert_eq!(report["allocated_clusters"], 4);
    assert_eq!(report["snapshot_count"], 0);
    assert!(run(0, &["img", "check", "-q", p]).is_empty());
    let clean = fs::read(p).unwrap();
    for at in [72, 3 * 65536 + 17] {
        let mut bad = clean.clone();
        bad[at] = 1;
        fs::write(p, &bad).unwrap();
        let report = check(1);
        assert_eq!(report["valid"], false);
        assert!(!report["errors"].as_array().unwrap().is_empty());
        img("compact", &[p], 1);
        assert_eq!(fs::read(p).unwrap(), bad);
    }
    fs::write(p, [5; 512]).unwrap();
    assert_eq!(check(0)["format"], "raw");
    run(0, &["img", "resize", p, "+1K"]);
    run(0, &["img", "resize", p, "2KiB"]);
    img("resize", &[p, "512"], 1);
    img("resize", &[p, "+1"], 2);
    assert_eq!(fs::read(p).unwrap(), [vec![5; 512], vec![0; 1536]].concat());
    fs::write(p, [5; 511]).unwrap();
    assert_eq!(check(1)["valid"], false);
}
#[test]
fn rebase_requires_explicit_unsafe_mode_and_can_detach() {
    let dir = scratch();
    let tmp = dir.path();
    let path = tmp.join("image");
    let p = ps(&path);
    create(&["--cluster-bits", "9", p, "1M"], 0);
    let original = fs::read(p).unwrap();
    img("rebase", &["-b", "base", p], 2);
    img("rebase", &["-u", "-b", &"b".repeat(420), p], 1);
    assert_eq!(fs::read(p).unwrap(), original);
    fs::write(tmp.join("base"), [8; 512]).unwrap();
    run(0, &["img", "rebase", "-u", "-b", "base", "-F", "raw", p]);
    assert_eq!(info_json(&path)["backing_file"], "base");
    let read = || {
        let mut buf = [0; 512];
        let disk = Qcow2Backend::open_read_only(p).unwrap();
        disk.read_at(0, &mut buf).unwrap();
        buf
    };
    assert_eq!(read(), [8; 512]);
    run(0, &["img", "rebase", "-u", "-b", "", p]);
    assert!(info_json(&path)["backing_file"].is_null());
    assert_eq!(read(), [0; 512]);
}
#[test]
fn compact_skips_holes_preserves_zero_masks_and_exact_tail_bytes() {
    let dir = scratch();
    let tmp = dir.path();
    let path = tmp.join("image");
    let p = ps(&path);
    let size = 16 * 4096 + 512;
    fs::write(tmp.join("base"), vec![9; size]).unwrap();
    let len = size.to_string();
    create(&["--backing", "base", "--cluster-bits", "12", p, &len], 0);
    let disk = Qcow2Backend::open_read_write(p).unwrap();
    disk.write_at(0, &[7; 4096 * 10]).unwrap();
    disk.write_at(0, &[0; 4096 * 9]).unwrap();
    disk.discard(4096 * 10, 4096).unwrap();
    disk.write_at(size as u64 - 512, &[4; 512]).unwrap();
    let mut expected = vec![0; size];
    disk.read_at(0, &mut expected).unwrap();
    drop(disk);
    let original = fs::metadata(p).unwrap().len();
    let copy = tmp.join("copy");
    convert(&["--compact", "-O", "qcow2", p, ps(&copy)], 0);
    run(0, &["img", "compact", p]);
    for image in [&path, &copy] {
        assert!(fs::metadata(image).unwrap().len() < original);
        assert_eq!(info_json(image)["backing_file"], "base");
        let disk = Qcow2Backend::open_read_only(image).unwrap();
        assert_eq!(disk.caps().capacity_bytes, size as u64);
        let mut data = vec![0; size];
        disk.read_at(0, &mut data).unwrap();
        assert_eq!(data, expected);
        run(0, &["img", "check", ps(image)]);
    }
    assert_eq!(fs::read_dir(tmp).unwrap().count(), 3);
}
#[test]
fn qemu_final_snapshot_may_end_at_the_last_name_byte() {
    let dir = scratch();
    let path = dir.path().join("qemu");
    let p = ps(&path);
    create(&[p, "1M"], 0);
    run(0, &["img", "snapshot", "-c", "test", p]);
    let b = fs::read(p).unwrap();
    let at = u64::from_be_bytes(b[64..72].try_into().unwrap()) as usize;
    // 40-byte header, 24 extra bytes, 1-byte ID, 4-byte name.
    for end in [68, 70, 71] {
        fs::write(p, &b[..at + end]).unwrap();
        img("check", &[p], 1);
        img("snapshot", &["list", p], 1);
    }
    fs::write(p, &b[..at + 69]).unwrap();
    assert!(Qcow2Backend::open_read_only(p).is_err());
    assert_eq!(info_json(&path)["virtual_size"], 1 << 20);
    run(0, &["img", "check", p]);
    run(0, &["img", "snapshot", "list", p]);
    run(0, &["img", "snapshot", "-a", "test", p]);
    run(0, &["img", "snapshot", "-d", "test", p]);
    assert!(Qcow2Backend::open_read_only(p).is_ok());
}

#[test]
fn dirty_qcow2_check_reports_incomplete_when_locked_and_errors_when_idle() {
    use std::io::{Seek, SeekFrom, Write};
    let dir = scratch();
    let path = dir.path().join("dirty.qcow2");
    let p = ps(&path);
    create(&[p, "1M"], 0);
    // Flip dirty bit (bit 0) and corrupt the first L1 entry to confirm an
    // online check reports incomplete (valid=false), never valid=true.
    {
        let mut f = fs::OpenOptions::new().write(true).open(&path).unwrap();
        f.seek(SeekFrom::Start(72)).unwrap();
        f.write_all(&1u64.to_be_bytes()).unwrap();
        f.seek(SeekFrom::Start(65536)).unwrap();
        f.write_all(&u64::MAX.to_be_bytes()).unwrap();
        f.sync_all().unwrap();
    }
    // Idle dirty image fails check, info, and snapshot list.
    img("check", &[p], 1);
    img("info", &[p], 1);
    img("snapshot", &["list", p], 1);

    // Locked dirty image: check exits 0 with valid=false, in_use=true, incomplete=true.
    let lock = fyrun_storage::ImageLock::acquire(&path, true).unwrap();
    let out = img("check", &["--json", p], 0);
    let report: serde_json::Value = serde_json::from_str(out.trim()).unwrap();
    assert_eq!(report["valid"], false, "{report}");
    assert_eq!(report["in_use"], true, "{report}");
    assert_eq!(report["incomplete"], true, "{report}");
    let info = info_json(&path);
    assert_eq!(info["in_use"], true, "{info}");
    assert_eq!(info["incomplete"], true, "{info}");

    // Snapshot list must propagate directory read errors rather than returning [].
    {
        let mut f = fs::OpenOptions::new().write(true).open(&path).unwrap();
        f.seek(SeekFrom::Start(60)).unwrap();
        f.write_all(&1u32.to_be_bytes()).unwrap();
        f.write_all(&u64::MAX.to_be_bytes()).unwrap();
        f.sync_all().unwrap();
    }
    img("snapshot", &["list", p], 1);
    let err = Qcow2Backend::list_snapshots_inspect(&path)
        .unwrap_err()
        .to_string();
    assert!(
        err.contains("QCOW2") || err.contains("snapshot"),
        "expected snapshot directory error, got: {err}"
    );
    drop(lock);
}

#[test]
fn clean_qcow2_check_reports_incomplete_when_locked_and_valid_when_idle() {
    let dir = scratch();
    let path = dir.path().join("clean.qcow2");
    let p = ps(&path);
    create(&[p, "1M"], 0);
    let lock = fyrun_storage::ImageLock::acquire(&path, true).unwrap();
    let out = img("check", &["--json", p], 0);
    let report: serde_json::Value = serde_json::from_str(out.trim()).unwrap();
    assert_eq!(report["valid"], false, "{report}");
    assert_eq!(report["in_use"], true, "{report}");
    assert_eq!(report["incomplete"], true, "{report}");
    drop(lock);

    let out = img("check", &["--json", p], 0);
    let report: serde_json::Value = serde_json::from_str(out.trim()).unwrap();
    assert_eq!(report["valid"], true, "{report}");
    assert_eq!(report["in_use"], false, "{report}");
    assert_eq!(report["incomplete"], false, "{report}");
}
