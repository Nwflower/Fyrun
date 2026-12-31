//! Streaming primitives for length-prefixed fields and bounded device payloads.

use std::io::{self, Read, Seek, SeekFrom, Write};

use vmm_contracts::{VmStateCodec, VmStateSection, VmmError};

pub(super) const MAX_NAME_BYTES: usize = 256;

struct CountingWriter<'a, W: Write> {
    inner: &'a mut W,
    written: u64,
}

impl<W: Write> Write for CountingWriter<'_, W> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let n = self.inner.write(buf)?;
        self.written = self.written.saturating_add(n as u64);
        Ok(n)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

pub(super) fn io_err(context: &str, err: io::Error) -> VmmError {
    VmmError::VmState(format!("{context}: {err}"))
}

pub(super) fn read_u32_le<R: Read>(reader: &mut R, field: &str) -> Result<u32, VmmError> {
    let mut buf = [0u8; 4];
    reader
        .read_exact(&mut buf)
        .map_err(|e| io_err(&format!("read {field}"), e))?;
    Ok(u32::from_le_bytes(buf))
}

pub(super) fn read_u64_le<R: Read>(reader: &mut R, field: &str) -> Result<u64, VmmError> {
    let mut buf = [0u8; 8];
    reader
        .read_exact(&mut buf)
        .map_err(|e| io_err(&format!("read {field}"), e))?;
    Ok(u64::from_le_bytes(buf))
}

pub(super) fn read_bounded_string<R: Read>(
    reader: &mut R,
    field: &str,
    max_len: usize,
) -> Result<String, VmmError> {
    let len = read_u32_le(reader, field)? as usize;
    if len == 0 || len > max_len {
        return Err(VmmError::VmState(format!(
            "invalid {field} length {len} (expected 1..={max_len})"
        )));
    }
    let mut buf = vec![0u8; len];
    reader
        .read_exact(&mut buf)
        .map_err(|e| io_err(&format!("read {field} bytes"), e))?;
    String::from_utf8(buf).map_err(|e| VmmError::VmState(format!("invalid UTF-8 in {field}: {e}")))
}

pub(super) fn write_bounded_string<W: Write>(
    writer: &mut W,
    value: &str,
    field: &str,
) -> Result<(), VmmError> {
    let bytes = value.as_bytes();
    if bytes.is_empty() || bytes.len() > MAX_NAME_BYTES {
        return Err(VmmError::VmState(format!(
            "invalid {field} length {} (expected 1..={MAX_NAME_BYTES})",
            bytes.len()
        )));
    }
    let len = u32::try_from(bytes.len())
        .map_err(|_| VmmError::VmState(format!("{field} length overflow")))?;
    writer
        .write_all(&len.to_le_bytes())
        .map_err(|e| io_err(&format!("write {field} len"), e))?;
    writer
        .write_all(bytes)
        .map_err(|e| io_err(&format!("write {field} bytes"), e))
}

/// Stream a payload once, then patch its actual length without buffering it.
pub(super) fn write_payload<W: Write + Seek>(
    writer: &mut W,
    codec: &dyn VmStateCodec,
) -> Result<u64, VmmError> {
    let len_pos = writer
        .stream_position()
        .map_err(|e| io_err("query payload_len position", e))?;
    writer
        .write_all(&0u64.to_le_bytes())
        .map_err(|e| io_err("write placeholder payload_len", e))?;

    let payload_len = {
        let mut cw = CountingWriter {
            inner: writer,
            written: 0,
        };
        codec.save_to(&mut cw)?;
        cw.written
    };

    let end_pos = writer
        .stream_position()
        .map_err(|e| io_err("query section end position", e))?;
    writer
        .seek(SeekFrom::Start(len_pos))
        .map_err(|e| io_err("seek payload_len", e))?;
    writer
        .write_all(&payload_len.to_le_bytes())
        .map_err(|e| io_err("backpatch payload_len", e))?;
    writer
        .seek(SeekFrom::Start(end_pos))
        .map_err(|e| io_err("seek section end", e))?;

    Ok(payload_len)
}

/// Expose exactly one section to the codec and reject unconsumed bytes.
pub(super) fn load_payload<R: Read + Seek>(
    reader: &mut R,
    offset: u64,
    section: &VmStateSection,
    codec: &dyn VmStateCodec,
) -> Result<(), VmmError> {
    reader
        .seek(SeekFrom::Start(offset))
        .map_err(|e| io_err("seek section payload", e))?;
    let mut limited = reader.take(section.payload_len);
    codec.load_from(section.state_version, &mut limited)?;
    if limited.limit() != 0 {
        return Err(VmmError::VmState(format!(
            "section ({}, {}) consumed {} bytes, expected {}",
            section.device_kind,
            section.instance_id,
            section.payload_len - limited.limit(),
            section.payload_len
        )));
    }
    Ok(())
}
