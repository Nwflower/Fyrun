//! Independent logical image model plus external, read-only QEMU validation.
use super::{Result, ensure};
use crate::process::ManagedChild;
use fyrun_storage::{
    BlockBackend, DiskFormat, Qcow2Backend as Disk, Qcow2SnapshotInfo, create_qcow2, inspect_image,
};
use serde::{Deserialize, Serialize};
use std::{
    env, fs,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    time::Duration,
};

const CLUSTER: usize = 4096;
const SIZE: usize = CLUSTER * 520;

fn discover() -> Result<Option<PathBuf>> {
    for var in ["FYRUN_QEMU_IMG", "REIMS_QEMU_IMG"] {
        if let Some(path) = env::var_os(var) {
            ensure(!path.is_empty(), &format!("empty {var}"))?;
            let path = PathBuf::from(path);
            return Ok(Some(
                if path.is_relative() && path.components().count() > 1 {
                    std::path::absolute(path)?
                } else {
                    path
                },
            ));
        }
    }
    let name = format!("qemu-img{}", env::consts::EXE_SUFFIX);
    for dir in env::split_paths(&env::var_os("PATH").unwrap_or_default()) {
        let candidate = dir.join(&name);
        if candidate.try_exists()? && candidate.metadata()?.is_file() {
            return Ok(Some(std::path::absolute(candidate)?));
        }
    }
    Ok(None)
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "kebab-case")]
struct Check {
    #[serde(rename = "check-errors")]
    errors: u64,
    // QEMU omits optional zero-valued counters.
    #[serde(default)]
    corruptions: u64,
    #[serde(default)]
    leaks: u64,
}

fn parse_check(text: &str) -> Result<Check> {
    let check: Check = serde_json::from_str(text)?;
    ensure(
        check.errors == 0 && check.corruptions == 0 && check.leaks == 0,
        "qemu-img reported errors, corruptions or leaks",
    )?;
    Ok(check)
}

#[derive(Deserialize)]
struct Info {
    format: String,
    #[serde(rename = "virtual-size")]
    size: u64,
    #[serde(default)]
    snapshots: Vec<Snapshot>,
}
#[derive(Deserialize, Serialize, Debug, PartialEq)]
struct Snapshot {
    id: String,
    name: String,
}

#[derive(Serialize)]
struct Checkpoint {
    check: Check,
    snapshots: Vec<Snapshot>,
}

#[derive(Serialize)]
pub(super) struct Report {
    qemu_img_status: &'static str,
    executable: Option<PathBuf>,
    native_bytes_compared: usize,
    qemu_bytes_compared: usize,
    checkpoints: Vec<Checkpoint>,
    pids: Vec<u32>,
    zombies: usize,
}

impl Report {
    fn compare(&mut self, disk: &Disk, expected: &[u8]) -> Result<()> {
        let mut actual = vec![0xee; SIZE];
        disk.read_at(0, &mut actual)?;
        ensure(actual == expected, "native QCOW2 byte mismatch")?;
        self.native_bytes_compared += actual.len();
        Ok(())
    }

    fn command(&mut self, dir: &Path, args: &[&str]) -> Result<String> {
        let out = dir.join("stdout");
        let err = dir.join("stderr");
        let mut cmd = Command::new(self.executable.as_ref().ok_or("missing qemu-img")?);
        cmd.current_dir(dir)
            .args(args)
            .stdin(Stdio::null())
            .stdout(fs::File::create(&out)?)
            .stderr(fs::File::create(&err)?);
        let run = ManagedChild::spawn(&mut cmd)?.wait_or_terminate(Duration::from_secs(10))?;
        self.pids.push(run.pid);
        self.zombies += usize::from(!run.confirmed_dead_after_drop);
        let result = fs::read_to_string(out)?;
        if !run.succeeded() {
            return Err(format!(
                "qemu-img {args:?}: {run:?} {result} {}",
                fs::read_to_string(err)?
            )
            .into());
        }
        Ok(result)
    }

    fn checkpoint(
        &mut self,
        dir: &Path,
        expected: &[u8],
        list: &[Qcow2SnapshotInfo],
    ) -> Result<()> {
        let path = dir.join("leaf.qcow2");
        let meta = inspect_image(&path)?;
        ensure(
            meta.format == DiskFormat::Qcow2V3
                && meta.virtual_size == SIZE as u64
                && meta.cluster_size == CLUSTER as u64
                && meta.allocated_clusters < (SIZE / CLUSTER) as u64,
            "QCOW2 geometry or sparsity mismatch",
        )?;
        let disk = Disk::open_read_only(&path)?;
        ensure(
            disk.list_snapshots()? == list,
            "native snapshot directory mismatch",
        )?;
        self.compare(&disk, expected)?;
        drop(disk);
        if self.executable.is_none() {
            return Ok(());
        }
        let check = parse_check(&self.command(dir, &["check", "--output=json", "leaf.qcow2"])?)?;
        let info: Info =
            serde_json::from_str(&self.command(dir, &["info", "--output=json", "leaf.qcow2"])?)?;
        let snapshots: Vec<_> = list
            .iter()
            .map(|s| Snapshot {
                id: s.id.clone(),
                name: s.name.clone(),
            })
            .collect();
        ensure(
            info.format == "qcow2" && info.size == SIZE as u64 && info.snapshots == snapshots,
            "qemu-img info mismatch",
        )?;
        let text = self.command(dir, &["snapshot", "-l", "leaf.qcow2"])?;
        ensure(
            parse_list(&text)? == snapshots,
            "qemu-img snapshot -l mismatch",
        )?;
        self.command(
            dir,
            &[
                "convert",
                "-f",
                "qcow2",
                "-O",
                "raw",
                "leaf.qcow2",
                "qemu.raw",
            ],
        )?;
        let raw = dir.join("qemu.raw");
        ensure(fs::read(&raw)? == expected, "qemu-img raw byte mismatch")?;
        fs::remove_file(raw)?;
        self.qemu_bytes_compared += expected.len();
        self.checkpoints.push(Checkpoint { check, snapshots });
        Ok(())
    }
}

fn parse_list(text: &str) -> Result<Vec<Snapshot>> {
    let mut rows = Vec::new();
    for line in text.lines().map(str::trim).filter(|s| !s.is_empty()) {
        if line == "Snapshot list:" || line == "There is no snapshot available." {
            continue;
        }
        let mut fields = line.split_whitespace();
        let id = fields.next().ok_or("missing ID")?;
        let name = fields.next().ok_or("missing tag")?;
        if (id, name) == ("ID", "TAG") {
            continue;
        }
        ensure(
            id.parse::<u64>().is_ok() && fields.next().is_some(),
            "malformed snapshot row",
        )?;
        rows.push(Snapshot {
            id: id.into(),
            name: name.into(),
        });
    }
    Ok(rows)
}

fn write(disk: &Disk, model: &mut [u8], offset: usize, len: usize, byte: u8) -> Result<()> {
    disk.write_at(offset as u64, &vec![byte; len])?;
    model[offset..offset + len].fill(byte);
    Ok(())
}

fn l2(bytes: &[u8]) -> Result<usize> {
    let word = |at| -> Result<u64> {
        Ok(u64::from_be_bytes(
            bytes.get(at..at + 8).ok_or("short L1")?.try_into()?,
        ))
    };
    Ok((word(word(40)? as usize)? & 0x00ff_ffff_ffff_fe00) as usize)
}

pub(super) fn run(dir: &Path) -> Result<Report> {
    let required = env::var_os("REIMS_REQUIRE_QEMU_IMG").is_some_and(|s| s == "1");
    exercise(dir, discover()?, required)
}

fn exercise(dir: &Path, executable: Option<PathBuf>, required: bool) -> Result<Report> {
    let mut r = Report {
        qemu_img_status: "unavailable",
        executable,
        native_bytes_compared: 0,
        qemu_bytes_compared: 0,
        checkpoints: vec![],
        pids: vec![],
        zombies: 0,
    };
    let base = dir.join("base.raw");
    let middle = dir.join("middle.qcow2");
    let leaf = dir.join("leaf.qcow2");
    let mut model = vec![0; SIZE];
    model[..CLUSTER].fill(0x33);
    model[SIZE - 512..].fill(0x77);
    fs::write(&base, &model)?;
    let original = model.clone();
    create_qcow2(&middle, SIZE as u64, 12, Some(Path::new("base.raw")))?;
    let mid = Disk::open_read_write(&middle)?;
    write(&mid, &mut model, CLUSTER * 4, CLUSTER, 0x42)?;
    mid.flush()?;
    drop(mid);
    let inherited = model.clone();
    create_qcow2(&leaf, SIZE as u64, 12, Some(Path::new("middle.qcow2")))?;
    let disk = Disk::open_read_write_with_cache(&leaf, 1)?;
    r.compare(&disk, &model)?;
    write(&disk, &mut model, CLUSTER - 512, 1024, 0xab)?;
    write(&disk, &mut model, CLUSTER * 512 - 512, 1024, 0xcd)?;
    let a = model.clone();
    let s1 = disk.create_snapshot("first")?;
    r.compare(&disk, &a)?;
    let before = fs::read(&leaf)?;
    let old = l2(&before)?;
    write(&disk, &mut model, CLUSTER, CLUSTER * 4, 0x56)?;
    let b = model.clone();
    let s2 = disk.create_snapshot("second")?;
    let after = fs::read(&leaf)?;
    ensure(
        old != l2(&after)?
            && old + CLUSTER <= before.len()
            && before.get(old..old + CLUSTER) == after.get(old..old + CLUSTER),
        "L2 COW violated",
    )?;
    r.compare(&disk, &b)?;
    write(&disk, &mut model, SIZE - 512, 512, 0xef)?;
    disk.flush()?;
    drop(disk);
    r.checkpoint(dir, &model, &[s1, s2.clone()])?;
    let disk = Disk::open_read_write(&leaf)?;
    disk.apply_snapshot("first")?;
    r.compare(&disk, &a)?;
    disk.delete_snapshot("first")?;
    drop(disk);
    r.checkpoint(dir, &a, &[s2])?;
    let disk = Disk::open_read_write(&leaf)?;
    disk.apply_snapshot("second")?;
    r.compare(&disk, &b)?;
    disk.delete_snapshot("second")?;
    drop(disk);
    r.checkpoint(dir, &b, &[])?;
    r.compare(&Disk::open_read_only(middle)?, &inherited)?;
    ensure(fs::read(base)? == original, "backing file modified")?;
    if r.executable.is_some() {
        r.qemu_img_status = "verified";
    } else if required {
        return Err("qemu-img required but unavailable".into());
    }
    Ok(r)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn absent_qemu_still_checks_all_native_bytes() -> Result<()> {
        let root = super::super::root();
        fs::create_dir_all(&root)?;
        let dir = root.join(format!("absent-{}", std::process::id()));
        for required in [false, true] {
            fs::create_dir(&dir)?;
            let scratch = super::super::Scratch(dir.clone());
            let result = exercise(&scratch.0, None, required);
            if required {
                assert!(
                    matches!(result, Err(e) if e.to_string() == "qemu-img required but unavailable")
                );
            } else {
                let report = result?;
                assert_eq!(report.qemu_img_status, "unavailable");
                assert_eq!(report.native_bytes_compared, 9 * SIZE);
                assert!(report.pids.is_empty() && report.checkpoints.is_empty());
                assert_eq!(report.qemu_bytes_compared, 0);
            }
        }
        Ok(())
    }

    #[test]
    fn check_counters_fail_closed() {
        assert!(parse_check(r#"{"check-errors":0}"#).is_ok());
        for invalid in [
            "{}",
            r#"{"check-errors":1}"#,
            r#"{"check-errors":0,"leaks":1}"#,
            r#"{"check-errors":0,"corruptions":1}"#,
            r#"{"check-errors":0,"leaks":null}"#,
            r#"{"check-errors":0} trailing"#,
        ] {
            assert!(parse_check(invalid).is_err(), "{invalid}");
        }
    }

    #[test]
    fn malformed_rows_cannot_disappear_from_snapshot_list() {
        assert!(parse_list("ID TAG VM SIZE\n1 first 0 B\nbroken").is_err());
        assert!(parse_list("1 first").is_err());
        assert!(parse_list("error reading snapshots").is_err());
    }
}
