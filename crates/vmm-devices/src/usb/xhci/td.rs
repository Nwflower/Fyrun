//! Parse an entire TD (or control transfer) before submitting any part of it.
use super::{
    UsbDeviceBackend, UsbError, XhciController, backend::address, context::Endpoint, ring::*,
};
pub(super) const IOC: u32 = 1 << 5;
pub(super) const ISP: u32 = 1 << 2;
const CH: u32 = 1 << 4;
const IDT: u32 = 1 << 6;
const DIR: u32 = 1 << 16;
const MAX_BYTES: usize = 1024 * 1024;

#[derive(Clone, Copy, Default)]
pub(in crate::usb) struct Stage {
    pub addr: u64,
    pub trb: Trb,
}
impl Stage {
    fn next(hc: &XhciController, cursor: &mut u64) -> Completion<Option<Self>> {
        let Some((addr, trb)) = hc.fetch(cursor)? else {
            return Ok(None);
        };
        if trb.target() >= 16 {
            return Err(TRB_ERROR);
        }
        Ok(Some(Self { addr, trb }))
    }
    fn check_buffer(self, input: bool) -> Completion<()> {
        let t = self.trb;
        if t.len() > 65536 {
            return Err(TRB_ERROR);
        }
        if t.flags & IDT != 0 {
            if input || t.len() > 8 {
                return Err(TRB_ERROR);
            }
        } else if (t.ptr & 0xffff) + t.len() as u64 > 65536
            || t.ptr.checked_add(t.len() as u64).is_none()
        {
            return Err(BUFFER);
        }
        Ok(())
    }
    pub fn is_buffer(&self) -> bool {
        matches!(self.trb.kind(), 1 | 3 | 5)
    }
}
#[derive(Default)]
pub(in crate::usb) struct Td {
    bytes: Box<[u8]>,
    pub stages: Vec<Stage>,
    input: bool,
    len: usize,
}
impl Td {
    pub fn new() -> Self {
        Self {
            bytes: vec![0; MAX_BYTES].into_boxed_slice(),
            stages: Vec::with_capacity(BUDGET),
            ..Self::default()
        }
    }
    pub fn parse(
        &mut self,
        hc: &XhciController,
        cursor: &mut u64,
        ep: Endpoint,
        error: &mut Stage,
    ) -> Completion<bool> {
        let Some(first) = Stage::next(hc, cursor)? else {
            return Ok(false);
        };
        *error = first;
        let t = first.trb;
        self.stages.clear();
        self.stages.push(first);
        self.input = ep.kind() > 4;
        self.len = 0;
        let iso = matches!(ep.kind(), 1 | 5);
        match t.kind() {
            8 => return Ok(true),
            1 if ep.kind() != 4 && !iso => self.buffer(first)?,
            5 if iso => self.buffer(first)?,
            2 if ep.kind() == 4 => {
                if t.flags & IDT == 0 || t.len() != 8 {
                    return Err(TRB_ERROR);
                }
                let setup = t.ptr.to_le_bytes();
                let size = u16::from_le_bytes([setup[6], setup[7]]) as usize;
                self.input = setup[0] & 128 != 0;
                let trt = (t.flags >> 16) & 3;
                if size != 0 {
                    if trt != 2 + u32::from(self.input) {
                        return Err(TRB_ERROR);
                    }
                    let Some(data) = Stage::next(hc, cursor)? else {
                        return Ok(false);
                    };
                    *error = data;
                    if data.trb.kind() != 3 || (data.trb.flags & DIR != 0) != self.input {
                        return Err(TRB_ERROR);
                    }
                    self.buffer(data)?;
                    self.stages.push(data);
                    if !self.chain(hc, cursor, error)? {
                        return Ok(false);
                    }
                    if self.len != size {
                        return Err(TRB_ERROR);
                    }
                } else if trt != 0 {
                    return Err(TRB_ERROR);
                }
                let Some(status) = Stage::next(hc, cursor)? else {
                    return Ok(false);
                };
                *error = status;
                let s = status.trb;
                if s.kind() != 4
                    || s.len() != 0
                    || (s.flags & DIR != 0) != (size == 0 || !self.input)
                {
                    return Err(TRB_ERROR);
                }
                if self.stages.len() >= BUDGET {
                    return Err(TRB_ERROR);
                }
                self.stages.push(status);
            }
            _ => return Err(TRB_ERROR),
        }
        self.chain(hc, cursor, error)
    }
    fn buffer(&mut self, stage: Stage) -> Completion<()> {
        stage.check_buffer(self.input)?;
        self.len += stage.trb.len();
        if self.len > MAX_BYTES {
            return Err(TRB_ERROR);
        }
        Ok(())
    }
    fn chain(
        &mut self,
        hc: &XhciController,
        cursor: &mut u64,
        error: &mut Stage,
    ) -> Completion<bool> {
        let status = self.stages.last().is_some_and(|s| s.trb.kind() == 4);
        while self.stages.last().is_some_and(|s| s.trb.flags & CH != 0) {
            if self.stages.len() >= BUDGET {
                return Err(TRB_ERROR);
            }
            let Some(next) = Stage::next(hc, cursor)? else {
                return Ok(false);
            };
            *error = next;
            match next.trb.kind() {
                1 if !status => self.buffer(next)?,
                7 => {}
                _ => return Err(TRB_ERROR),
            }
            self.stages.push(next);
        }
        Ok(true)
    }
    // None means NAK. Keep the complete TD and cycle available for retry.
    pub fn submit(
        &mut self,
        hc: &XhciController,
        dev: &mut dyn UsbDeviceBackend,
        dci: u8,
        ep: Endpoint,
        error: &mut Stage,
    ) -> Completion<Option<usize>> {
        let first = self.stages[0];
        if first.trb.kind() == 8 {
            return Ok(Some(0));
        }
        let bytes = &mut self.bytes[..self.len];
        let mut offset = 0;
        if self.input {
            bytes.fill(0);
        } else {
            for stage in self.stages.iter().filter(|s| s.is_buffer()) {
                *error = *stage;
                let t = stage.trb;
                let slice = &mut bytes[offset..offset + t.len()];
                if t.flags & IDT != 0 {
                    slice.copy_from_slice(&t.ptr.to_le_bytes()[..t.len()]);
                } else if !slice.is_empty() {
                    hc.dma_read(t.ptr, slice).map_err(|_| BUFFER)?;
                }
                offset += slice.len();
            }
        }
        *error = self
            .stages
            .iter()
            .find(|s| s.is_buffer())
            .copied()
            .unwrap_or(first);
        let endpoint = address(dci);
        let result = match ep.kind() {
            4 => dev.control(first.trb.ptr.to_le_bytes(), bytes),
            2 | 6 => dev.bulk(endpoint, bytes),
            3 | 7 => dev.interrupt(endpoint, bytes),
            1 | 5 => dev.isoch(endpoint, bytes),
            _ => return Err(TRB_ERROR),
        };
        let n = match result {
            Ok(n) if n <= bytes.len() => n,
            Ok(_) | Err(UsbError::Babble) => return Err(3),
            Err(UsbError::Nak) if matches!(ep.kind(), 1 | 5) => return Err(23),
            Err(UsbError::Nak) => return Ok(None),
            Err(UsbError::Stall) => return Err(6),
            Err(UsbError::Transaction) => return Err(4),
        };
        if self.input {
            for stage in self.stages.iter().filter(|s| s.is_buffer()) {
                if offset == n {
                    break;
                }
                *error = *stage;
                let end = n.min(offset + stage.trb.len());
                if end > offset {
                    hc.dma_write(stage.trb.ptr, &bytes[offset..end])
                        .map_err(|_| BUFFER)?
                }
                offset = end;
            }
        }
        Ok(Some(n))
    }
}
