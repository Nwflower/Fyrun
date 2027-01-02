//! Native image creation, inspection and sparse conversion.
use super::{
    Chain,
    alloc::Allocator,
    compact,
    header::{
        BACKING_FORMAT, Header, MAGIC, MAX_L1_ENTRIES, MAX_REF_TABLE, backing_name, cluster_size,
        invalid, zeros,
    },
    snap,
};
use crate::{
    BlockBackend, DiskFormat, Qcow2Backend, RawImageBackend, VmmError,
    raw::{io_error, open_image, read_exact_at, write_all_at},
    validate_disk_size,
};
use std::{
    fs::File,
    path::{Path, PathBuf},
};

pub use super::map::{ImageExtent, map_image};
pub use compact::{compact_qcow2, compact_qcow2_locked};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImageInfo {
    pub format: DiskFormat,
    pub virtual_size: u64,
    pub cluster_size: u64,
    pub backing_file: Option<PathBuf>,
    /// QCOW2 counts referenced host clusters including metadata.
    /// RAW reports filesystem allocation in units of 512 bytes.
    pub allocated_clusters: u64,
    pub in_use: bool,
    pub incomplete: bool,
}

/// Identify the container even when subsequent metadata validation fails.
pub fn detect(path: &Path) -> Result<DiskFormat, VmmError> {
    if crate::raw::device_path(path) {
        return Ok(DiskFormat::RawSparse);
    }
    let (file, len) = open_image(path, false)?;
    if crate::vmdk::probe(&file, len)? {
        return Err(VmmError::Unsupported(
            "VMDK is import-only; use img info or img convert",
        ));
    }
    let mut magic = [0; 4];
    read_exact_at(&file, 0, &mut magic)?;
    Ok(if u32::from_be_bytes(magic) == MAGIC {
        DiskFormat::Qcow2V3
    } else {
        DiskFormat::RawSparse
    })
}

pub(crate) fn open_backing(
    overlay: &Path,
    name: &Path,
    format: Option<DiskFormat>,
    chain: &mut Chain,
) -> Result<Box<dyn super::Mapped>, VmmError> {
    backing_name(name, chain.roots.is_some())?;
    let parent = overlay
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let path = parent.join(name);
    let path = path
        .canonicalize()
        .map_err(|e| invalid(&format!("backing {}: {e}", path.display())))?;
    let permitted = match &chain.roots {
        Some(roots) => roots.iter().any(|root| path.starts_with(root)),
        None => path.starts_with(parent.canonicalize().map_err(io_error)?),
    };
    if !permitted || !path.metadata().map_err(io_error)?.is_file() {
        return Err(invalid(
            "backing must be a regular file inside the permitted directory",
        ));
    }
    let format = match format {
        Some(value) => value,
        None => detect(&path)?,
    };
    match format {
        DiskFormat::RawSparse => {
            if chain.paths.contains(&path) {
                return Err(invalid("RAW backing aliases an overlay"));
            }
            Ok(Box::new(RawImageBackend::open_read_only(path, 512)?))
        }
        DiskFormat::Qcow2V3 => Ok(Box::new(Qcow2Backend::open(&path, false, 64, chain)?)),
    }
}

pub fn inspect_image(path: impl AsRef<Path>) -> Result<ImageInfo, VmmError> {
    inspect(path.as_ref(), false)
}

/// Apply the same snapshot EOF convention as offline maintenance opens.
pub fn inspect_for_maintenance(path: impl AsRef<Path>) -> Result<ImageInfo, VmmError> {
    inspect(path.as_ref(), true)
}

fn inspect(path: &Path, offline: bool) -> Result<ImageInfo, VmmError> {
    let format = detect(path)?;
    if crate::raw::device_path(path) {
        let disk = RawImageBackend::open_read_only(path, 512)?;
        let virtual_size = disk.caps().capacity_bytes;
        return Ok(ImageInfo {
            format,
            virtual_size,
            cluster_size: 512,
            backing_file: None,
            allocated_clusters: virtual_size / 512,
            in_use: false,
            incomplete: false,
        });
    }
    let (file, len) = open_image(path, false)?;
    match format {
        DiskFormat::Qcow2V3 => {
            let (h, dirty) = Header::read_inspect(&file, len)?;
            if dirty {
                if !crate::raw::is_image_in_use(path) {
                    return Err(invalid("dirty or corrupt image"));
                }
                return Ok(ImageInfo {
                    format,
                    virtual_size: h.size,
                    cluster_size: h.cluster,
                    backing_file: h.backing,
                    allocated_clusters: 0,
                    in_use: true,
                    incomplete: true,
                });
            }
            if let Some(name) = &h.backing {
                backing_name(name, false)?;
            }
            let tables = h.tables(&file, len)?;
            let mut alloc = Allocator::load(&file, &h, &tables.refs)?;
            if h.snapshots != 0 {
                let directory = snap::Directory::read(&file, &h, len, offline)?;
                alloc.validate(&file, &h, &tables.l1, len, &directory, false)?;
            }
            Ok(ImageInfo {
                format,
                virtual_size: h.size,
                cluster_size: h.cluster,
                backing_file: h.backing,
                allocated_clusters: alloc.allocated(),
                in_use: false,
                incomplete: false,
            })
        }
        DiskFormat::RawSparse => {
            validate_disk_size(len)?;
            let allocated = crate::raw::allocated_sectors(&file)?;
            Ok(ImageInfo {
                format,
                virtual_size: len,
                cluster_size: 512,
                backing_file: None,
                allocated_clusters: allocated,
                in_use: crate::raw::is_image_in_use(path),
                incomplete: false,
            })
        }
    }
}

#[derive(Debug, Default)]
pub struct Qcow2CheckReport {
    pub valid: bool,
    pub in_use: bool,
    pub incomplete: bool,
    pub virtual_size: u64,
    pub cluster_size: u64,
    pub allocated_clusters: u64,
    pub snapshot_count: u32,
    pub backing_file: Option<PathBuf>,
    pub warnings: Vec<String>,
    pub errors: Vec<String>,
}

pub(super) fn validate_graph(
    file: &File,
    len: u64,
    h: &Header,
    verify_compression: bool,
) -> Result<u64, VmmError> {
    let tables = h.tables(file, len)?;
    let directory = snap::Directory::read(file, h, len, true)?;
    let mut alloc = Allocator::load(file, h, &tables.refs)?;
    alloc.validate(file, h, &tables.l1, len, &directory, verify_compression)?;
    Ok(alloc.allocated())
}

impl Qcow2Backend {
    /// Lists internal snapshots for read-only inspection even when an active VM
    /// holds the image dirty. Returns `(snapshots, in_use)`. Errors while reading
    /// the snapshot directory are always propagated instead of returning empty.
    pub fn list_snapshots_inspect(
        path: impl AsRef<Path>,
    ) -> Result<(Vec<crate::Qcow2SnapshotInfo>, bool), VmmError> {
        let path = path.as_ref();
        let (file, len) = open_image(path, false)?;
        let (h, dirty) = Header::read_inspect(&file, len)?;
        if dirty && !crate::raw::is_image_in_use(path) {
            return Err(invalid("dirty or corrupt image"));
        }
        let directory = snap::Directory::read(&file, &h, len, true)?;
        Ok((
            directory.entries.into_iter().map(|r| r.info).collect(),
            dirty,
        ))
    }

    /// Verify every root without opening backing files or modifying the image.
    /// Whenever another process/handle holds the exclusive write lock (whether
    /// dirty or clean), returns `valid = false, in_use = true, incomplete = true`
    /// with a warning instead of claiming the image is valid.
    pub fn check(path: impl AsRef<Path>) -> Result<Qcow2CheckReport, VmmError> {
        let path = path.as_ref();
        let (file, len) = open_image(path, false)?;
        let mut report = Qcow2CheckReport::default();
        let parsed = Header::read_inspect(&file, len);
        match parsed {
            Ok((h, dirty)) => {
                report.virtual_size = h.size;
                report.cluster_size = h.cluster;
                report.snapshot_count = h.snapshots;
                report.backing_file = h.backing.clone();
                if crate::raw::is_image_in_use(path) {
                    report.in_use = true;
                    report.incomplete = true;
                    report.valid = false;
                    report
                        .warnings
                        .push("image is currently in use; check is incomplete".into());
                } else if dirty {
                    report
                        .errors
                        .push(invalid("dirty or corrupt image").to_string());
                } else {
                    match validate_graph(&file, len, &h, true) {
                        Ok(count) => {
                            report.allocated_clusters = count;
                            report.valid = true;
                        }
                        Err(e) => report.errors.push(e.to_string()),
                    }
                }
            }
            Err(e) => report.errors.push(e.to_string()),
        }
        Ok(report)
    }

    /// Metadata only. Neither backing file needs to be accessible during relocation.
    pub fn rebase_backing(
        path: impl AsRef<Path>,
        new_backing: Option<&str>,
        backing_format: Option<&str>,
    ) -> Result<(), VmmError> {
        let path = path.as_ref();
        let (file, len) = open_image(path, true)?;
        let _lock = crate::ImageLock::acquire_for_file(&file, path, true)?;
        let h = Header::read(&file, len, true)?;
        if h.version != 3 {
            return Err(VmmError::Unsupported("rebase requires QCOW2 v3"));
        }
        let name = new_backing.filter(|s| !s.is_empty()).map(Path::new);
        let bytes = name
            .map(|p| backing_name(p, true))
            .transpose()?
            .unwrap_or_default();
        if let Some(name) = name {
            let target = path.with_file_name(name);
            if target == path
                || (target.try_exists().map_err(io_error)?
                    && target.canonicalize().map_err(io_error)?
                        == path.canonicalize().map_err(io_error)?)
            {
                return Err(invalid("self backing"));
            }
        }
        if let Some(fmt) = backing_format
            && (name.is_none() || !matches!(fmt, "raw" | "qcow2"))
        {
            return Err(invalid("invalid backing format"));
        }
        validate_graph(&file, len, &h, false)?;
        crate::raw::ensure_mtime_bumped(&file)?;
        let mut head = zeros(h.cluster as usize)?;
        read_exact_at(&file, 0, &mut head)?;
        rewrite_backing(&mut head, bytes, backing_format)?;
        h.clear_autoclear(&file)?;
        head[88..96].fill(0);
        put64(&mut head, 72, h.features | 1);
        write_all_at(&file, 72, &(h.features | 1).to_be_bytes())?;
        file.sync_all().map_err(io_error)?;
        write_all_at(&file, 0, &head)?;
        file.sync_all().map_err(io_error)?;
        write_all_at(&file, 72, &h.features.to_be_bytes())?;
        file.sync_all().map_err(io_error)
    }
}

/// Compact validated, padded extensions in place. All table offsets have
/// already been checked to be at or beyond the first cluster.
fn rewrite_backing(head: &mut [u8], name: &[u8], format: Option<&str>) -> Result<(), VmmError> {
    use super::header::{long, word};
    let old = long(head, 8) as usize;
    let end = if old == 0 { head.len() } else { old };
    let mut pos = word(head, 100) as usize;
    let mut out = pos;
    while pos + 8 <= end {
        let kind = word(head, pos);
        if kind == 0 {
            break;
        }
        let next = pos + 8 + (word(head, pos + 4) as usize).next_multiple_of(8);
        if next > end {
            return Err(invalid("invalid extension length"));
        }
        if kind != BACKING_FORMAT {
            head.copy_within(pos..next, out);
            out += next - pos;
        }
        pos = next;
    }
    let required = out + format.map_or(0, |_| 16) + 8 + name.len();
    if required > head.len() {
        return Err(invalid("backing metadata exceeds cluster zero"));
    }
    head[out..].fill(0);
    if let Some(fmt) = format {
        put32(head, out, BACKING_FORMAT);
        put32(head, out + 4, fmt.len() as u32);
        head[out + 8..out + 8 + fmt.len()].copy_from_slice(fmt.as_bytes());
        out += 16;
    }
    out += 8; // End-of-extensions marker.
    put64(head, 8, if name.is_empty() { 0 } else { out as u64 });
    put32(head, 16, name.len() as u32);
    head[out..out + name.len()].copy_from_slice(name);
    Ok(())
}

fn put32(dst: &mut [u8], at: usize, n: u32) {
    dst[at..at + 4].copy_from_slice(&n.to_be_bytes());
}
fn put64(dst: &mut [u8], at: usize, n: u64) {
    dst[at..at + 8].copy_from_slice(&n.to_be_bytes());
}

fn put_backing(header: &mut [u8], path: &Path, name: &Path) -> Result<(), VmmError> {
    let bytes = backing_name(name, false)?;
    if 128 + bytes.len() > header.len() {
        return Err(invalid("backing path length"));
    }
    let mut chain = Chain::default();
    chain.paths.push(path.to_owned());
    let base = open_backing(path, name, None, &mut chain)?;
    let kind: &[u8] = match base.caps().format {
        DiskFormat::RawSparse => b"raw",
        DiskFormat::Qcow2V3 => b"qcow2",
    };
    put64(header, 8, 128);
    put32(header, 16, bytes.len() as u32);
    put32(header, 104, BACKING_FORMAT);
    put32(header, 108, kind.len() as u32);
    header[112..112 + kind.len()].copy_from_slice(kind);
    header[128..128 + bytes.len()].copy_from_slice(bytes);
    Ok(())
}

/// Reserve enough table entries for the fully populated image. Only the
/// refcount blocks covering initial metadata are materialized at creation.
fn geometry(c: u64, l1_clusters: u64, full: u64) -> Result<(u64, u64), VmmError> {
    let per = c / 2;
    let mut tables = 1;
    let mut blocks = 1;
    loop {
        let total = 1 + l1_clusters + tables + full;
        let coverage = total + total.div_ceil(per - 1);
        let next = coverage.div_ceil(per * (c / 8));
        if next * c > MAX_REF_TABLE {
            return Err(VmmError::Unsupported("QCOW2 refcount table size"));
        }
        if next == tables {
            break;
        }
        tables = next;
    }
    while blocks * per < 1 + l1_clusters + tables + blocks {
        blocks += 1;
    }
    Ok((tables, blocks))
}

/// Create a new v3 image. Relative backing names resolve from the overlay directory.
pub fn create_qcow2(
    path: impl AsRef<Path>,
    virtual_size: u64,
    cluster_bits: u32,
    backing_file: Option<&Path>,
) -> Result<(), VmmError> {
    create_layout(
        path.as_ref(),
        virtual_size,
        cluster_bits,
        backing_file,
        false,
    )
}

pub(super) fn create_layout(
    path: &Path,
    virtual_size: u64,
    cluster_bits: u32,
    backing_file: Option<&Path>,
    extended: bool,
) -> Result<(), VmmError> {
    let c = cluster_size(virtual_size, cluster_bits)?;
    let data = virtual_size.div_ceil(c);
    let entries = data.div_ceil(c / if extended { 16 } else { 8 });
    if entries > MAX_L1_ENTRIES {
        return Err(VmmError::Unsupported("QCOW2 L1 table size"));
    }
    let l1_clusters = (entries * 8).div_ceil(c);
    let (tables, blocks) = geometry(c, l1_clusters, data + entries)?;
    let refs = 1 + l1_clusters;
    let first = refs + tables;
    let metadata = first + blocks;
    let mut head = zeros(c as usize)?;
    put32(&mut head, 0, MAGIC);
    put32(&mut head, 4, 3);
    put32(&mut head, 20, cluster_bits);
    put64(&mut head, 24, virtual_size);
    put32(&mut head, 36, entries as u32);
    put64(&mut head, 40, c);
    put64(&mut head, 48, refs * c);
    put32(&mut head, 56, tables as u32);
    if extended {
        put64(&mut head, 72, 16);
    }
    put32(&mut head, 96, 4);
    put32(&mut head, 100, 104);
    if let Some(name) = backing_file {
        put_backing(&mut head, path, name)?;
    }
    let file = File::create_new(path).map_err(io_error)?;
    let _lock = crate::ImageLock::acquire_for_file(&file, path, true)?;
    file.set_len(metadata * c).map_err(io_error)?;
    let mut remaining = metadata;
    for i in 0..blocks {
        let offset = (first + i) * c;
        let mut bytes = zeros(c as usize)?;
        let count = remaining.min(c / 2);
        for slot in bytes.as_chunks_mut::<2>().0.iter_mut().take(count as usize) {
            slot[1] = 1;
        }
        remaining -= count;
        write_all_at(&file, offset, &bytes)?;
        write_all_at(&file, refs * c + i * 8, &offset.to_be_bytes())?;
    }
    write_all_at(&file, 0, &head)?;
    file.sync_all().map_err(io_error)
}

fn copy_sparse(src: &dyn BlockBackend, dst: &dyn BlockBackend, c: u64) -> Result<(), VmmError> {
    let mut buf = zeros(c as usize)?;
    let size = src.caps().capacity_bytes;
    let mut offset = 0;
    while offset < size {
        let n = c.min(size - offset) as usize;
        let part = &mut buf[..n];
        src.read_at(offset, part)?;
        if part.iter().any(|&b| b != 0) {
            dst.write_at(offset, part)?;
        }
        offset += n as u64;
    }
    dst.flush()
}

pub fn convert_raw_to_qcow2(
    src: impl AsRef<Path>,
    dst: impl AsRef<Path>,
    cluster_bits: u32,
) -> Result<(), VmmError> {
    let raw = RawImageBackend::open_read_only(src, 512)?;
    create_qcow2(&dst, raw.caps().capacity_bytes, cluster_bits, None)?;
    let image = Qcow2Backend::open_read_write(dst)?;
    copy_sparse(&raw, &image, 1 << cluster_bits)
}

pub fn convert_qcow2_to_raw(src: impl AsRef<Path>, dst: impl AsRef<Path>) -> Result<(), VmmError> {
    let image = Qcow2Backend::open_read_only(src)?;
    let raw = RawImageBackend::create_sparse(dst, image.caps().capacity_bytes, 512)?;
    copy_sparse(&image, &raw, image.cluster_size())
}
