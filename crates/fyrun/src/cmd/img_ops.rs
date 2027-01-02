//! Offline image maintenance commands.
use super::img::{
    DEFAULT_CLUSTER_BITS, ImgOpts, StagedOutput, at, canon_eq, canonical_target, cli, deny, estr,
    format_name, next_arg, parse_disk_size, parse_format, resolve_ref,
};
use crate::shared::cli_args::AppError;
use fyrun_storage::{
    BackingPolicy, BlockBackend, DiskFormat, ImageLock, Qcow2Backend, RawImageBackend,
    create_qcow2, inspect_image,
    qcow2_img::{compact_qcow2_locked, detect},
};
use serde::Serialize;
use serde_json::json;
use std::{fs, path::Path};
use std::{fs::File, io::Read};

/// The storage create API always enforces OverlayDirectory. Validate the base
/// with WithinRoots, then set the backing metadata on an unpublished empty image.
/// Opening the staged overlay itself with WithinRoots would also constrain its path.
pub(super) fn create_rooted(
    dst: &Path,
    size: u64,
    backing: &Path,
    root: &Path,
    opts: &ImgOpts,
) -> Result<(), AppError> {
    let root = root
        .canonicalize()
        .map_err(|e| at("--backing-root", root, e))?;
    deny(!root.is_dir(), "--backing-root requires a directory")?;
    let target = canonical_target(dst)?;
    let mut path = resolve_ref(dst, backing)?;
    let mut format = None;
    // Follow canonical parents as open_backing does. Reserve one of the 16
    // QCOW2 chain slots for the new image and protect all ancestors on overwrite.
    for depth in 1..=16 {
        path = canonical_target(&path)?;
        deny(canon_eq(&path, &target), "dst in backing")?;
        if !path.starts_with(&root) || !path.is_file() {
            return Err(at(
                "backing",
                &path,
                "expected a regular file within --backing-root",
            ));
        }
        let kind = detect(&path).map_err(|e| at("backing", &path, e))?;
        if depth == 1 {
            format = Some(format_name(kind));
            match kind {
                DiskFormat::Qcow2V3 => {
                    Qcow2Backend::open_with_backing_policy(
                        &path,
                        false,
                        BackingPolicy::WithinRoots(vec![root.clone()]),
                    )
                    .map_err(|e| at("backing", &path, e))?;
                }
                DiskFormat::RawSparse => {
                    RawImageBackend::open_read_only(&path, 512)
                        .map_err(|e| at("backing", &path, e))?;
                }
            }
        }
        if kind == DiskFormat::RawSparse {
            break;
        }
        deny(depth == 16, "backing chain too deep")?;
        let report = Qcow2Backend::check(&path).map_err(|e| at("check", &path, e))?;
        if !report.valid {
            return Err(at("check", &path, report.errors.join(", ")));
        }
        let Some(next) = report.backing_file else {
            break;
        };
        path = path.with_file_name(next);
    }
    let name = backing
        .to_str()
        .ok_or_else(|| cli("invalid backing name"))?;
    let staged = StagedOutput::prepare_in_parent(dst, opts.overwrite)?;
    let bits = opts.cluster_bits.unwrap_or(DEFAULT_CLUSTER_BITS);
    create_qcow2(&staged.tmp, size, bits, None)
        .and_then(|()| Qcow2Backend::rebase_backing(&staged.tmp, Some(name), format))
        .map_err(|e| at("create", dst, e))?;
    staged.commit()
}

pub(super) fn run(sub: &str, args: &[String]) -> Result<(), AppError> {
    match sub {
        "check" => check(args),
        "map" => map(args),
        "snapshot" => snapshot(args),
        "rebase" => rebase(args),
        "resize" => {
            let [path, size] = args else {
                return Err(cli("resize <path> <size|+delta>"));
            };
            resize(Path::new(path), size)
        }
        "compact" => {
            let [path] = args else {
                return Err(cli("compact <path>"));
            };
            let path = Path::new(path);
            compact(path, path, true, None)
        }
        _ => Err(cli(format!("unknown img subcommand: {sub}"))),
    }
}

fn report_args(args: &[String], allow_quiet: bool) -> Result<(&Path, bool, bool), AppError> {
    let (mut json, mut quiet, mut path) = (false, false, None);
    for arg in args {
        match arg.as_str() {
            "--json" => json = true,
            "-q" if allow_quiet => quiet = true,
            s if !s.starts_with('-') && path.is_none() => path = Some(Path::new(s)),
            _ => return Err(cli(format!("unexpected argument {arg:?}"))),
        }
    }
    Ok((path.ok_or_else(|| cli("missing image path"))?, json, quiet))
}

fn check(args: &[String]) -> Result<(), AppError> {
    let (path, json, quiet) = report_args(args, true)?;
    let mut format = None;
    let mut allocated = 0;
    let mut snapshots = 0;
    let mut in_use = false;
    let mut incomplete = false;
    let mut warnings = Vec::new();
    let mut errors = Vec::new();
    let result = detect(path).and_then(|kind| {
        format = Some(format_name(kind));
        match kind {
            DiskFormat::Qcow2V3 => {
                let report = Qcow2Backend::check(path)?;
                allocated = report.allocated_clusters;
                snapshots = report.snapshot_count;
                in_use = report.in_use;
                incomplete = report.incomplete;
                warnings = report.warnings;
                errors = report.errors;
            }
            DiskFormat::RawSparse => {
                let info = inspect_image(path)?;
                allocated = info.allocated_clusters;
                in_use = info.in_use;
            }
        }
        Ok(())
    });
    if let Err(e) = result {
        errors.push(e.to_string());
    }
    let valid = errors.is_empty() && !incomplete;
    if json {
        let report = json!({
            "format": format, "valid": valid, "in_use": in_use,
            "incomplete": incomplete, "warnings": warnings, "errors": errors,
            "allocated_clusters": allocated, "snapshot_count": snapshots,
        });
        println!("{report}");
    }
    if !errors.is_empty() {
        return Err(at("check", path, errors.join(", ")));
    }
    if !json && !quiet {
        for w in &warnings {
            eprintln!("WARN {}: {w}", path.display());
        }
        if incomplete {
            println!("Check incomplete (image in use); snapshots: {snapshots}");
        } else {
            println!("No errors found. Allocated clusters: {allocated}, snapshots: {snapshots}");
        }
    }
    Ok(())
}

fn resize(path: &Path, size: &str) -> Result<(), AppError> {
    let delta = size.strip_prefix('+');
    let value = parse_disk_size(delta.unwrap_or(size))?;
    let target = |current: u64| {
        if delta.is_some() {
            current
                .checked_add(value)
                .ok_or_else(|| cli("size overflow"))
        } else {
            Ok(value)
        }
    };
    let err = |e| at("resize", path, e);
    match detect(path).map_err(err)? {
        DiskFormat::Qcow2V3 => {
            let mut disk = Qcow2Backend::open_for_maintenance(path, true).map_err(err)?;
            disk.bump_modified_before_run().map_err(err)?;
            disk.resize(target(disk.caps().capacity_bytes)?)
                .map_err(err)
        }
        DiskFormat::RawSparse => {
            let mut disk = RawImageBackend::open_read_write(path, 512).map_err(err)?;
            disk.bump_modified_before_run().map_err(err)?;
            disk.resize(target(disk.caps().capacity_bytes)?)
                .map_err(err)
        }
    }
}

fn snapshot(args: &[String]) -> Result<(), AppError> {
    if let [action, rest @ ..] = args
        && action == "list"
    {
        let (path, json, _) = report_args(rest, false)?;
        let (rows, in_use) =
            Qcow2Backend::list_snapshots_inspect(path).map_err(|e| at("snapshot list", path, e))?;
        if in_use {
            eprintln!(
                "WARN {}: image is currently in use; results may be incomplete",
                path.display()
            );
        }
        if json {
            let data: Vec<_> = rows
                .iter()
                .map(|s| {
                    json!({
                        "id": s.id, "name": s.name, "vm_state_size": s.vm_state_size,
                        "date_sec": s.date_sec, "date_nsec": s.date_nsec, "icount": s.icount,
                    })
                })
                .collect();
            println!("{}", serde_json::Value::Array(data));
        } else {
            println!("ID\tNAME\tVM_STATE_SIZE\tDATE\tICOUNT");
            for s in rows {
                let count = s.icount.map(estr).unwrap_or_else(|| "-".into());
                println!(
                    "{}\t{}\t{}\t{}.{:09}\t{count}",
                    s.id, s.name, s.vm_state_size, s.date_sec, s.date_nsec
                );
            }
        }
        return Ok(());
    }
    let (action, name, path, by_id) = match args {
        [action, name, path] => (action, name, path, false),
        [action, flag, id, path] if flag == "--id" => (action, id, path, true),
        _ => {
            return Err(cli(
                "snapshot create <name> <path> or snapshot <apply|delete> [--id] <label> <path>",
            ));
        }
    };
    let path = Path::new(path);
    let open =
        || Qcow2Backend::open_for_maintenance(path, true).map_err(|e| at("snapshot", path, e));
    match action.as_str() {
        "create" | "-c" if !by_id => open()?.create_snapshot(name).map(|_| ()),
        "apply" | "-a" if by_id => open()?.apply_snapshot_by_id(name),
        "delete" | "-d" if by_id => open()?.delete_snapshot_by_id(name),
        "apply" | "-a" => open()?.apply_snapshot(name),
        "delete" | "-d" => open()?.delete_snapshot(name),
        _ => return Err(cli("unknown snapshot action")),
    }
    .map_err(|e| at("snapshot", path, e))
}

fn rebase(args: &[String]) -> Result<(), AppError> {
    let (mut unsafe_mode, mut backing, mut format, mut path) = (false, None, None, None);
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "-u" if !unsafe_mode => unsafe_mode = true,
            "-b" if backing.is_none() => backing = Some(next_arg(args, &mut i)?),
            "-F" if format.is_none() => {
                format = Some(format_name(parse_format(next_arg(args, &mut i)?, "-F")?));
            }
            s if !s.starts_with('-') && path.is_none() => path = Some(Path::new(s)),
            _ => return Err(cli("invalid rebase arguments")),
        }
        i += 1;
    }
    deny(!unsafe_mode, "metadata-only rebase requires -u")?;
    let path = path.ok_or_else(|| cli("rebase requires path"))?;
    let name = backing.ok_or_else(|| cli("rebase requires -b"))?;
    deny(
        name.is_empty() && format.is_some(),
        "cannot set format when removing backing",
    )?;
    Qcow2Backend::rebase_backing(path, (!name.is_empty()).then_some(name), format)
        .map_err(|e| at("rebase", path, e))
}

pub(super) fn compact(
    src: &Path,
    dst: &Path,
    overwrite: bool,
    bits: Option<u32>,
) -> Result<(), AppError> {
    let meta = fs::symlink_metadata(src).map_err(|e| at("stat", src, e))?;
    deny(!meta.is_file(), "compact requires a regular file")?;
    let same = canon_eq(&canonical_target(src)?, &canonical_target(dst)?);
    let staged = StagedOutput::prepare_in_parent(dst, overwrite)?;
    let src_lock = if same {
        None
    } else {
        Some(ImageLock::acquire(src, false).map_err(|e| at("lock source", src, e))?)
    };
    let lock = match &src_lock {
        Some(lock) => lock,
        None => staged
            .dst_lock
            .as_ref()
            .ok_or_else(|| cli("missing destination lock for in-place compact"))?,
    };
    let len = lock
        .file()
        .metadata()
        .map_err(|e| at("stat", src, e))?
        .len();
    compact_qcow2_locked(lock.file(), len, src, &staged.tmp, bits)
        .map_err(|e| at("compact", src, e))?;
    if let Some(lock) = &src_lock {
        lock.verify_path_identity()
            .map_err(|e| at("verify source", src, e))?;
    }
    if same {
        fs::set_permissions(&staged.tmp, meta.permissions())
            .map_err(|e| at("permissions", dst, e))?;
    }
    staged.commit()
}

#[derive(Serialize)]
struct InfoJson {
    format: &'static str,
    virtual_size: u64,
    file_size: u64,
    cluster_size: Option<u64>,
    version: Option<u32>,
    backing_file: Option<String>,
    allocated_clusters: u64,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    in_use: bool,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    incomplete: bool,
}
fn read_qcow2_version(path: &Path) -> Result<u32, AppError> {
    let mut file = File::open(path).map_err(|e| at("open", path, e))?;
    let mut hdr = [0u8; 8];
    file.read_exact(&mut hdr).map_err(|e| at("read", path, e))?;
    Ok(u32::from_be_bytes([hdr[4], hdr[5], hdr[6], hdr[7]]))
}

fn inspect(path: &Path) -> Result<InfoJson, AppError> {
    let out = if fyrun_storage::vmdk::detect(path).map_err(|e| at("detect", path, e))? {
        let image = fyrun_storage::vmdk::Image::open(path).map_err(|e| at("inspect", path, e))?;
        let cluster_size = image.grain_size();
        InfoJson {
            format: "vmdk",
            virtual_size: image.size(),
            file_size: image.file_size(),
            cluster_size,
            version: None,
            backing_file: None,
            allocated_clusters: image.file_size().div_ceil(cluster_size.unwrap_or(512)),
            in_use: false,
            incomplete: false,
        }
    } else {
        let info = fyrun_storage::qcow2_img::inspect_for_maintenance(path)
            .map_err(|e| at("inspect", path, e))?;
        let version = (info.format == DiskFormat::Qcow2V3)
            .then(|| read_qcow2_version(path))
            .transpose()?;
        InfoJson {
            format: format_name(info.format),
            virtual_size: info.virtual_size,
            file_size: if version.is_some() {
                fs::metadata(path).map_err(|e| at("stat", path, e))?.len()
            } else {
                info.virtual_size
            },
            cluster_size: version.map(|_| info.cluster_size),
            version,
            backing_file: info.backing_file.map(|p| p.to_string_lossy().into_owned()),
            allocated_clusters: info.allocated_clusters,
            in_use: info.in_use,
            incomplete: info.incomplete,
        }
    };
    Ok(out)
}

pub(super) fn info(path: &Path, json: bool) -> Result<(), AppError> {
    let out = inspect(path)?;
    if json {
        let text = serde_json::to_string_pretty(&out).map_err(|e| at("json", path, e))?;
        println!("{text}");
    } else {
        println!("format: {}", out.format);
        println!("virtual_size: {}", out.virtual_size);
        println!("file_size: {}", out.file_size);
        if let Some(n) = out.cluster_size {
            println!("cluster_size: {n}");
        }
        if let Some(v) = out.version {
            println!("version: {v}");
        }
        if let Some(b) = out.backing_file {
            println!("backing_file: {b}");
        }
        println!("allocated_clusters: {}", out.allocated_clusters);
        if out.in_use {
            println!("in_use: true");
            eprintln!(
                "WARN {}: image is currently in use; results may be incomplete",
                path.display()
            );
        }
    }
    Ok(())
}

fn map(args: &[String]) -> Result<(), AppError> {
    let (path, json, _) = report_args(args, false)?;
    let rows = fyrun_storage::qcow2_img::map_image(path).map_err(|e| at("map", path, e))?;
    if json {
        println!("[");
        for (i, r) in rows.iter().enumerate() {
            let row = json!({"start":r.start,"length":r.length,"depth":r.depth,
                "zero":r.zero,"data":r.data,"present":r.present});
            let comma = if i + 1 == rows.len() { "" } else { "," };
            println!("{row}{comma}");
        }
        println!("]");
    } else {
        println!("START\tLENGTH\tDEPTH\tZERO\tDATA\tPRESENT");
        for r in rows {
            println!(
                "{}\t{}\t{}\t{}\t{}\t{}",
                r.start, r.length, r.depth, r.zero, r.data, r.present
            );
        }
    }
    Ok(())
}

#[cfg(test)]
#[path = "../../../fyrun-storage/tests/common/vmdk.rs"]
mod vmdk_fixture;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cmd::img;
    use fyrun_testkit::x86::OwnedTempDir;

    #[test]
    fn import_sparse_and_stream_optimized_as_qcow2() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../.debug/tmp");
        let temp = OwnedTempDir::create(&root, "img-import").unwrap();
        let source = temp.path().join("disk.vmdk");
        let output = temp.path().join("result.qcow2");
        let src = source.to_str().unwrap();
        let dst = output.to_str().unwrap();
        let run = |args: &[&str]| {
            img::run(&args.iter().map(|s| s.to_string()).collect::<Vec<_>>()).map(|_| ())
        };
        for stream in [false, true] {
            fs::write(&source, vmdk_fixture::sparse(stream)).unwrap();
            let info = inspect(&source).unwrap();
            assert_eq!(
                (info.format, info.virtual_size, info.cluster_size),
                ("vmdk", 1024, Some(512))
            );
            run(&["info", "--json", src]).unwrap();
            run(&[
                "convert",
                "-f",
                "vmdk",
                "-O",
                "qcow2",
                "--overwrite",
                src,
                dst,
            ])
            .unwrap();
            let disk = Qcow2Backend::open_read_only(&output).unwrap();
            let mut bytes = [0; 1024];
            disk.read_at(0, &mut bytes).unwrap();
            assert_eq!(bytes, [[b'Z'; 512], [0; 512]].concat().as_slice());
            assert!(run(&["convert", "--overwrite", "-O", "raw", src, src]).is_err());
        }
        let flat = temp.path().join("flat");
        fs::write(&flat, [1; 512]).unwrap();
        fs::write(&source, "# Disk DescriptorFile\nRW 1 FLAT \"flat\" 0\n").unwrap();
        assert!(
            run(&[
                "convert",
                "--overwrite",
                "-O",
                "raw",
                src,
                flat.to_str().unwrap()
            ])
            .is_err()
        );
        assert_eq!(fs::read(&flat).unwrap(), [1; 512]);
    }
}
