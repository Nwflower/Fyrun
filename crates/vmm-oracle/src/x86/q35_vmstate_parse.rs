//! VMState envelope and Q35 field-level span parser.

use serde_json::Value;
use vmm_contracts::{VMSTATE_MAGIC, VmmError};

use super::q35_vmstate::{Q35SnapshotSpan, lapic_field_spans};

const FOOTER_MAGIC: &[u8; 8] = b"RVMMSEND";
const IRQ_LEN: usize = 2 + 2 * 8 + 24 * 18;
const PCI_LEN: usize = 10;
const MAX_BLOB: usize = 1 << 20;

fn err(msg: impl Into<String>) -> VmmError {
    VmmError::VmState(msg.into())
}

struct Reader<'a> {
    data: &'a [u8],
    pos: usize,
}

impl<'a> Reader<'a> {
    fn new(data: &'a [u8]) -> Self {
        Self { data, pos: 0 }
    }

    fn take(&mut self, n: usize) -> Result<&'a [u8], VmmError> {
        let end = self
            .pos
            .checked_add(n)
            .ok_or_else(|| err("snapshot offset overflow"))?;
        let slice = self
            .data
            .get(self.pos..end)
            .ok_or_else(|| err(format!("truncated snapshot at {:#x} len {n}", self.pos)))?;
        self.pos = end;
        Ok(slice)
    }

    fn u32(&mut self) -> Result<u32, VmmError> {
        let b = self.take(4)?;
        Ok(u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
    }

    fn u64(&mut self) -> Result<u64, VmmError> {
        let b = self.take(8)?;
        Ok(u64::from_le_bytes([
            b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7],
        ]))
    }
}

fn read_u64_at(data: &[u8], off: usize) -> Result<u64, VmmError> {
    let end = off
        .checked_add(8)
        .ok_or_else(|| err("snapshot read overflow"))?;
    let bytes = data
        .get(off..end)
        .ok_or_else(|| err(format!("truncated snapshot read at {off:#x}")))?;
    Ok(u64::from_le_bytes([
        bytes[0], bytes[1], bytes[2], bytes[3], bytes[4], bytes[5], bytes[6], bytes[7],
    ]))
}

fn push_span(
    spans: &mut Vec<Q35SnapshotSpan>,
    base: usize,
    start: usize,
    end: usize,
    label: String,
    allowed_diff_mask: u8,
) {
    spans.push(Q35SnapshotSpan {
        label,
        start: base + start,
        end: base + end,
        allowed_diff_mask,
    });
}

fn push_fixed(
    payload: &[u8],
    pos: &mut usize,
    base: usize,
    spans: &mut Vec<Q35SnapshotSpan>,
    label: String,
    len: usize,
    allowed_diff_mask: u8,
) -> Result<(), VmmError> {
    let start = *pos;
    let end = start
        .checked_add(len)
        .ok_or_else(|| err("snapshot field overflow"))?;
    if end > payload.len() {
        return Err(err(format!("truncated snapshot field {label}")));
    }
    *pos = end;
    push_span(spans, base, start, end, label, allowed_diff_mask);
    Ok(())
}

fn read_blob<'a>(
    payload: &'a [u8],
    pos: &mut usize,
    base: usize,
    spans: &mut Vec<Q35SnapshotSpan>,
    name: &str,
) -> Result<(&'a [u8], usize), VmmError> {
    let len_start = *pos;
    let len = usize::try_from(read_u64_at(payload, len_start)?)
        .map_err(|_| err(format!("{name} length overflow")))?;
    if len > MAX_BLOB {
        return Err(err(format!("oversized {name} blob {len}")));
    }
    let after_len = len_start
        .checked_add(8)
        .ok_or_else(|| err("blob offset overflow"))?;
    push_span(spans, base, len_start, after_len, format!("{name}_len"), 0);
    let data_end = after_len
        .checked_add(len)
        .ok_or_else(|| err("blob end overflow"))?;
    if data_end > payload.len() {
        return Err(err(format!("truncated {name} blob")));
    }
    *pos = data_end;
    Ok((&payload[after_len..data_end], after_len))
}

fn parse_cpu(
    payload: &[u8],
    pos: &mut usize,
    cpu: usize,
    base: usize,
    spans: &mut Vec<Q35SnapshotSpan>,
) -> Result<(), VmmError> {
    const REGS: [&str; 25] = [
        "rax", "rbx", "rcx", "rdx", "rsi", "rdi", "rbp", "rsp", "r8", "r9", "r10", "r11", "r12",
        "r13", "r14", "r15", "rip", "rflags", "cr0", "cr2", "cr3", "cr4", "cr8", "efer", "xcr0",
    ];
    for name in REGS {
        push_fixed(
            payload,
            pos,
            base,
            spans,
            format!("cpu{cpu}.regs.{name}"),
            8,
            0,
        )?;
    }
    push_fixed(
        payload,
        pos,
        base,
        spans,
        format!("cpu{cpu}.regs.apic_base"),
        8,
        0,
    )?;
    for name in ["cs", "ds", "es", "fs", "gs", "ss", "ldtr", "tr"] {
        push_fixed(
            payload,
            pos,
            base,
            spans,
            format!("cpu{cpu}.sreg.{name}"),
            16,
            0,
        )?;
    }
    for name in ["gdtr", "idtr"] {
        push_fixed(
            payload,
            pos,
            base,
            spans,
            format!("cpu{cpu}.table.{name}"),
            16,
            0,
        )?;
    }
    push_fixed(
        payload,
        pos,
        base,
        spans,
        format!("cpu{cpu}.run_state"),
        8,
        0,
    )?;
    let tag = read_u64_at(payload, *pos)?;
    let pending_len = match tag {
        0 | 1 => 8,
        2 => 16,
        3 => 32,
        _ => return Err(err(format!("invalid pending event tag {tag} in cpu{cpu}"))),
    };
    push_fixed(
        payload,
        pos,
        base,
        spans,
        format!("cpu{cpu}.pending_event"),
        pending_len,
        0,
    )?;
    push_fixed(
        payload,
        pos,
        base,
        spans,
        format!("cpu{cpu}.misc_enable"),
        8,
        0,
    )?;
    let count = read_u64_at(payload, *pos)?;
    push_fixed(
        payload,
        pos,
        base,
        spans,
        format!("cpu{cpu}.msr_count"),
        8,
        0,
    )?;
    if count > 1024 {
        return Err(err(format!("unreasonable MSR count {count} in cpu{cpu}")));
    }
    for _ in 0..count {
        let index = read_u64_at(payload, *pos)?;
        push_fixed(
            payload,
            pos,
            base,
            spans,
            format!("cpu{cpu}.msr_index"),
            8,
            0,
        )?;
        let (label, mask) = if index == 0x10 {
            (format!("cpu{cpu}.msr.tsc"), 0xFF)
        } else {
            (format!("cpu{cpu}.msr.0x{index:x}"), 0)
        };
        push_fixed(payload, pos, base, spans, label, 8, mask)?;
    }
    let (xsave, xsave_start) = read_blob(payload, pos, base, spans, &format!("cpu{cpu}.xsave"))?;
    if !xsave.is_empty() {
        push_span(
            spans,
            base,
            xsave_start,
            xsave_start + xsave.len(),
            format!("cpu{cpu}.xsave"),
            0,
        );
    }
    let (lapic, lapic_start) = read_blob(payload, pos, base, spans, &format!("cpu{cpu}.lapic"))?;
    for (start, end, label, mask) in lapic_field_spans(lapic) {
        push_span(
            spans,
            base,
            lapic_start + start,
            lapic_start + end,
            format!("cpu{cpu}.{label}"),
            mask,
        );
    }
    Ok(())
}

fn parse_q35_payload(
    payload: &[u8],
    base: usize,
    range_count: usize,
    spans: &mut Vec<Q35SnapshotSpan>,
) -> Result<(), VmmError> {
    let mut stream = serde_json::Deserializer::from_slice(payload).into_iter::<Value>();
    let blueprint = stream
        .next()
        .ok_or_else(|| err("missing q35 blueprint"))?
        .map_err(|e| err(format!("q35 blueprint JSON: {e}")))?;
    let json_len = stream.byte_offset();
    let vcpus = blueprint
        .get("vcpu_count")
        .and_then(Value::as_u64)
        .ok_or_else(|| err("q35 blueprint lacks vcpu_count"))?;
    let vcpus = usize::try_from(vcpus).map_err(|_| err("q35 vcpu_count overflow"))?;
    if vcpus == 0 || vcpus > 254 {
        return Err(err("q35 vcpu_count out of range"));
    }
    let ranges_len = range_count
        .checked_mul(17)
        .ok_or_else(|| err("q35 layout range overflow"))?;
    let layout_end = json_len
        .checked_add(ranges_len)
        .ok_or_else(|| err("q35 layout overflow"))?;
    if layout_end > payload.len() {
        return Err(err("truncated q35 layout ranges"));
    }
    push_span(spans, base, 0, layout_end, "q35.layout".into(), 0);
    let mut ranges = Vec::with_capacity(range_count);
    for i in 0..range_count {
        let off = json_len + i * 17;
        ranges.push((
            read_u64_at(payload, off)?,
            read_u64_at(payload, off + 8)?,
            payload[off + 16],
        ));
    }
    let mut pos = layout_end;
    push_fixed(payload, &mut pos, base, spans, "q35.pci".into(), PCI_LEN, 0)?;
    push_fixed(payload, &mut pos, base, spans, "q35.irq".into(), IRQ_LEN, 0)?;
    for cpu in 0..vcpus {
        parse_cpu(payload, &mut pos, cpu, base, spans)?;
    }
    for (idx, (_, size, kind)) in ranges.iter().enumerate() {
        if !matches!(*kind, 1 | 2) {
            continue;
        }
        let len = usize::try_from(*size).map_err(|_| err("q35 range size overflow"))?;
        let label = if *kind == 1 {
            format!("q35.ram.{idx}")
        } else {
            format!("q35.firmware.{idx}")
        };
        push_fixed(payload, &mut pos, base, spans, label, len, 0)?;
    }
    if pos != payload.len() {
        return Err(err(format!(
            "q35 section trailing bytes {}",
            payload.len() - pos
        )));
    }
    Ok(())
}

pub(super) fn parse_snapshot_spans(
    bytes: &[u8],
    range_count: usize,
) -> Result<Vec<Q35SnapshotSpan>, VmmError> {
    let mut reader = Reader::new(bytes);
    if reader.take(8)? != VMSTATE_MAGIC {
        return Err(err("invalid VMState magic"));
    }
    let header_len = reader.u32()? as usize;
    reader.take(header_len)?;
    let section_count = reader.u32()? as usize;
    let mut spans = Vec::new();
    for _ in 0..section_count {
        let kind_len = reader.u32()? as usize;
        let kind = std::str::from_utf8(reader.take(kind_len)?)
            .map_err(|_| err("invalid section kind UTF-8"))?
            .to_owned();
        let inst_len = reader.u32()? as usize;
        let inst = std::str::from_utf8(reader.take(inst_len)?)
            .map_err(|_| err("invalid section instance UTF-8"))?
            .to_owned();
        let _version = reader.u32()?;
        let payload_len =
            usize::try_from(reader.u64()?).map_err(|_| err("payload length overflow"))?;
        let start = reader.pos;
        let payload = reader.take(payload_len)?;
        if kind == "q35" {
            parse_q35_payload(payload, start, range_count, &mut spans)?;
        } else {
            push_span(
                &mut spans,
                start,
                0,
                payload.len(),
                format!("section.{kind}.{inst}"),
                0,
            );
        }
    }
    if reader.take(8)? != FOOTER_MAGIC {
        return Err(err("invalid VMState footer"));
    }
    if reader.pos != bytes.len() {
        return Err(err("trailing bytes after VMState footer"));
    }
    Ok(spans)
}
