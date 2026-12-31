//! Offline image maintenance commands.
use super::img::{
    DEFAULT_CLUSTER_BITS, ImgOpts, StagedOutput, at, canon_eq, canonical_target, cli, deny, estr,
    format_name, next_arg, parse_disk_size, parse_format, resolve_ref,
};
use crate::shared::cli_args::AppError;
use fyrun_storage::{
    BackingPolicy, BlockBackend, DiskFormat, Qcow2Backend, RawImageBackend, create_qcow2,
    inspect_image,
    qcow2_img::{compact_qcow2, detect},
};
use serde_json::json;
use std::{fs, path::Path};

/// The storage create API always enforces OverlayDirectory. Validate the base
/// with WithinRoot, then set the backing metadata on an unpublished empty image.
/// Opening the staged overlay itself with WithinRoot would also constrain its path.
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
                        BackingPolicy::WithinRoot(root.clone()),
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
    let mut errors = Vec::new();
    let result = detect(path).and_then(|kind| {
        format = Some(format_name(kind));
        match kind {
            DiskFormat::Qcow2V3 => {
                let report = Qcow2Backend::check(path)?;
                allocated = report.allocated_clusters;
                snapshots = report.snapshot_count;
                errors = report.errors;
            }
            DiskFormat::RawSparse => allocated = inspect_image(path)?.allocated_clusters,
        }
        Ok(())
    });
    if let Err(e) = result {
        errors.push(e.to_string());
    }
    if json {
        let report = json!({
            "format": format, "valid": errors.is_empty(), "errors": errors,
            "allocated_clusters": allocated, "snapshot_count": snapshots,
        });
        println!("{report}");
    }
    if !errors.is_empty() {
        return Err(at("check", path, errors.join(", ")));
    }
    if !json && !quiet {
        println!("No errors found. Allocated clusters: {allocated}, snapshots: {snapshots}");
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
            disk.resize(target(disk.caps().capacity_bytes)?)
                .map_err(err)
        }
        DiskFormat::RawSparse => {
            let mut disk = RawImageBackend::open_read_write(path, 512).map_err(err)?;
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
        let rows = Qcow2Backend::open_for_maintenance(path, false)
            .and_then(|disk| disk.list_snapshots())
            .map_err(|e| at("snapshot list", path, e))?;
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
    let [action, name, path] = args else {
        return Err(cli("snapshot <create|apply|delete> <name> <path>"));
    };
    let path = Path::new(path);
    let open =
        || Qcow2Backend::open_for_maintenance(path, true).map_err(|e| at("snapshot", path, e));
    match action.as_str() {
        "create" | "-c" => open()?.create_snapshot(name).map(|_| ()),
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
    let staged = StagedOutput::prepare_in_parent(dst, overwrite)?;
    compact_qcow2(src, &staged.tmp, bits).map_err(|e| at("compact", src, e))?;
    if src == dst {
        fs::set_permissions(&staged.tmp, meta.permissions())
            .map_err(|e| at("permissions", dst, e))?;
    }
    staged.commit()
}
