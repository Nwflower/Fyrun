//! QCOW2 snapshot directory. Retain the original extra fields on rewrite.
use super::header::{Header, MAX_L1_ENTRIES, OFFSET, invalid, load_entries, long, word, zeros};
use crate::{VmmError, raw::read_exact_at};
use std::{
    fs::File,
    time::{SystemTime, UNIX_EPOCH},
};

const MAX_DIRECTORY: u64 = 32 << 20;
const MAX_ROOT_BYTES: u64 = 128 << 20;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Qcow2SnapshotInfo {
    pub id: String,
    pub name: String,
    pub vm_state_size: u64,
    pub date_sec: u32,
    pub date_nsec: u32,
    pub vm_clock_nsec: u64,
    pub icount: Option<u64>,
    pub l1_table_offset: u64,
    pub l1_size: u32,
}

pub(crate) struct Record {
    pub info: Qcow2SnapshotInfo,
    raw_id: Vec<u8>,
    raw_name: Vec<u8>,
    extra: Vec<u8>,
    legacy_vm_size: u32,
}

impl Record {
    pub fn root(&self, file: &File) -> Result<Vec<u64>, VmmError> {
        load_entries(
            file,
            self.info.l1_table_offset,
            u64::from(self.info.l1_size) * 8,
        )
    }

    pub fn disk_size(&self, default: u64) -> u64 {
        if self.extra.len() >= 16 {
            long(&self.extra, 8)
        } else {
            default
        }
    }

    fn length(&self) -> usize {
        (40 + self.extra.len() + self.raw_name.len() + self.raw_id.len()).next_multiple_of(8)
    }

    fn encode(&self, buf: &mut [u8]) {
        let s = &self.info;
        buf[..8].copy_from_slice(&s.l1_table_offset.to_be_bytes());
        buf[8..12].copy_from_slice(&s.l1_size.to_be_bytes());
        buf[12..14].copy_from_slice(&(self.raw_id.len() as u16).to_be_bytes());
        buf[14..16].copy_from_slice(&(self.raw_name.len() as u16).to_be_bytes());
        buf[16..20].copy_from_slice(&s.date_sec.to_be_bytes());
        buf[20..24].copy_from_slice(&s.date_nsec.to_be_bytes());
        buf[24..32].copy_from_slice(&s.vm_clock_nsec.to_be_bytes());
        buf[32..36].copy_from_slice(&self.legacy_vm_size.to_be_bytes());
        buf[36..40].copy_from_slice(&(self.extra.len() as u32).to_be_bytes());
        let mut pos = 40;
        for part in [&self.extra[..], &self.raw_id, &self.raw_name] {
            buf[pos..pos + part.len()].copy_from_slice(part);
            pos += part.len();
        }
    }
}

#[derive(Default)]
pub(crate) struct Directory {
    pub offset: u64,
    pub bytes: u64,
    pub entries: Vec<Record>,
}

fn valid_text(name: &str) -> bool {
    !name.trim().is_empty()
        && name.len() <= u16::MAX as usize
        && !name.chars().any(char::is_control)
}

// Escape every byte of an unprintable label. Reserve the prefix even for
// literal text, so the fallback can never alias a printable snapshot label.
fn escaped(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::from("\\x{");
    for b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 15) as usize] as char);
    }
    out.push('}');
    out
}

fn display(bytes: &[u8]) -> String {
    let text = std::str::from_utf8(bytes).ok().map(str::to_owned);
    #[cfg(all(windows, target_arch = "x86_64"))]
    let text = text.or_else(|| fyrun_host::decode_ansi(bytes));
    text.filter(|s| {
        !s.trim().is_empty() && !s.chars().any(char::is_control) && !s.starts_with("\\x{")
    })
    .unwrap_or_else(|| escaped(bytes))
}

impl Directory {
    pub fn read(file: &File, h: &Header, len: u64, offline: bool) -> Result<Self, VmmError> {
        let mut out = Self {
            offset: h.snapshot_offset,
            ..Self::default()
        };
        let mut roots = 0;
        for index in 0..h.snapshots {
            let at = out.offset + out.bytes;
            let mut b = [0; 40];
            read_exact_at(file, at, &mut b)?;
            let offset = long(&b, 0);
            let l1_size = word(&b, 8);
            let id_len = u16::from_be_bytes([b[12], b[13]]) as usize;
            let name_len = u16::from_be_bytes([b[14], b[15]]) as usize;
            let extra = word(&b, 36) as usize;
            let payload = extra + id_len + name_len;
            let record_len = (40 + payload as u64).next_multiple_of(8);
            // QEMU can end the file immediately after the final
            // name. Never waive bounds on any payload or intervening padding.
            let exact_eof = h.version == 3
                && (offline || matches!(extra, 0 | 8 | 24))
                && index + 1 == h.snapshots
                && at + 40 + payload as u64 == len;
            roots += u64::from(l1_size) * 8;
            if roots > MAX_ROOT_BYTES
                || u64::from(l1_size) > MAX_L1_ENTRIES
                || offset == 0
                || offset > OFFSET
                || !offset.is_multiple_of(h.cluster)
                || offset + u64::from(l1_size) * 8 > len.min(1 << 56)
                || word(&b, 20) >= 1_000_000_000
                || (h.version == 3 && !matches!(extra, 0 | 8 | 16..))
                || out.bytes + record_len > MAX_DIRECTORY
                || (!exact_eof && at + record_len > len.min(1 << 56))
            {
                return Err(invalid("invalid snapshot entry bounds"));
            }
            let mut data = zeros(payload)?;
            read_exact_at(file, at + 40, &mut data)?;
            // qemu-img snapshot -c writes the 24-byte disk-only extension
            // (no VM state or instruction count) up to the last name byte.
            // Do not accept partial padding or truncated native records.
            if exact_eof
                && !offline
                && extra == 24
                && at + record_len > len
                && (long(&data, 0) != 0 || long(&data, 8) != h.size || long(&data, 16) != 0)
            {
                return Err(invalid("invalid snapshot entry bounds"));
            }
            let raw_name = data.split_off(extra + id_len);
            let raw_id = data.split_off(extra);
            if out
                .entries
                .iter()
                .any(|r| r.raw_id == raw_id || r.raw_name == raw_name)
            {
                return Err(invalid("duplicate snapshot ID or name"));
            }
            let id = display(&raw_id);
            let name = display(&raw_name);
            let legacy_vm_size = word(&b, 32);
            let vm_state_size = if extra >= 8 {
                long(&data, 0)
            } else {
                u64::from(legacy_vm_size)
            };
            let icount = (extra >= 24)
                .then(|| long(&data, 16))
                .filter(|&n| n != u64::MAX);
            let record = Record {
                raw_id,
                raw_name,
                extra: data,
                legacy_vm_size,
                info: Qcow2SnapshotInfo {
                    id,
                    name,
                    vm_state_size,
                    date_sec: word(&b, 16),
                    date_nsec: word(&b, 20),
                    vm_clock_nsec: long(&b, 24),
                    icount,
                    l1_table_offset: offset,
                    l1_size,
                },
            };
            let size = record.disk_size(h.size);
            let coverage = h.cluster * h.entries();
            if size == 0
                || size > 64 << 40
                || !size.is_multiple_of(512)
                || size.div_ceil(coverage) + vm_state_size.div_ceil(coverage) > u64::from(l1_size)
            {
                return Err(invalid("snapshot L1 coverage"));
            }
            out.bytes += record_len;
            out.entries.push(record);
        }
        // Two different byte strings can decode to one Windows label. Keep
        // IDs usable even for that case, without changing the on-disk IDs.
        let mut counts = std::collections::HashMap::new();
        for r in &out.entries {
            *counts.entry(r.info.id.clone()).or_insert(0usize) += 1;
        }
        for r in &mut out.entries {
            if counts[&r.info.id] > 1 {
                r.info.id = escaped(&r.raw_id);
            }
        }
        Ok(out)
    }

    pub fn prepare(&self, name: &str, disk_size: u64, l1_size: u32) -> Result<Record, VmmError> {
        if !valid_text(name)
            || self.entries.len() >= 1024
            || self.entries.iter().any(|r| r.raw_name == name.as_bytes())
        {
            return Err(invalid("invalid or duplicate snapshot name or count"));
        }
        let id = (1..=1025)
            .map(|n| n.to_string())
            .find(|id| self.entries.iter().all(|r| r.raw_id != id.as_bytes()))
            .ok_or_else(|| invalid("snapshot IDs exhausted"))?;
        let date = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_err(|_| invalid("snapshot clock"))?;
        let mut extra = vec![0; 24];
        extra[8..16].copy_from_slice(&disk_size.to_be_bytes());
        extra[16..].fill(0xff);
        let record = Record {
            extra,
            raw_id: id.as_bytes().to_vec(),
            raw_name: name.as_bytes().to_vec(),
            legacy_vm_size: 0,
            info: Qcow2SnapshotInfo {
                id,
                name: display(name.as_bytes()),
                vm_state_size: 0,
                date_sec: date
                    .as_secs()
                    .try_into()
                    .map_err(|_| invalid("snapshot timestamp overflow"))?,
                date_nsec: date.subsec_nanos(),
                vm_clock_nsec: 0,
                icount: None,
                l1_table_offset: 0,
                l1_size,
            },
        };
        let roots = self
            .entries
            .iter()
            .map(|r| u64::from(r.info.l1_size))
            .sum::<u64>()
            + u64::from(l1_size);
        if roots * 8 > MAX_ROOT_BYTES || self.bytes + record.length() as u64 > MAX_DIRECTORY {
            return Err(invalid("snapshot metadata budget"));
        }
        Ok(record)
    }

    /// Legacy records inherit the live size. Pin it before growing the image.
    pub fn pin_sizes(&mut self, size: u64) -> Result<bool, VmmError> {
        let extra: usize = self
            .entries
            .iter()
            .map(|r| 16usize.saturating_sub(r.extra.len()))
            .sum();
        if self.bytes + extra as u64 > MAX_DIRECTORY {
            return Err(invalid("snapshot metadata budget"));
        }
        for r in self.entries.iter_mut().filter(|r| r.extra.len() < 16) {
            r.extra = [r.info.vm_state_size.to_be_bytes(), size.to_be_bytes()].concat();
        }
        Ok(extra != 0)
    }

    pub fn encode(&self) -> Result<Vec<u8>, VmmError> {
        let mut buf = zeros(self.entries.iter().map(Record::length).sum())?;
        let mut pos = 0;
        for record in &self.entries {
            record.encode(&mut buf[pos..]);
            pos += record.length();
        }
        Ok(buf)
    }
}
