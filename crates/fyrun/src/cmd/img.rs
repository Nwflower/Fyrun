//! Zero-`qemu-img` native RAW / QCOW2 disk image CLI (`fyrun img`).
use super::img_ops;
use crate::shared::cli_args::{AppError, EXIT_OK};
use fyrun_storage::{
    DiskFormat, ImageLock, RawImageBackend, convert_qcow2_to_raw, convert_raw_to_qcow2,
    create_qcow2, inspect_image, validate_disk_size,
};
use std::fs::{self, OpenOptions};
use std::io;
use std::path::{Path, PathBuf};
use std::process::{self, ExitCode};
use std::sync::atomic::{AtomicU64, Ordering};
pub(super) const DEFAULT_CLUSTER_BITS: u32 = 16;
const MAX_BACKING_DEPTH: usize = 64;
static TMP_COUNTER: AtomicU64 = AtomicU64::new(0);
fn print_img_usage() {
    println!(
        "Usage:
  fyrun img create [-f <qcow2|raw>] [--cluster-bits <9..=21>] [--backing <path> [--backing-root <dir>]] [--overwrite] <path> <size>
  fyrun img info [--json] <path>
  fyrun img map [--json] <path>
  fyrun img convert [-f <raw|qcow2|vmdk>] -O <raw|qcow2> [--cluster-bits <9..=21>] [--overwrite] [--compact] <src> <dst>
  fyrun img check [--json] [-q] <path>
  fyrun img resize <path> <size|+delta>
  fyrun img snapshot list [--json] <path>
  fyrun img snapshot <create|-c|apply|-a|delete|-d> <name> <path>
  fyrun img snapshot <apply|-a|delete|-d> --id <id> <path>
  fyrun img rebase -u -b <backing> [-F <raw|qcow2>] <path>
  fyrun img compact <path>

Size suffixes (case-insensitive): none (bytes), K/KiB, M/MiB, G/GiB, T/TiB.
Disk size must be non-zero and a multiple of 512 bytes. Default format: qcow2 (cluster-bits 16).
Backing paths resolve from the overlay directory. --backing-root confines the backing chain to a directory.
Exit codes: 0 success/help, 1 storage/I/O/overwrite refusal, 2 invalid CLI arguments."
    );
}
pub(super) fn cli(msg: impl Into<String>) -> AppError {
    AppError::Cli(msg.into())
}
pub(super) fn estr(e: impl std::fmt::Display) -> String {
    e.to_string()
}
pub(super) fn at(what: &str, p: &Path, e: impl std::fmt::Display) -> AppError {
    AppError::Runtime(format!("{what} {}: {e}", p.display()))
}
pub(super) fn deny(bad: bool, msg: &str) -> Result<(), AppError> {
    if bad { Err(cli(msg)) } else { Ok(()) }
}
pub(super) fn next_arg<'a>(args: &'a [String], i: &mut usize) -> Result<&'a str, AppError> {
    *i += 1;
    let flag = &args[*i - 1];
    let val = args.get(*i).map(String::as_str);
    val.ok_or_else(|| cli(format!("{flag} requires value")))
}
pub(super) fn parse_format(raw: &str, flag: &str) -> Result<DiskFormat, AppError> {
    match raw.to_ascii_lowercase().as_str() {
        "qcow2" => Ok(DiskFormat::Qcow2V3),
        "raw" => Ok(DiskFormat::RawSparse),
        _ => Err(cli(format!("invalid {flag} format {raw:?}"))),
    }
}
pub(super) fn format_name(format: DiskFormat) -> &'static str {
    match format {
        DiskFormat::Qcow2V3 => "qcow2",
        DiskFormat::RawSparse => "raw",
    }
}
fn parse_cluster_bits(raw: &str) -> Result<u32, AppError> {
    match raw.parse::<u32>() {
        Ok(bits) if (9..=21).contains(&bits) => Ok(bits),
        _ => Err(cli(format!("invalid --cluster-bits {raw:?}"))),
    }
}
pub(super) fn parse_disk_size(raw: &str) -> Result<u64, AppError> {
    let end = raw.find(|c: char| !c.is_ascii_digit()).unwrap_or(raw.len());
    let value: u64 = raw[..end].parse().map_err(|e| cli(format!("size: {e}")))?;
    let mult: u64 = match raw[end..].to_ascii_lowercase().as_str() {
        "" => 1,
        "k" | "kib" => 1024,
        "m" | "mib" => 1024 * 1024,
        "g" | "gib" => 1024 * 1024 * 1024,
        "t" | "tib" => 1024 * 1024 * 1024 * 1024,
        _ => return Err(cli(format!("bad suffix in {raw:?}"))),
    };
    let bytes = value.checked_mul(mult).ok_or_else(|| cli("overflow"))?;
    validate_disk_size(bytes).map_err(|e| cli(e.to_string()))?;
    Ok(bytes)
}
fn parent_dir(path: &Path) -> &Path {
    let p = path.parent().filter(|p| !p.as_os_str().is_empty());
    p.unwrap_or(Path::new("."))
}
fn path_exists(path: &Path) -> Result<bool, AppError> {
    match fs::symlink_metadata(path) {
        Ok(_) => Ok(true),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(at("stat", path, e)),
    }
}
pub(super) fn canonical_target(path: &Path) -> Result<PathBuf, AppError> {
    if path_exists(path)? {
        return fs::canonicalize(path).map_err(|e| at("resolve", path, e));
    }
    let name = path.file_name().ok_or_else(|| cli("invalid path"))?;
    fs::canonicalize(parent_dir(path))
        .map(|d| d.join(name))
        .map_err(|e| at("resolve", path, e))
}
pub(super) fn canon_eq(a: &Path, b: &Path) -> bool {
    let (x, y) = (a.to_string_lossy(), b.to_string_lossy());
    x == y || (cfg!(windows) && x.eq_ignore_ascii_case(&y))
}
/// Resolves a relative backing name against the open path like `Qcow2Backend` (`with_file_name`).
pub(super) fn resolve_ref(overlay: &Path, backing: &Path) -> Result<PathBuf, AppError> {
    let joined = overlay.with_file_name(backing);
    if joined.is_absolute() {
        return Ok(joined);
    }
    std::env::current_dir()
        .map(|cwd| cwd.join(joined))
        .map_err(|e| at("cwd", overlay, e))
}
/// Walks the backing chain from the real open path, rejecting `dst` before inspecting each hop.
fn walk_chain(
    start_open: &Path,
    dst_canon: &Path,
    next_backing: impl Fn(&Path) -> Result<Option<PathBuf>, String>,
) -> Result<(), AppError> {
    let mut seen: Vec<PathBuf> = Vec::new();
    let mut open = start_open.to_owned();
    let mut canon = canonical_target(&open)?;
    for _ in 0..MAX_BACKING_DEPTH {
        deny(canon_eq(&canon, dst_canon), "dst in backing")?;
        deny(seen.iter().any(|p| canon_eq(p, &canon)), "cyclic backing")?;
        let next = next_backing(&open).map_err(|e| at("chain", &open, e))?;
        seen.push(canon);
        let Some(name) = next else {
            return Ok(());
        };
        open = resolve_ref(&open, &name)?;
        canon = canonical_target(&open)?;
    }
    Err(cli("backing chain too deep"))
}
fn backing_chain(start_open: &Path, dst_canon: &Path) -> Result<(), AppError> {
    walk_chain(start_open, dst_canon, |p| {
        inspect_image(p).map(|i| i.backing_file).map_err(estr)
    })
}
/// Exclusively owns `dir` (created via `create_dir` in `dst`'s parent); never pre-deletes `dst`.
///
/// When `overwrite` is true and `dst` already exists, holds an `ImageLock` from
/// check until replacement and re-verifies file identity before publishing.
/// When `dst` did not exist initially, publishes with `overwrite = false` so a
/// competing file created in the meantime is never clobbered. On Windows there
/// remains a narrow OS window between releasing `dst_lock` and `MoveFileExW`
/// because replacing a file with an open handle lacking `FILE_SHARE_DELETE` fails.
pub(super) struct StagedOutput {
    dir: PathBuf,
    pub(super) tmp: PathBuf,
    dst: PathBuf,
    overwrite: bool,
    dst_existed: bool,
    pub(super) dst_lock: Option<ImageLock>,
}
impl StagedOutput {
    fn prepare(dst: &Path, overwrite: bool) -> Result<Self, AppError> {
        Self::prepare_mode(dst, overwrite, false)
    }
    /// Stages the temporary image directly inside `dst`'s parent directory so
    /// QCOW2 relative backing resolution and containment match `dst`'s final
    /// directory. Callers must create `self.tmp` exclusively (`create_new`).
    pub(super) fn prepare_in_parent(dst: &Path, overwrite: bool) -> Result<Self, AppError> {
        Self::prepare_mode(dst, overwrite, true)
    }
    fn prepare_mode(dst: &Path, overwrite: bool, sibling: bool) -> Result<Self, AppError> {
        deny(dst.file_name().is_none(), "invalid path")?;
        let dst_existed = path_exists(dst)?;
        if dst_existed && !overwrite {
            return Err(AppError::Runtime(
                "destination exists (use --overwrite)".into(),
            ));
        }
        let dst_lock = if dst_existed && overwrite {
            Some(ImageLock::acquire(dst, true).map_err(|e| at("lock destination", dst, e))?)
        } else {
            None
        };
        let parent = parent_dir(dst);
        for _ in 0..64 {
            let n = TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
            let stem = format!(".fyrun-img-tmp-{}-{n}", process::id());
            let dir = parent.join(&stem);
            match fs::create_dir(&dir) {
                Ok(()) => {
                    let tmp = if sibling {
                        let p = parent.join(format!("{stem}.part"));
                        if path_exists(&p)? {
                            if let Err(e) = fs::remove_dir(&dir) {
                                eprintln!("FAIL img cleanup {}: {e}", dir.display());
                            }
                            continue;
                        }
                        p
                    } else {
                        dir.join("image")
                    };
                    return Ok(Self {
                        dir,
                        tmp,
                        dst: dst.to_owned(),
                        overwrite,
                        dst_existed,
                        dst_lock,
                    });
                }
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(e) => return Err(at("staging dir", dst, e)),
            }
        }
        Err(AppError::Runtime("no unique staging dir".to_owned()))
    }
    pub(super) fn commit(self) -> Result<(), AppError> {
        self.commit_with(fyrun_host::fs_ops::atomic_publish)
    }
    fn commit_with<F>(
        #[cfg_attr(not(windows), allow(unused_mut))] mut self,
        publish_fn: F,
    ) -> Result<(), AppError>
    where
        F: FnOnce(&Path, &Path, bool) -> io::Result<()>,
    {
        let h = OpenOptions::new().write(true).open(&self.tmp);
        let h = h.map_err(|e| at("open", &self.tmp, e))?;
        h.sync_all().map_err(|e| at("sync", &self.tmp, e))?;
        drop(h);
        if let Some(lock) = &self.dst_lock {
            lock.verify_path_identity()
                .map_err(|e| at("verify destination", &self.dst, e))?;
        }
        // Only allow replacing an existing target if it existed at prepare time
        // and passed lock + identity verification.
        let allow_replace = self.overwrite && self.dst_existed;
        #[cfg(windows)]
        drop(self.dst_lock.take());
        publish_fn(&self.tmp, &self.dst, allow_replace).map_err(|e| at("finalize", &self.dst, e))
    }
}
impl Drop for StagedOutput {
    fn drop(&mut self) {
        if self.tmp.parent() != Some(self.dir.as_path()) {
            match fs::remove_file(&self.tmp) {
                Ok(()) => {}
                Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                Err(e) => eprintln!("FAIL img cleanup {}: {e}", self.tmp.display()),
            }
        }
        match fs::remove_dir_all(&self.dir) {
            Ok(()) => {}
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => eprintln!("FAIL img cleanup {}: {e}", self.dir.display()),
        }
    }
}
#[derive(Default)]
pub(super) struct ImgOpts {
    format: Option<DiskFormat>,
    vmdk: bool,
    to_format: Option<DiskFormat>,
    pub(super) cluster_bits: Option<u32>,
    backing: Option<PathBuf>,
    backing_root: Option<PathBuf>,
    json: bool,
    compact: bool,
    pub(super) overwrite: bool,
    pos: Vec<String>,
}
fn parse_opts(args: &[String]) -> Result<ImgOpts, AppError> {
    let mut o = ImgOpts::default();
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "-f" => {
                deny(o.format.is_some() || o.vmdk, "duplicate -f")?;
                let value = next_arg(args, &mut i)?;
                o.vmdk = value.eq_ignore_ascii_case("vmdk");
                if !o.vmdk {
                    o.format = Some(parse_format(value, "-f")?);
                }
            }
            "-O" => o.to_format = Some(parse_format(next_arg(args, &mut i)?, "-O")?),
            "--cluster-bits" => o.cluster_bits = Some(parse_cluster_bits(next_arg(args, &mut i)?)?),
            "--backing" => o.backing = Some(PathBuf::from(next_arg(args, &mut i)?)),
            "--backing-root" if o.backing_root.is_none() => {
                let dir = next_arg(args, &mut i)?;
                deny(
                    dir.is_empty() || dir.starts_with('-'),
                    "--backing-root requires a directory",
                )?;
                o.backing_root = Some(dir.into());
            }
            "--compact" => o.compact = true,
            "--json" => o.json = true,
            "--overwrite" => o.overwrite = true,
            flag if flag.starts_with('-') => return Err(cli(format!("unknown {flag}"))),
            _ => o.pos.push(args[i].clone()),
        }
        i += 1;
    }
    Ok(o)
}
fn cmd_create(args: &[String]) -> Result<(), AppError> {
    let o = parse_opts(args)?;
    deny(o.pos.len() != 2 || o.to_format.is_some(), "create args")?;
    deny(o.json || o.compact || o.vmdk, "create options")?;
    let format = o.format.unwrap_or(DiskFormat::Qcow2V3);
    let size = parse_disk_size(&o.pos[1])?;
    let raw_fmt = format == DiskFormat::RawSparse;
    deny(raw_fmt && o.backing.is_some(), "backing on raw")?;
    deny(raw_fmt && o.cluster_bits.is_some(), "bits on raw")?;
    let path = PathBuf::from(&o.pos[0]);
    if let Some(root) = o.backing_root.as_deref() {
        let backing = o
            .backing
            .as_deref()
            .ok_or_else(|| cli("--backing-root requires --backing"))?;
        return img_ops::create_rooted(&path, size, backing, root, &o);
    }
    if let Some(ref b) = o.backing {
        let resolved = resolve_ref(&path, b)?;
        backing_chain(&resolved, &canonical_target(&path)?)?;
    }
    let staged = StagedOutput::prepare_in_parent(&path, o.overwrite)?;
    let bits = o.cluster_bits.unwrap_or(DEFAULT_CLUSTER_BITS);
    let res = match format {
        DiskFormat::Qcow2V3 => create_qcow2(&staged.tmp, size, bits, o.backing.as_deref()),
        DiskFormat::RawSparse => RawImageBackend::create_sparse(&staged.tmp, size, 512).map(|_| ()),
    };
    res.map_err(|e| at("create", &path, e))?;
    staged.commit()
}
fn cmd_info(args: &[String]) -> Result<(), AppError> {
    let o = parse_opts(args)?;
    deny(o.backing_root.is_some(), "--backing-root is for create")?;
    deny(
        o.pos.len() != 1 || o.format.is_some() || o.vmdk,
        "info path",
    )?;
    deny(o.to_format.is_some() || o.cluster_bits.is_some(), "info")?;
    deny(o.backing.is_some() || o.overwrite || o.compact, "info opts")?;
    let path = PathBuf::from(&o.pos[0]);
    img_ops::info(&path, o.json)
}
fn cmd_convert(args: &[String]) -> Result<(), AppError> {
    let o = parse_opts(args)?;
    deny(o.backing_root.is_some(), "--backing-root is for create")?;
    deny(o.backing.is_some() || o.json, "convert flags")?;
    deny(o.pos.len() != 2, "convert paths")?;
    let dst_fmt = o.to_format.ok_or_else(|| cli("convert requires -O"))?;
    let raw_out = dst_fmt == DiskFormat::RawSparse;
    deny(raw_out && o.cluster_bits.is_some(), "bits+raw")?;
    let src = PathBuf::from(&o.pos[0]);
    let dst = PathBuf::from(&o.pos[1]);
    if fyrun_storage::vmdk::detect(&src).map_err(|e| at("detect", &src, e))? {
        deny(o.format.is_some(), "-f mismatch")?;
        deny(raw_out && o.compact, "--compact requires QCOW2 output")?;
        let image = fyrun_storage::vmdk::Image::open(&src).map_err(|e| at("VMDK", &src, e))?;
        let target = canonical_target(&dst)?;
        deny(
            image.sources().iter().any(|p| canon_eq(p, &target)),
            "dst in VMDK source files",
        )?;
        let staged = StagedOutput::prepare(&dst, o.overwrite)?;
        image
            .convert(
                &staged.tmp,
                dst_fmt,
                o.cluster_bits.unwrap_or(DEFAULT_CLUSTER_BITS),
            )
            .map_err(|e| at("convert", &src, e))?;
        return staged.commit();
    }
    deny(o.vmdk, "-f mismatch")?;
    let info = inspect_image(&src).map_err(|e| at("inspect", &src, e))?;
    deny(o.format.is_some_and(|f| f != info.format), "-f mismatch")?;
    backing_chain(&src, &canonical_target(&dst)?)?;
    if o.compact {
        deny(raw_out, "--compact requires QCOW2 output")?;
        if info.format == DiskFormat::Qcow2V3 {
            return img_ops::compact(&src, &dst, o.overwrite, o.cluster_bits);
        }
        // RAW -> QCOW2 already skips all-zero output clusters.
    }
    let staged = StagedOutput::prepare(&dst, o.overwrite)?;
    let src_lock = (!canon_eq(&canonical_target(&src)?, &canonical_target(&dst)?))
        .then(|| ImageLock::acquire(&src, false).map_err(|e| at("lock source", &src, e)))
        .transpose()?;
    let bits = o.cluster_bits.unwrap_or(DEFAULT_CLUSTER_BITS);
    let tmp = staged.tmp.as_path();
    use DiskFormat::{Qcow2V3, RawSparse};
    let r: Result<(), String> = match (info.format, dst_fmt) {
        (RawSparse, Qcow2V3) => convert_raw_to_qcow2(&src, tmp, bits).map_err(estr),
        (Qcow2V3, RawSparse) => convert_qcow2_to_raw(&src, tmp).map_err(estr),
        (Qcow2V3, Qcow2V3) => {
            let flat = staged.dir.join("flat.raw");
            convert_qcow2_to_raw(&src, &flat)
                .map_err(estr)
                .and_then(|()| convert_raw_to_qcow2(&flat, tmp, bits).map_err(estr))
        }
        (RawSparse, RawSparse) => fs::copy(&src, tmp).map(|_| ()).map_err(estr),
    };
    r.map_err(|e| AppError::Runtime(format!("convert: {e}")))?;
    if let Some(lock) = &src_lock {
        lock.verify_path_identity()
            .map_err(|e| at("verify source", &src, e))?;
    }
    staged.commit()
}
pub(crate) fn run(args: &[String]) -> Result<ExitCode, AppError> {
    let sub = args.first().map(String::as_str);
    let rest = args.get(1..).unwrap_or(&[]);
    let want_help = matches!(sub, Some("--help" | "-h" | "help"))
        || rest.iter().any(|a| a == "--help" || a == "-h");
    if want_help {
        print_img_usage();
        return Ok(ExitCode::from(EXIT_OK));
    }
    let result = match sub {
        Some("create") => cmd_create(rest),
        Some("info") => cmd_info(rest),
        Some("convert") => cmd_convert(rest),
        Some(other) => img_ops::run(other, rest),
        None => Err(cli("img requires a subcommand")),
    };
    result.map(|()| ExitCode::from(EXIT_OK))
}
#[cfg(test)]
mod tests {
    use super::*;
    fn scratch() -> PathBuf {
        let n = TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let d = std::env::temp_dir().join(format!("fyrun-img-unit-{}-{n}", process::id()));
        fs::create_dir_all(&d).expect("create scratch dir");
        d
    }
    #[test]
    fn staged_output_fault_and_race_safety() {
        let root = scratch();
        let dst = root.join("keep.qcow2");
        fs::write(&dst, b"ORIGINAL").expect("write original");
        let st = StagedOutput::prepare(&dst, true).expect("prepare");
        fs::write(&st.tmp, b"PARTIAL").expect("write staged");
        let dir = st.dir.clone();
        let res = st.commit_with(|_, _, _| Err(io::Error::other("injected finalize failure")));
        assert!(matches!(res, Err(AppError::Runtime(_))), "{res:?}");
        assert_eq!(fs::read(&dst).expect("read dst"), b"ORIGINAL");
        assert!(!dir.exists(), "staging dir leaked");
        assert_eq!(fs::read_dir(&root).expect("read root").count(), 1);
        let race = root.join("race.raw");
        let st = StagedOutput::prepare(&race, false).expect("prepare");
        fs::write(&st.tmp, b"STAGED").expect("write staged");
        fs::write(&race, b"RACER").expect("external writer");
        let dir = st.dir.clone();
        let err = st.commit().expect_err("must refuse overwrite");
        assert_eq!(err.exit_code(), ExitCode::from(1));
        assert_eq!(fs::read(&race).expect("read race"), b"RACER");
        assert!(!dir.exists());
        // Even with --overwrite, a destination that did not exist at prepare
        // time must never overwrite a competing file created before commit.
        let race_ow = root.join("race-overwrite.raw");
        let st = StagedOutput::prepare(&race_ow, true).expect("prepare overwrite absent");
        fs::write(&st.tmp, b"STAGED").expect("write staged");
        fs::write(&race_ow, b"COMPETITOR").expect("external creator");
        let dir = st.dir.clone();
        let err = st.commit().expect_err("must refuse clobbering new target");
        assert_eq!(err.exit_code(), ExitCode::from(1));
        assert_eq!(fs::read(&race_ow).expect("read race_ow"), b"COMPETITOR");
        assert!(!dir.exists());
        fs::remove_dir_all(&root).expect("cleanup scratch");
    }
    #[test]
    fn relative_backing_uses_open_path_dir() {
        let root = scratch();
        let (a, b) = (root.join("A"), root.join("B"));
        fs::create_dir(&a).expect("A");
        fs::create_dir(&b).expect("B");
        let (link, ba, bb) = (b.join("link.qcow2"), a.join("base.raw"), b.join("base.raw"));
        let next = |p: &Path| Ok((p == link.as_path()).then(|| PathBuf::from("base.raw")));
        let canon = |p: &Path| canonical_target(p).expect("canon");
        let err = walk_chain(&link, &canon(&bb), next).expect_err("dst B/base.raw");
        assert_eq!(err.exit_code(), ExitCode::from(2));
        assert!(walk_chain(&link, &canon(&ba), next).is_ok());
        fs::remove_dir_all(&root).expect("cleanup scratch");
    }
}
