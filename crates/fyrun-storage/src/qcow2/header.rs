use std::{
    fs::File,
    path::{Path, PathBuf},
};

use crate::{DiskFormat, VmmError, raw::read_exact_at, validate_disk_size};

pub(crate) const OFFSET: u64 = 0x00ff_ffff_ffff_fe00;
pub(crate) const COPIED: u64 = 1 << 63;
pub(crate) const ZERO: u64 = 1;
pub(crate) const MAGIC: u32 = 0x514649fb;
pub(crate) const BACKING_FORMAT: u32 = 0xe2792aca;
pub(crate) const MAX_VIRTUAL_SIZE: u64 = 64 << 40;
const MIN_CLUSTER_BITS: u32 = 9;
const MAX_CLUSTER_BITS: u32 = 21;
const MAX_L1_BYTES: u64 = 32 << 20;
pub(crate) const MAX_L1_ENTRIES: u64 = MAX_L1_BYTES / 8;
pub(crate) const MAX_REF_TABLE: u64 = 8 << 20;
const MAX_BACKING_BYTES: usize = 1023;

pub(crate) fn cluster_size(size: u64, bits: u32) -> Result<u64, VmmError> {
    validate_disk_size(size)?;
    if size > MAX_VIRTUAL_SIZE {
        return Err(invalid("virtual size exceeds 64 TiB"));
    }
    if !(MIN_CLUSTER_BITS..=MAX_CLUSTER_BITS).contains(&bits) {
        return Err(invalid("invalid cluster_bits"));
    }
    Ok(1 << bits)
}

pub(crate) fn backing_name(name: &Path, allow_parent: bool) -> Result<&[u8], VmmError> {
    let value = name
        .to_str()
        .ok_or_else(|| invalid("backing path must be UTF-8"))?;
    if !(1..=MAX_BACKING_BYTES).contains(&value.len()) || value.contains('\0') {
        return Err(invalid("invalid backing name"));
    }
    // Absolute local names are supported for existing overlays. The resolver
    // also checks the canonical destination for both kinds of name.
    let local = if name.is_absolute() && cfg!(windows) {
        value
            .get(2..)
            .filter(|_| value.as_bytes().get(1) == Some(&b':'))
            .ok_or_else(|| invalid("non-local backing path"))?
    } else {
        value
    };
    if local.contains(':')
        || (!name.is_absolute()
            && (value.starts_with(['/', '\\'])
                || (!allow_parent && value.split(['/', '\\']).any(|part| part == ".."))))
    {
        return Err(invalid("invalid backing path"));
    }
    Ok(value.as_bytes())
}

pub(crate) fn invalid(reason: &str) -> VmmError {
    VmmError::Storage(format!("QCOW2: {reason}"))
}

pub(crate) fn word(buf: &[u8], at: usize) -> u32 {
    u32::from_be_bytes(buf.as_chunks::<4>().0[at / 4])
}

pub(crate) fn long(buf: &[u8], at: usize) -> u64 {
    u64::from_be_bytes(buf.as_chunks::<8>().0[at / 8])
}

pub(crate) fn reserved<T>(n: usize) -> Result<Vec<T>, VmmError> {
    let mut out = Vec::new();
    out.try_reserve_exact(n)
        .map_err(|_| invalid("metadata allocation failed"))?;
    Ok(out)
}

pub(crate) fn zeros(n: usize) -> Result<Vec<u8>, VmmError> {
    let mut bytes = reserved(n)?;
    bytes.resize(n, 0);
    Ok(bytes)
}

pub(crate) fn load_entries(file: &File, at: u64, size: u64) -> Result<Vec<u64>, VmmError> {
    if size > MAX_L1_BYTES || !size.is_multiple_of(8) || at.checked_add(size).is_none() {
        return Err(invalid("table size or offset"));
    }
    let mut out = reserved((size / 8) as usize)?;
    let mut scratch = [0; 16384];
    let mut done = 0;
    while done < size {
        let n = (size - done).min(scratch.len() as u64) as usize;
        read_exact_at(file, at + done, &mut scratch[..n])?;
        out.extend(
            scratch[..n]
                .as_chunks::<8>()
                .0
                .iter()
                .copied()
                .map(u64::from_be_bytes),
        );
        done += n as u64;
    }
    Ok(out)
}

pub(crate) struct Tables {
    pub l1: Vec<u64>,
    pub refs: Vec<u64>,
    pub metadata: Vec<u64>,
}

#[derive(Debug)]
pub(crate) struct Header {
    pub version: u32,
    pub features: u64,
    pub size: u64,
    pub cluster: u64,
    pub l1: u64,
    pub l1_bytes: u64,
    pub refs: u64,
    pub ref_bytes: u64,
    pub backing: Option<PathBuf>,
    pub format: Option<DiskFormat>,
    pub order: u32,
    pub autoclear: u64,
    pub snapshots: u32,
    pub snapshot_offset: u64,
}

impl Header {
    pub fn read(file: &File, len: u64, writable: bool) -> Result<Self, VmmError> {
        Self::read_inner(file, len, writable, false).map(|(h, _)| h)
    }

    /// Reads header metadata for read-only inspection, allowing the dirty bit
    /// (returned as the second tuple element) while still rejecting corrupt images.
    pub fn read_inspect(file: &File, len: u64) -> Result<(Self, bool), VmmError> {
        Self::read_inner(file, len, false, true)
    }

    fn read_inner(
        file: &File,
        len: u64,
        writable: bool,
        allow_dirty: bool,
    ) -> Result<(Self, bool), VmmError> {
        let mut b = [0; 104];
        read_exact_at(file, 0, &mut b)?;
        if word(&b, 0) != MAGIC {
            return Err(invalid("invalid magic"));
        }
        let version = word(&b, 4);
        if !matches!(version, 2 | 3) {
            return Err(VmmError::Unsupported("QCOW2 version"));
        }
        if word(&b, 32) != 0 {
            return Err(VmmError::Unsupported("QCOW2 encryption"));
        }
        let size = long(&b, 24);
        let cluster = cluster_size(size, word(&b, 20))?;
        let mut header_len = 72;
        let mut order = 4;
        let flags = if version == 3 { long(&b, 72) } else { 0 };
        let dirty = version == 3 && flags & 1 != 0;
        if version == 3 {
            if flags & 2 != 0 || (dirty && !allow_dirty) {
                return Err(invalid("dirty or corrupt image"));
            }
            if flags & 4 != 0 {
                return Err(VmmError::Unsupported("QCOW2 external data"));
            }
            if flags & !(1 | 8 | 16) != 0 {
                return Err(VmmError::Unsupported("QCOW2 incompatible feature"));
            }
            header_len = u64::from(word(&b, 100));
            if !(104..=cluster).contains(&header_len) || !header_len.is_multiple_of(8) {
                return Err(invalid("invalid header length"));
            }
            if flags & 8 != 0 {
                if header_len <= 104 {
                    return Err(invalid("missing compression type"));
                }
                let mut kind = [0; 1];
                read_exact_at(file, 104, &mut kind)?;
                return Err(match kind[0] {
                    0 => invalid("compression feature set for default type"),
                    1 => VmmError::Unsupported(
                        "QCOW2 zstd compression: convert to uncompressed QCOW2 before importing",
                    ),
                    _ => VmmError::Unsupported("QCOW2 unknown compression type"),
                });
            }
            if flags & 16 != 0 && cluster < 16384 {
                return Err(invalid("extended L2 needs at least 16 KiB clusters"));
            }
            order = word(&b, 96);
            if order > 6 {
                return Err(invalid("refcount order"));
            }
            if writable && order != 4 {
                return Err(VmmError::Unsupported("QCOW2 non-16-bit refcounts"));
            }
        }
        let snapshots = word(&b, 60);
        let snapshot_offset = long(&b, 64);
        if snapshots > 1024 || (snapshots == 0) != (snapshot_offset == 0) {
            return Err(invalid("snapshot count or offset"));
        }
        let l1 = long(&b, 40);
        let l1_bytes = u64::from(word(&b, 36)) * 8;
        let refs = long(&b, 48);
        let ref_bytes = u64::from(word(&b, 56)) * cluster;
        let valid = |off: u64, bytes: u64| {
            off >= cluster
                && off <= OFFSET
                && off.is_multiple_of(cluster)
                && off
                    .checked_add(bytes)
                    .is_some_and(|end| end <= len.min(1 << 56))
        };
        if snapshots != 0 && !valid(snapshot_offset, 40) {
            return Err(invalid("snapshot table bounds"));
        }
        if !valid(l1, l1_bytes)
            || l1_bytes > MAX_L1_BYTES
            || l1_bytes / 8 < size.div_ceil(cluster * (cluster / if flags == 16 { 16 } else { 8 }))
        {
            return Err(invalid("invalid L1 bounds or coverage"));
        }
        if ref_bytes == 0
            || ref_bytes > MAX_REF_TABLE
            || !valid(refs, ref_bytes)
            || (refs < l1 + l1_bytes && l1 < refs + ref_bytes)
        {
            return Err(invalid("invalid refcount table bounds"));
        }
        let mut out = Self {
            version,
            features: flags,
            size,
            cluster,
            l1,
            l1_bytes,
            refs,
            ref_bytes,
            order,
            autoclear: if version == 3 { long(&b, 88) } else { 0 },
            snapshots,
            snapshot_offset,
            backing: None,
            format: None,
        };
        let start = long(&b, 8);
        let count = u64::from(word(&b, 16));
        if start == 0 && count != 0 {
            return Err(invalid("backing length without offset"));
        }
        if start != 0
            && (!(1..=MAX_BACKING_BYTES as u64).contains(&count)
                || start < header_len
                || start.checked_add(count).is_none_or(|end| end > cluster))
        {
            return Err(invalid("invalid backing filename bounds"));
        }
        if start != 0 || version == 3 {
            let end = if start == 0 { cluster } else { start };
            let mut head = zeros((end + count) as usize)?;
            read_exact_at(file, 0, &mut head)?;
            if header_len > 104 && head[104] != 0 {
                return Err(invalid("compression type without feature"));
            }
            out.parse_backing(&head, header_len as usize, end as usize)?;
        }
        Ok((out, dirty))
    }

    // This engine implements no autoclear feature. Clear only after all
    // validation succeeds and before issuing any other writes.
    pub fn clear_autoclear(&self, file: &File) -> Result<(), VmmError> {
        if self.autoclear != 0 {
            crate::raw::write_all_at(file, 88, &[0; 8])?;
            file.sync_data().map_err(crate::raw::io_error)?;
        }
        Ok(())
    }

    fn parse_backing(&mut self, b: &[u8], mut pos: usize, end: usize) -> Result<(), VmmError> {
        while pos < end {
            if end - pos < 8 {
                return Err(invalid("truncated extension header"));
            }
            let kind = word(b, pos);
            let n = word(b, pos + 4) as usize;
            if kind == 0 {
                if n != 0 {
                    return Err(invalid("invalid extension terminator"));
                }
                break;
            }
            pos += 8;
            if n > end - pos || n.next_multiple_of(8) > end - pos {
                return Err(invalid("invalid extension length"));
            }
            if kind == BACKING_FORMAT {
                if end == b.len() || self.format.is_some() {
                    return Err(invalid("orphan or duplicate backing format"));
                }
                self.format = Some(match &b[pos..pos + n] {
                    b"raw" => DiskFormat::RawSparse,
                    b"qcow2" => DiskFormat::Qcow2V3,
                    _ => return Err(VmmError::Unsupported("QCOW2 backing format")),
                });
            }
            pos += n.next_multiple_of(8);
            if pos == end {
                return Err(invalid("missing extension terminator"));
            }
        }
        if end == b.len() {
            return Ok(());
        }
        let name =
            std::str::from_utf8(&b[end..]).map_err(|_| invalid("backing path must be UTF-8"))?;
        backing_name(Path::new(name), true)?;
        self.backing = Some(PathBuf::from(name));
        Ok(())
    }

    pub fn tables(&self, file: &File, len: u64) -> Result<Tables, VmmError> {
        let l1 = load_entries(file, self.l1, self.l1_bytes)?;
        let refs = load_entries(file, self.refs, self.ref_bytes)?;
        if refs.first().is_none_or(|&block| block == 0) {
            return Err(invalid("missing header refcount block"));
        }
        let used = l1.iter().chain(&refs).filter(|&&v| v != 0).count();
        let mut metadata = reserved(used)?;
        for &entry in l1.iter().filter(|&&e| e != 0) {
            metadata.push(self.descriptor(entry, false, len)?);
        }
        for &entry in refs.iter().filter(|&&e| e != 0) {
            if entry & !OFFSET != 0 {
                return Err(invalid("refcount block reserved bits"));
            }
            metadata.push(self.descriptor(entry, false, len)?);
        }
        metadata.sort_unstable();
        if metadata.windows(2).any(|pair| pair[0] == pair[1]) {
            return Err(invalid("aliased metadata clusters"));
        }
        Ok(Tables { l1, refs, metadata })
    }

    pub fn descriptor(&self, entry: u64, data: bool, len: u64) -> Result<u64, VmmError> {
        let allowed = OFFSET
            | COPIED
            | if data && self.version == 3 && !self.extended() {
                ZERO
            } else {
                0
            };
        let offset = entry & OFFSET;
        if entry & !allowed != 0 || (offset == 0 && entry & COPIED != 0) {
            return Err(invalid("invalid cluster descriptor"));
        }
        if offset != 0
            && (!offset.is_multiple_of(self.cluster)
                || offset >= len
                || (!data
                    && (offset.checked_add(self.cluster).is_none_or(|end| end > len)
                        || (self.refs..self.refs + self.ref_bytes).contains(&offset)))
                || (!data && (self.l1..self.l1 + self.l1_bytes).contains(&offset)))
        {
            return Err(invalid("invalid cluster offset"));
        }
        Ok(offset)
    }
}
