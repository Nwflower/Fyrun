use super::{Bus, FwCfg, IoPortHandler, Stream, bad_state, handled, lock};
use std::sync::Arc;
use vmm_contracts::{Gpa, GuestMemory, VmmError};

const READ: u32 = 2;
const SKIP: u32 = 4;
const SELECT: u32 = 8;
const WRITE: u32 = 16;

pub struct DmaPorts(pub(super) Arc<FwCfg>);
impl IoPortHandler for DmaPorts {
    fn io_read(&self, offset: u16, data: &mut [u8]) -> Bus {
        let start = usize::from(offset);
        if !matches!(data.len(), 1 | 2 | 4 | 8) || start + data.len() > 8 {
            return Bus::Unmapped;
        }
        data.copy_from_slice(&b"QEMU CFG"[start..start + data.len()]);
        Bus::Handled
    }
    fn io_write(&self, offset: u16, data: &[u8]) -> Bus {
        match (offset, data) {
            (0, &[a, b, c, d]) => {
                handled(self.0.access(|s| s.high = u32::from_be_bytes([a, b, c, d])))
            }
            (4, &[a, b, c, d]) => handled(self.0.transfer(None, u32::from_be_bytes([a, b, c, d]))),
            (0, &[a, b, c, d, e, f, g, h]) => handled(self.0.transfer(
                Some(u32::from_be_bytes([a, b, c, d])),
                u32::from_be_bytes([e, f, g, h]),
            )),
            _ => Bus::Unmapped,
        }
    }
}

impl FwCfg {
    fn transfer(&self, upper: Option<u32>, low: u32) -> Result<(), VmmError> {
        let mut state = lock(&self.state)?;
        if state.paused {
            return Err(bad_state());
        }
        let mut stream = state.stream.take().ok_or_else(bad_state)?;
        drop(state);
        let desc = Gpa((u64::from(upper.unwrap_or(stream.high)) << 32) | u64::from(low));
        stream.high = 0;
        // Transfer failures are reported to firmware through the control word.
        // A failure to publish that word must instead reach the bus as Fault.
        let error = stream.execute(self.memory.as_ref(), desc).is_err();
        let completion = if desc.checked_add(3).is_some() {
            self.memory.write_gpa(desc, &u32::from(error).to_be_bytes())
        } else {
            Err(range_error())
        };
        lock(&self.state)?.stream = Some(stream);
        self.drained.notify_all();
        completion
    }
}
fn range_error() -> VmmError {
    VmmError::Device("fw_cfg DMA bounds violation".into())
}

impl Stream {
    fn execute(&mut self, mem: &dyn GuestMemory, desc: Gpa) -> Result<(), VmmError> {
        desc.checked_add(15).ok_or_else(range_error)?;
        let mut bytes = [0; 16];
        mem.read_gpa(desc, &mut bytes)?;
        let [a, b, c, d, e, f, g, h, i, j, k, l, m, n, o, p] = bytes;
        let control = u32::from_be_bytes([a, b, c, d]);
        let len = u32::from_be_bytes([e, f, g, h]);
        let base = Gpa(u64::from_be_bytes([i, j, k, l, m, n, o, p]));
        if control & SELECT != 0 {
            self.select((control >> 16) as u16);
        }
        let read = control & READ != 0;
        if !read && control & WRITE == 0 {
            if control & SKIP != 0 {
                self.offset = self.offset.saturating_add(len);
            }
            return Ok(());
        }
        if len != 0 {
            base.checked_add(u64::from(len - 1))
                .ok_or_else(range_error)?;
        }
        if !read {
            let end = self.offset.checked_add(len).ok_or_else(range_error)?;
            let item = self.items.get(&self.selector).ok_or_else(range_error)?;
            if !item.writable || end as usize > item.bytes.len() {
                return Err(range_error());
            }
        }
        let mut buf = [0; 4096];
        let mut done = 0;
        while done < len {
            let n = ((len - done) as usize).min(buf.len());
            let address = base.checked_add(u64::from(done)).ok_or_else(range_error)?;
            if read {
                self.peek(&mut buf[..n]);
                mem.write_gpa(address, &buf[..n])?;
            } else {
                mem.read_gpa(address, &mut buf[..n])?;
                let item = self.items.get_mut(&self.selector).ok_or_else(range_error)?;
                let start = self.offset as usize;
                Arc::make_mut(&mut item.bytes)[start..start + n].copy_from_slice(&buf[..n]);
            }
            done += n as u32;
            self.offset = self.offset.saturating_add(n as u32);
        }
        Ok(())
    }
}
