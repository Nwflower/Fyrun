//! Rebuild only mapped guest clusters. Holes inherit the backing image,
//! while explicit zeros must continue to mask its contents.
use super::header::{Header, OFFSET, cluster_size, load_entries, zeros};
use super::img::{create_layout, validate_graph};
use super::l2::{Entry, Kind};
use crate::{
    BlockBackend, DiskFormat, Qcow2Backend, VmmError,
    raw::{io_error, open_image, read_exact_at},
};
use std::path::{Path, PathBuf};

fn parent(path: &Path) -> Result<PathBuf, VmmError> {
    path.parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."))
        .canonicalize()
        .map_err(io_error)
}

/// Write to an exclusive staging path. The caller owns publication and cleanup.
pub fn compact_qcow2(src: &Path, dst: &Path, bits: Option<u32>) -> Result<(), VmmError> {
    let (file, len) = open_image(src, false)?;
    let _lock = crate::ImageLock::acquire_for_file(&file, src, false)?;
    compact_qcow2_locked(&file, len, src, dst, bits)
}

/// Compact from an already-locked source file handle to an exclusive staging path.
pub fn compact_qcow2_locked(
    file: &std::fs::File,
    len: u64,
    src: &Path,
    dst: &Path,
    bits: Option<u32>,
) -> Result<(), VmmError> {
    let h = Header::read(file, len, false)?;
    if h.version != 3 || h.snapshots != 0 {
        return Err(VmmError::Unsupported(
            "compact requires QCOW2 v3 without snapshots",
        ));
    }
    let bits = bits.unwrap_or(h.cluster.trailing_zeros());
    let target = cluster_size(h.size, bits)?;
    if h.backing.is_some() && (target != h.cluster || parent(src)? != parent(dst)?) {
        return Err(VmmError::Unsupported(
            "backed compact requires same directory and cluster size",
        ));
    }
    validate_graph(file, len, &h, false)?;
    let root = load_entries(file, h.l1, h.l1_bytes)?;
    let c = h.cluster;
    create_layout(dst, h.size, bits, None, h.extended() && target >= 16384)?;
    if let Some(name) = &h.backing {
        let format = h.format.map(|f| match f {
            DiskFormat::RawSparse => "raw",
            DiskFormat::Qcow2V3 => "qcow2",
        });
        Qcow2Backend::rebase_backing(dst, name.to_str(), format)?;
    }
    let out = Qcow2Backend::open_read_write(dst)?;
    let mut buf = zeros(c as usize)?;
    for (i, entry) in root.into_iter().enumerate() {
        let table = entry & OFFSET;
        if table == 0 {
            continue;
        }
        for (j, words) in load_entries(file, table, c)?.chunks(h.stride()).enumerate() {
            let entry = Entry::from_words(words);
            if entry.word == 0 && entry.bitmap == 0 {
                continue;
            }
            let at = (i as u64 * h.entries() + j as u64) * c;
            if at >= h.size {
                return Err(VmmError::Unsupported(
                    "compact would discard mappings beyond disk",
                ));
            }
            let part = &mut buf[..c.min(h.size - at) as usize];
            if entry.compressed() {
                part.copy_from_slice(
                    &entry.inflate(c, len, |at, buf| read_exact_at(file, at, buf))?[..part.len()],
                );
            } else if entry.host() != 0 {
                let n = (len - entry.host()).min(part.len() as u64) as usize;
                read_exact_at(file, entry.host(), &mut part[..n])?;
                part[n..].fill(0);
            }
            let step = h.unit().min(target);
            for (k, bytes) in part.chunks_mut(step as usize).enumerate() {
                let offset = at + k as u64 * step;
                match entry.kind(&h, offset) {
                    Kind::Hole => continue,
                    Kind::Zero => bytes.fill(0),
                    Kind::Data => {}
                }
                if bytes.iter().any(|&b| b != 0) {
                    out.write_at(offset, bytes)?;
                } else if h.backing.is_some() {
                    out.discard(offset, bytes.len() as u64)?;
                }
            }
        }
    }
    out.flush()
}
