//! GPU-specific v1 identity and portable software state. No worker tokens or host pointers.
use super::*;
use crate::virtio::transport::vmstate::{Decoder, invalid, io};
use gpu_2d::{BUDGET, RESOURCES, Resource};
use proto::MAX_ENTRIES;
use std::io::Read;

pub(in crate::virtio) const LIMIT: usize = 2 * BUDGET + (1 << 20);
fn put(out: &mut Vec<u8>, fields: &[u32]) {
    out.extend(fields.iter().flat_map(|v| v.to_le_bytes()));
}
impl Info {
    pub(in crate::virtio) fn identity(&self, out: &mut Vec<u8>) {
        let c = self.display;
        put(out, &[c.width, c.height, c.scanouts, self.caps.num_capsets]);
        for i in &self.capsets {
            put(out, &[i.id, i.max_version, i.max_size]);
        }
    }
}
impl Soft2dBackend {
    pub(super) fn encode(&self) -> Result<Vec<u8>> {
        let mut out = b"2D01".to_vec();
        put(&mut out, &[self.resources.len() as u32]);
        for (&id, r) in &self.resources {
            put(
                &mut out,
                &[id, r.format, r.width, r.height, r.backing.len() as u32],
            );
            for (addr, pin) in &r.backing {
                out.extend(addr.to_le_bytes());
                out.extend((pin.len() as u32).to_le_bytes());
            }
            out.push(r.uuid.is_some() as u8);
            if let Some(uuid) = r.uuid {
                out.extend(uuid);
            }
            out.extend(&r.pixels);
        }
        for (i, &(id, r)) in self.scanouts.iter().enumerate() {
            let frame = self.frames.snapshot(i as u32)?;
            let c = frame.cursor;
            put(
                &mut out,
                &[
                    id, r.x, r.y, r.width, r.height, c.x, c.y, c.resource, c.hot_x, c.hot_y,
                ],
            );
            out.extend(frame.frame_count.to_le_bytes());
            out.push(frame.active as u8);
            out.extend(frame.rgba.as_slice());
        }
        Ok(out)
    }
    pub(super) fn restore(&mut self, bytes: &[u8], mem: &dyn GuestMemory) -> Result<()> {
        let mut d = Decoder(bytes.strip_prefix(b"2D01").ok_or_else(invalid)?);
        let count = d.dword()? as usize;
        if count > RESOURCES {
            return Err(invalid());
        }
        let mut next = Self::new(self.config, self.frames.clone())?;
        let mut remaining = BUDGET;
        let mut entries = MAX_ENTRIES;
        let mut last = 0;
        for _ in 0..count {
            let id = d.dword()?;
            if id <= last {
                return Err(invalid());
            }
            last = id;
            let mut r = Resource::create(d.dword()?, d.dword()?, d.dword()?, remaining)
                .map_err(|_| invalid())?;
            remaining -= r.pixels.len();
            let n = d.dword()? as usize;
            entries = entries.checked_sub(n).ok_or_else(invalid)?;
            if n != 0 {
                let mut backing = Vec::with_capacity(n);
                for _ in 0..n {
                    backing.push((d.qword()?, d.dword()?));
                }
                r.attach(backing, mem).map_err(|_| invalid())?;
            }
            if d.boolean()? {
                let uuid = d.take::<16>()?;
                if uuid[6] >> 4 != 4 || uuid[8] >> 6 != 2 {
                    return Err(invalid());
                }
                r.uuid = Some(uuid);
            }
            d.0.read_exact(&mut r.pixels).map_err(io)?;
            next.resources.insert(id, r);
        }
        let mut frames = Vec::new();
        let mut available = BUDGET;
        for i in 0..self.config.scanouts as usize {
            let id = d.dword()?;
            let r = GpuRect {
                x: d.dword()?,
                y: d.dword()?,
                width: d.dword()?,
                height: d.dword()?,
            };
            if id == 0 {
                if r != GpuRect::default() {
                    return Err(invalid());
                }
            } else {
                next.resources
                    .get(&id)
                    .ok_or_else(invalid)?
                    .validate(r)
                    .map_err(|_| invalid())?;
                available = available.checked_sub(r.bytes()).ok_or_else(invalid)?;
            }
            next.scanouts[i] = (id, r);
            let cursor = GpuCursor {
                x: d.dword()?,
                y: d.dword()?,
                resource: d.dword()?,
                hot_x: d.dword()?,
                hot_y: d.dword()?,
            };
            next.validate_cursor(cursor).map_err(|_| invalid())?;
            let mut frame = GpuDisplay {
                cursor,
                frame_count: d.qword()?,
                active: d.boolean()?,
                ..GpuDisplay::default()
            };
            if frame.active {
                if id == 0 {
                    return Err(invalid());
                }
                frame.width = r.width;
                frame.height = r.height;
                let (rgba, tail) = d.0.split_at_checked(r.bytes()).ok_or_else(invalid)?;
                frame.rgba = Arc::new(rgba.to_vec());
                d.0 = tail;
            }
            frames.push(frame);
        }
        if !d.0.is_empty() {
            return Err(invalid());
        }
        // All fallible decoding, pinning and validation precedes the live swap.
        self.frames.replace(frames)?;
        *self = next;
        Ok(())
    }
}
