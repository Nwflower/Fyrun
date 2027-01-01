//! Read-only offline VMDK import. No VMDK writer or VM disk format is exposed.
use crate::{
    BlockBackend, DiskFormat, Qcow2Backend, RawImageBackend, VmmError, create_qcow2, inflate,
    qcow2::header::MAX_VIRTUAL_SIZE,
    raw::{io_error, open_image, read_exact_at},
};
use std::{
    fs::File,
    path::{Path, PathBuf},
};

const DESCRIPTOR_LIMIT: u64 = 1 << 20;
const MAGIC: &[u8] = b"KDMV";

fn invalid(reason: &str) -> VmmError {
    VmmError::Storage(format!("VMDK: {reason}"))
}

fn sector(n: u64) -> Result<u64, VmmError> {
    n.checked_mul(512).ok_or_else(|| invalid("sector overflow"))
}

fn le32(bytes: &[u8], at: usize) -> u32 {
    u32::from_le_bytes(bytes.as_chunks::<4>().0[at / 4])
}

fn le64(bytes: &[u8], at: usize) -> u64 {
    u64::from(le32(bytes, at)) | (u64::from(le32(bytes, at + 4)) << 32)
}

fn descriptor(file: &File, at: u64, len: u64) -> Result<String, VmmError> {
    if len > DESCRIPTOR_LIMIT || at.checked_add(len).is_none() {
        return Err(invalid("invalid descriptor bounds"));
    }
    let mut bytes = vec![0; len as usize];
    read_exact_at(file, at, &mut bytes)?;
    let end = bytes.iter().position(|&b| b == 0).unwrap_or(bytes.len());
    let text = std::str::from_utf8(&bytes[..end]).map_err(|_| invalid("descriptor encoding"))?;
    for line in text.lines() {
        if let Some((key, value)) = line.split_once('=') {
            let key = key.trim();
            if key.eq_ignore_ascii_case("parentFileNameHint")
                || (key.eq_ignore_ascii_case("parentCID")
                    && !value
                        .trim()
                        .trim_matches('"')
                        .eq_ignore_ascii_case("ffffffff"))
            {
                return Err(VmmError::Unsupported(
                    "VMDK linked clone: flatten the parent chain before import",
                ));
            }
        }
    }
    Ok(text.to_owned())
}

/// Probe the container signature rather than relying on a filename extension.
pub fn detect(path: &Path) -> Result<bool, VmmError> {
    if crate::raw::device_path(path) {
        return Ok(false);
    }
    let (file, len) = open_image(path, false)?;
    probe(&file, len)
}

pub(crate) fn probe(file: &File, len: u64) -> Result<bool, VmmError> {
    let mut header = [0; 512];
    let n = len.min(512) as usize;
    read_exact_at(file, 0, &mut header[..n])?;
    let bytes = header[..n]
        .strip_prefix(&[0xef, 0xbb, 0xbf])
        .unwrap_or(&header[..n]);
    Ok(bytes.starts_with(MAGIC)
        || bytes
            .trim_ascii_start()
            .starts_with(b"# Disk DescriptorFile")
        || (bytes.starts_with(b"version=1") && bytes.windows(10).any(|s| s == b"createType")))
}

struct Sparse {
    size: u64,
    grain: u64,
    directory: u64,
    entries: u64,
    compressed: bool,
    zero_grain: bool,
}

impl Sparse {
    fn open(file: &File, len: u64) -> Result<Self, VmmError> {
        let mut b = [0; 512];
        read_exact_at(file, 0, &mut b)?;
        if !b.starts_with(MAGIC) {
            return Err(invalid("bad sparse magic"));
        }
        if le64(&b, 56) == u64::MAX {
            // streamOptimized stores a second header immediately before the EOS sector.
            let at = len
                .checked_sub(1024)
                .ok_or_else(|| invalid("missing footer"))?;
            read_exact_at(file, at, &mut b)?;
            if !b.starts_with(MAGIC) {
                return Err(invalid("invalid sparse footer"));
            }
        }
        let flags = le32(&b, 8);
        let size = sector(le64(&b, 12))?;
        let grain = sector(le64(&b, 20))?;
        let entries = u64::from(le32(&b, 44));
        let directory = sector(le64(&b, 56))?;
        let algorithm = u16::from_le_bytes([b[77], b[78]]);
        if !(1..=3).contains(&le32(&b, 4))
            || size == 0
            || size > MAX_VIRTUAL_SIZE
            || !grain.is_power_of_two()
            || grain > 16 << 20
            || entries == 0
            || entries > 65536
            || directory == 0
            || directory > len
            || size.div_ceil(grain * entries) * 4 > len - directory
        {
            return Err(invalid("invalid sparse geometry or grain directory"));
        }
        if !matches!((flags >> 16, algorithm), (0, 0) | (3, 1)) {
            return Err(VmmError::Unsupported("VMDK compression or grain markers"));
        }
        if le64(&b, 28) != 0 {
            descriptor(file, sector(le64(&b, 28))?, sector(le64(&b, 36))?)?;
        }
        Ok(Self {
            size,
            grain,
            directory,
            entries,
            compressed: algorithm == 1,
            zero_grain: flags & 4 != 0,
        })
    }

    fn import(&self, file: &File, dst: &dyn BlockBackend, base: u64) -> Result<(), VmmError> {
        let mut buf = vec![0; self.grain as usize];
        let mut table = vec![0; self.entries as usize * 4];
        let span = self.grain * self.entries;
        for i in 0..self.size.div_ceil(span) {
            let mut pointer = [0; 4];
            read_exact_at(file, self.directory + 4 * i, &mut pointer)?;
            let gt = u32::from_le_bytes(pointer);
            if gt == 0 {
                continue;
            }
            read_exact_at(file, u64::from(gt) * 512, &mut table)?;
            for (j, slot) in table.as_chunks::<4>().0.iter().enumerate() {
                let at = i * span + j as u64 * self.grain;
                if at >= self.size {
                    break;
                }
                let grain = u32::from_le_bytes(*slot);
                if grain == 0 || (grain == 1 && self.zero_grain) {
                    continue;
                }
                let host = u64::from(grain) * 512;
                let n = self.grain.min(self.size - at) as usize;
                if self.compressed {
                    let mut marker = [0; 12];
                    read_exact_at(file, host, &mut marker)?;
                    let len = le32(&marker, 8) as usize;
                    if le64(&marker, 0) != at / 512 || len == 0 || len > buf.len() * 2 + 64 {
                        return Err(invalid("bad compressed grain marker"));
                    }
                    let mut payload = vec![0; len];
                    read_exact_at(file, host + 12, &mut payload)?;
                    // The last grain may be padded or end at virtual EOF.
                    if n != buf.len() {
                        inflate::zlib(&payload, &mut buf)
                            .or_else(|_| inflate::zlib(&payload, &mut buf[..n]))?;
                    } else {
                        inflate::zlib(&payload, &mut buf)?;
                    }
                } else {
                    read_exact_at(file, host, &mut buf[..n])?;
                }
                if buf[..n].iter().any(|&b| b != 0) {
                    dst.write_at(base + at, &buf[..n])?;
                }
            }
        }
        Ok(())
    }
}

enum Layout {
    Flat(u64),
    Sparse(Sparse),
}
struct Extent {
    file: File,
    size: u64,
    layout: Layout,
}

pub struct Image {
    paths: Vec<PathBuf>,
    extents: Vec<Extent>,
    size: u64,
    file_size: u64,
}

impl Image {
    pub fn size(&self) -> u64 {
        self.size
    }
    pub fn file_size(&self) -> u64 {
        self.file_size
    }
    pub fn sources(&self) -> &[PathBuf] {
        &self.paths
    }
    pub fn grain_size(&self) -> Option<u64> {
        self.extents.first().and_then(|e| match &e.layout {
            Layout::Sparse(s) => Some(s.grain),
            _ => None,
        })
    }

    pub fn open(path: &Path) -> Result<Self, VmmError> {
        let path = path.canonicalize().map_err(io_error)?;
        let (file, len) = open_image(&path, false)?;
        let mut image = Self {
            paths: vec![path.clone()],
            extents: Vec::new(),
            size: 0,
            file_size: len,
        };
        let mut magic = [0; 4];
        read_exact_at(&file, 0, &mut magic)?;
        if magic == MAGIC {
            let sparse = Sparse::open(&file, len)?;
            image.size = sparse.size;
            image.extents.push(Extent {
                file,
                size: sparse.size,
                layout: Layout::Sparse(sparse),
            });
        } else {
            let text = descriptor(&file, 0, len)?;
            let root = path.parent().ok_or_else(|| invalid("missing root"))?;
            for line in text.trim_start_matches('\u{feff}').lines().map(str::trim) {
                if line.is_empty() || line.starts_with('#') {
                    continue;
                }
                if matches!(
                    line.split_whitespace().next(),
                    Some("RW" | "RDONLY" | "NOACCESS")
                ) {
                    image.add(root, line)?;
                } else if !line.contains('=') {
                    return Err(invalid("invalid descriptor line"));
                }
            }
        }
        if image.size == 0 {
            return Err(invalid("no extents"));
        }
        Ok(image)
    }

    fn add(&mut self, root: &Path, line: &str) -> Result<(), VmmError> {
        if self.extents.len() >= 1024 {
            return Err(invalid("too many extents"));
        }
        let mut parts = line.split('"');
        let fields: Vec<_> = parts
            .next()
            .unwrap_or_default()
            .split_whitespace()
            .collect();
        let [access, count, kind] = fields.as_slice() else {
            return Err(invalid("bad extent fields"));
        };
        if *access == "NOACCESS" {
            return Err(invalid("inaccessible extent"));
        }
        let name = parts.next().ok_or_else(|| invalid("extent filename"))?;
        let tail = parts
            .next()
            .ok_or_else(|| invalid("missing closing quote"))?
            .trim();
        if parts.next().is_some()
            || name.is_empty()
            || name.contains(':')
            || name.starts_with(['/', '\\'])
            || name.split(['/', '\\']).any(|s| s == "..")
        {
            return Err(invalid("unsafe extent filename"));
        }
        let path = root.join(name).canonicalize().map_err(io_error)?;
        if !path.starts_with(root) || !path.is_file() || path == self.paths[0] {
            return Err(invalid(
                "extent outside descriptor directory or self reference",
            ));
        }
        let size = sector(count.parse().map_err(|_| invalid("extent size"))?)?;
        if size == 0 || size > MAX_VIRTUAL_SIZE - self.size {
            return Err(invalid("extent size"));
        }
        let (file, len) = open_image(&path, false)?;
        let layout = match *kind {
            "FLAT" => {
                let offset = if tail.is_empty() {
                    0
                } else {
                    sector(tail.parse().map_err(|_| invalid("flat offset"))?)?
                };
                if offset > len || size > len - offset {
                    return Err(invalid("short flat extent"));
                }
                Layout::Flat(offset)
            }
            "SPARSE" if tail.is_empty() => {
                let sparse = Sparse::open(&file, len)?;
                if sparse.size != size {
                    return Err(invalid("sparse capacity mismatch"));
                }
                Layout::Sparse(sparse)
            }
            _ => return Err(VmmError::Unsupported("VMDK extent type")),
        };
        self.size += size;
        if !self.paths.contains(&path) {
            self.file_size = self
                .file_size
                .checked_add(len)
                .ok_or_else(|| invalid("file size overflow"))?;
            self.paths.push(path);
        }
        self.extents.push(Extent { file, size, layout });
        Ok(())
    }

    /// Write only to a new staging file. Publication is the CLI's responsibility.
    pub fn convert(&self, dst: &Path, format: DiskFormat, bits: u32) -> Result<(), VmmError> {
        let out: Box<dyn BlockBackend> = match format {
            DiskFormat::RawSparse => Box::new(RawImageBackend::create_sparse(dst, self.size, 512)?),
            DiskFormat::Qcow2V3 => {
                create_qcow2(dst, self.size, bits, None)?;
                Box::new(Qcow2Backend::open_read_write(dst)?)
            }
        };
        let mut base = 0;
        for extent in &self.extents {
            match &extent.layout {
                Layout::Sparse(sparse) => sparse.import(&extent.file, &*out, base)?,
                Layout::Flat(offset) => {
                    let mut buf = vec![0; 1 << 20];
                    let mut done = 0;
                    while done < extent.size {
                        let n = (extent.size - done).min(buf.len() as u64) as usize;
                        read_exact_at(&extent.file, offset + done, &mut buf[..n])?;
                        if buf[..n].iter().any(|&b| b != 0) {
                            out.write_at(base + done, &buf[..n])?;
                        }
                        done += n as u64;
                    }
                }
            }
            base += extent.size;
        }
        out.flush()
    }
}
