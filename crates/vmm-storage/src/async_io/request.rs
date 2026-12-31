use super::*;
use vmm_contracts::guest_mem_ops::{guest_read_bytes, guest_write_bytes};
pub(super) fn validate(caps: BlockCaps, req: &BlockRequest, owned: bool) -> Result<(), VmmError> {
    if matches!(req.op, BlockOp::Write { .. } | BlockOp::Discard) && caps.read_only {
        return Err(read_only());
    }
    check_range(caps, req.offset, req.len)?;
    if owned && (req.len == 0 || !matches!(req.op, BlockOp::Read | BlockOp::Write { .. })) {
        return Err(VmmError::Storage(
            "expected a nonempty owned read or write".into(),
        ));
    }
    match req.op {
        BlockOp::Flush => {
            if req.offset != 0 || req.len != 0 || !req.segments.is_empty() {
                return Err(VmmError::Storage("invalid flush".into()));
            }
            return if caps.supports_flush {
                Ok(())
            } else {
                Err(VmmError::Unsupported("flush"))
            };
        }
        BlockOp::Discard => {
            if !caps.supports_trim {
                return Err(VmmError::Unsupported("discard"));
            }
            if req.len == 0 || !req.segments.is_empty() {
                return Err(VmmError::Storage("invalid discard".into()));
            }
            return Ok(());
        }
        BlockOp::Write { fua: true } if !caps.supports_flush => {
            return Err(VmmError::Unsupported("FUA"));
        }
        _ => {}
    }
    if owned {
        return Ok(());
    }
    let mut total = 0usize;
    for seg in &req.segments {
        if seg.len == 0 || seg.host_ptr == 0 || seg.host_ptr.checked_add(seg.len).is_none() {
            return Err(VmmError::Storage("invalid block segment".into()));
        }
        total = total
            .checked_add(seg.len)
            .ok_or_else(|| VmmError::Storage("segment length overflow".into()))?;
    }
    if total == 0 || total as u64 != req.len {
        return Err(VmmError::Storage("invalid scatter/gather length".into()));
    }
    Ok(())
}

pub(super) struct Owned {
    pub(super) bytes: Vec<u8>,
    pub(super) return_to: mpsc::SyncSender<Vec<u8>>,
}

pub(super) struct Accepted {
    pub(super) req: BlockRequest,
    pub(super) owned: Option<Owned>,
}

impl Accepted {
    pub(super) fn execute(
        &mut self,
        backend: &dyn BlockBackend,
        scratch: &mut [u8; CHUNK],
    ) -> Result<usize, VmmError> {
        let req = &self.req;
        match req.op {
            BlockOp::Flush => return backend.flush().map(|()| 0),
            BlockOp::Discard => {
                return backend
                    .discard(req.offset, req.len)
                    .map(|()| req.len as usize);
            }
            _ => {}
        }
        if let Some(owned) = &mut self.owned {
            if req.op == BlockOp::Read {
                backend.read_at(req.offset, &mut owned.bytes)?;
            } else {
                backend.write_at(req.offset, &owned.bytes)?;
            }
        } else {
            self.transfer_guest(backend, scratch)?;
        }
        if req.op == (BlockOp::Write { fua: true }) {
            backend.flush()?;
        }
        Ok(req.len as usize)
    }

    // Pinned guest RAM may race vCPU access. Never create Rust slices into it.
    fn transfer_guest(
        &self,
        backend: &dyn BlockBackend,
        scratch: &mut [u8; CHUNK],
    ) -> Result<(), VmmError> {
        let req = &self.req;
        let mut done = 0;
        let mut cursor = GuestCursor::default();
        while done < req.len {
            let count = (req.len - done).min(CHUNK as u64) as usize;
            let chunk = &mut scratch[..count];
            if req.op == BlockOp::Read {
                backend.read_at(req.offset + done, chunk)?;
            }
            cursor.copy(req, chunk);
            if matches!(req.op, BlockOp::Write { .. }) {
                backend.write_at(req.offset + done, chunk)?;
            }
            done += count as u64;
        }
        Ok(())
    }
}

#[derive(Default)]
pub(super) struct GuestCursor {
    index: usize,
    within: usize,
}

impl GuestCursor {
    #[allow(unsafe_code)]
    pub(super) fn copy(&mut self, req: &BlockRequest, chunk: &mut [u8]) {
        let count = chunk.len();
        let mut pos = 0;
        while pos < count {
            let seg = req.segments[self.index];
            let n = (count - pos).min(seg.len - self.within);
            let addr = seg.host_ptr + self.within;
            let part = &mut chunk[pos..pos + n];
            if req.op == BlockOp::Read {
                // SAFETY: validated subrange is pinned writable through publication.
                unsafe { guest_write_bytes(addr as *mut u8, part) };
            } else {
                // SAFETY: pinned readable subrange and worker-private destination.
                unsafe { guest_read_bytes(addr as *const u8, part) };
            }
            pos += n;
            self.within += n;
            if self.within == seg.len {
                self.index += 1;
                self.within = 0;
            }
        }
    }
}
