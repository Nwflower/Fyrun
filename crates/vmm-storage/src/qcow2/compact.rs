//! Rebuild only mapped guest clusters. Holes inherit the backing image,
//! while explicit zeros must continue to mask its contents.
use super::header::{Header, OFFSET, ZERO, cluster_size, load_entries, zeros};
use super::img::{create_qcow2, validate_graph};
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
    let h = Header::read(&file, len, false)?;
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
    validate_graph(&file, len, &h)?;
    let root = load_entries(&file, h.l1, h.l1_bytes)?;
    let c = h.cluster;
    create_qcow2(dst, h.size, bits, None)?;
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
        for (j, slot) in load_entries(&file, table, c)?.into_iter().enumerate() {
            if slot == 0 {
                continue;
            }
            let at = (i as u64 * (c / 8) + j as u64) * c;
            if at >= h.size {
                return Err(VmmError::Unsupported(
                    "compact would discard mappings beyond disk",
                ));
            }
            let part = &mut buf[..c.min(h.size - at) as usize];
            let host = slot & OFFSET;
            if slot & ZERO != 0 {
                part.fill(0);
            } else {
                let n = (len - host).min(part.len() as u64) as usize;
                read_exact_at(&file, host, &mut part[..n])?;
                part[n..].fill(0);
            }
            for (k, bytes) in part.chunks(target as usize).enumerate() {
                let offset = at + k as u64 * target;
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
