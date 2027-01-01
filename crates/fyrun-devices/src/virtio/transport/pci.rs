use super::*;
use fyrun_types::BusAccessResult::{self, Fault, Handled, Unmapped};
use fyrun_types::MmioHandler;

pub const BAR_SIZE: u64 = 0x8000;
pub const COMMON: u64 = 0;
pub const NOTIFY: u64 = 0x1000;
pub const ISR: u64 = 0x2000;
pub const DEVICE: u64 = 0x3000;
pub const TABLE: u64 = 0x4000;
pub const PBA: u64 = 0x5000;
const DATA: usize = 0xa4;
const APPLE: u16 = 0x106b;

fn put<const N: usize>(b: &mut [u8], i: usize, v: [u8; N]) {
    b[i..i + N].copy_from_slice(&v)
}
fn vector(v: u16, count: usize) -> u16 {
    if (v as usize) < count { v } else { u16::MAX }
}
fn page(value: u64, selector: u32) -> u32 {
    match selector {
        0 => value as u32,
        1 => (value >> 32) as u32,
        _ => 0,
    }
}
fn valid_width(len: usize) -> bool {
    matches!(len, 1 | 2 | 4 | 8)
}
fn access(offset: u64, len: usize) -> bool {
    valid_width(len) && offset.is_multiple_of(len as u64)
}

impl VirtioPci {
    fn header(&self, s: &State) -> [u8; 256] {
        let r = &s.regs;
        let mut b = [0; 256];
        let (id, class): (u16, u16) = match self.backend {
            Backend::Fs(_) => (0x105a, 0x0180),
            Backend::Console(..) => (0x1043, 0x0780),
            Backend::Gpu(_) => (0x1050, 0x0380),
            Backend::Input(_) => (0x1052, 0x0980),
            Backend::Rng(_) => (0x1044, 0x00ff),
            Backend::Vsock(..) => (0x1053, 0x0780),
            Backend::Net(..) => (0x1041, 0x0200),
            Backend::Block(..) => (0x1042, 0x0100),
            Backend::Sound(..) => (0x1059, 0x0401),
        };
        let (vendor, id, subsystem) = if let Backend::Block(_, config, ..) = self.backend
            && let BlockProfile::AppleVmapple { plaintext, .. } = config.profile
        {
            put(&mut b, 0xa8, [9, 0, 14, 9]);
            put(&mut b, 0xac, APPLE.to_le_bytes());
            b[0xae] = u8::from(plaintext);
            (APPLE, 0x1a00, 0x1100)
        } else {
            let sub = match self.backend {
                Backend::Fs(_) | Backend::Console(..) => id - 0x1040,
                Backend::Sound(..) => 0x1100,
                _ => id,
            };
            (0x1af4, id, sub)
        };
        put(&mut b, 0, vendor.to_le_bytes());
        put(&mut b, 2, id.to_le_bytes());
        put(&mut b, 4, r.command.to_le_bytes());
        b[6] = 0x10 | u8::from(r.level()) << 3;
        b[8] = 1;
        put(&mut b, 10, class.to_le_bytes());
        put(&mut b, 16, r.bar.to_le_bytes());
        put(&mut b, 44, vendor.to_le_bytes());
        put(&mut b, 46, subsystem.to_le_bytes());
        b[0x34] = 0x40;
        b[0x3c] = r.line;
        b[0x3d] = 1;
        put(
            &mut b,
            0x40,
            [
                0x11,
                0x50,
                (r.irq.table.len() - 1) as u8,
                (r.irq.control >> 8) as u8,
            ],
        );
        put(&mut b, 0x44, (TABLE as u32).to_le_bytes());
        put(&mut b, 0x48, (PBA as u32).to_le_bytes());
        let device_len = self.device_config(&s.media).len() as u32;
        if let Some(size) = self.dax_size() {
            put(&mut b, 0x20, (r.bar4 | 0xc).to_le_bytes());
            put(&mut b, 0xa8, [9, 0, 24, 8, 4, 0, 0, 0]);
            put(&mut b, 0xb4, (size as u32).to_le_bytes());
            put(&mut b, 0xbc, ((size >> 32) as u32).to_le_bytes());
        }
        let notify_len = 16.max(4 * r.queues.len() as u32);
        let after_isr = if device_len == 0 { 0x94 } else { 0x84 };
        for (i, next, len, kind, offset, size) in [
            (0x50, 0x60, 16, 1, COMMON, 56u32),
            (0x60, 0x74, 20, 2, NOTIFY, notify_len),
            (0x74, after_isr, 16, 3, ISR, 1),
            (0x84, 0x94, 16, 4, DEVICE, device_len),
            (
                0x94,
                if vendor == APPLE || self.dax_size().is_some() {
                    0xa8
                } else {
                    0
                },
                20,
                5,
                0,
                0,
            ),
        ] {
            // Only DEVICE_CFG is optional. PCI_CFG starts with an unprogrammed window.
            if kind == 4 && size == 0 {
                continue;
            }
            put(&mut b, i, [9, next, len, kind]);
            put(&mut b, i + 8, (offset as u32).to_le_bytes());
            put(&mut b, i + 12, size.to_le_bytes());
        }
        b[0x70] = 4;
        put(&mut b, 0x98, r.window);
        b
    }
    pub fn bar0_gpa(&self) -> Result<u64> {
        Ok(self.lock()?.regs.bar.into())
    }
    pub fn config_read(&self, offset: u16, size: u8) -> Result<u32> {
        let (i, n) = (offset as usize, size as usize);
        if !access(offset.into(), n) || n > 4 || i >= 4096 {
            return Err(fault("PCI read width"));
        }
        if i >= 256 {
            return Ok(0);
        }
        let s = self.lock()?;
        let mut out = [0; 4];
        if (DATA..DATA + 4).contains(&i) {
            if le32(&s.regs.window[8..]) == 0 {
                return Ok(0);
            }
            // PCI_CFG describes the transfer width. A narrower PCI read can
            // select a byte or word within the resulting data register.
            let (a, len) = window(&s.regs, DATA, 4)?;
            let start = i - DATA;
            if start >= len {
                return Ok(0);
            }
            drop(s);
            let mut data = [0; 4];
            self.read_bar(a, &mut data[..len], true)?;
            out[..n].copy_from_slice(&data[start..start + n]);
        } else {
            out[..n].copy_from_slice(&self.header(&s)[i..i + n])
        }
        Ok(le32(&out))
    }
    pub fn config_write(&self, offset: u16, size: u8, value: u32) -> Result<()> {
        let (i, n) = (offset as usize, size as usize);
        if !access(offset.into(), n) || n > 4 || i >= 4096 {
            return Err(fault("PCI write width"));
        }
        if i >= 256 {
            return Ok(());
        }
        let mut s = self.lock()?;
        if s.paused {
            return Err(fault("device quiesced"));
        }
        if (DATA..DATA + 4).contains(&i) {
            let (a, len) = window(&s.regs, i, n)?;
            drop(s);
            return self.write_bar(a, &value.to_le_bytes()[..len], true);
        }
        let mut b = self.header(&s);
        b[i..i + n].copy_from_slice(&value.to_le_bytes()[..n]);
        let r = &mut s.regs;
        let running = r.running();
        r.command = le16(&b[4..]) & 0x406;
        r.bar = le32(&b[16..]) & !(BAR_SIZE as u32 - 1);
        if let Some(size) = self.dax_size() {
            r.bar4 = le64(&b[0x20..]) & !(size - 1);
        }
        r.line = b[0x3c];
        r.irq.control = le16(&b[0x42..]) & 0xc000;
        r.window.copy_from_slice(&b[0x98..DATA]);
        let activated = !running
            && r.running()
            && matches!(
                self.backend,
                Backend::Gpu(_)
                    | Backend::Input(_)
                    | Backend::Vsock(..)
                    | Backend::Block(..)
                    | Backend::Rng(_)
            );
        drop(s);
        if activated {
            self.poll()?;
        }
        self.deliver()
    }
    fn common(&self, r: &Regs) -> [u8; 56] {
        let mut b = [0; 56];
        put(&mut b, 0, r.device_select.to_le_bytes());
        put(
            &mut b,
            4,
            page(self.offered_features(), r.device_select).to_le_bytes(),
        );
        put(&mut b, 8, r.driver_select.to_le_bytes());
        put(&mut b, 12, page(r.features, r.driver_select).to_le_bytes());
        put(&mut b, 16, r.config_vector.to_le_bytes());
        put(&mut b, 18, (r.queues.len() as u16).to_le_bytes());
        b[20] = r.status;
        b[21] = r.generation;
        put(&mut b, 22, r.selected.to_le_bytes());
        if let Some(q) = r.queues.get(r.selected as usize) {
            put(&mut b, 24, q.size.to_le_bytes());
            put(&mut b, 26, q.vector.to_le_bytes());
            b[28] = q.enabled.into();
            put(&mut b, 30, r.selected.to_le_bytes());
            put(&mut b, 32, q.desc.to_le_bytes());
            put(&mut b, 40, q.avail.to_le_bytes());
            put(&mut b, 48, q.used.to_le_bytes());
        }
        b
    }
    fn common_write(&self, r: &mut Regs, i: usize, data: &[u8]) -> Result<()> {
        let mut b = self.common(r);
        b[i..i + data.len()].copy_from_slice(data);
        match (i, data.len()) {
            (0, 4) => r.device_select = le32(&b),
            (8, 4) => r.driver_select = le32(data),
            (12, 4) if r.status & FEATURES_OK == 0 && r.driver_select < 2 => {
                let shift = r.driver_select * 32;
                r.features =
                    (r.features & !(0xffff_ffffu64 << shift)) | (u64::from(le32(data)) << shift);
            }
            (16, 2) => r.config_vector = vector(le16(data), r.irq.table.len()),
            (20, 1) => {
                let v = data[0];
                if valid_transition(r.status, v)
                    && (v & FEATURES_OK == 0 || self.valid_features(r.features))
                {
                    r.status = v;
                    if v == 15 && matches!(self.backend, Backend::Net(..)) {
                        net::trace::event(format_args!("DRIVER_OK features={:#x}", r.features));
                    }
                    if v == 15
                        && let Backend::Sound(_, dir) = self.backend
                    {
                        sound::trace(format_args!(
                            "dir={dir:?} DRIVER_OK features={:#x}",
                            r.features
                        ));
                    }
                }
            }
            (22, 2) => r.selected = le16(data),
            _ => {
                if r.selected != 0
                    && matches!(self.backend, Backend::Block(..))
                    && r.features & blk::MQ == 0
                {
                    return Ok(());
                }
                let Some(q) = r.queues.get_mut(r.selected as usize) else {
                    return Ok(());
                };
                match (i, data.len()) {
                    (26, 2) => q.vector = vector(le16(data), r.irq.table.len()),
                    _ if q.enabled => {}
                    (24, 2) => {
                        let n = le16(data);
                        if n.is_power_of_two() && n <= self.backend.max_size(r.selected as usize) {
                            q.size = n
                        }
                    }
                    (28, 2) if le16(data) == 1 => {
                        if !q.valid() {
                            return Err(fault("invalid queue layout"));
                        }
                        q.enabled = true
                    }
                    (32..=52, 4 | 8) => {
                        q.desc = le64(&b[32..]);
                        q.avail = le64(&b[40..]);
                        q.used = le64(&b[48..]);
                    }
                    _ => {}
                }
            }
        }
        Ok(())
    }
    fn read_bar(&self, a: u64, out: &mut [u8], indirect: bool) -> Result<()> {
        let mut s = self.lock()?;
        // The MAC is a packed byte array. A guest may copy it using overlapping
        // loads (e.g. dwords at 0 and 2). Keep register alignment elsewhere.
        let net_config = a & !4095 == DEVICE && matches!(self.backend, Backend::Net(..));
        if s.paused
            || (!indirect && s.regs.command & 2 == 0)
            || !valid_width(out.len())
            || (!net_config && !a.is_multiple_of(out.len() as u64))
            || a >= BAR_SIZE
        {
            return Err(fault("BAR read"));
        }
        let i = a as usize % 4096;
        let end = i + out.len();
        let r = &mut s.regs;
        match a & !4095 {
            COMMON if end <= 56 => out.copy_from_slice(&self.common(r)[i..end]),
            DEVICE if matches!(self.backend, Backend::Rng(_)) => out.fill(0),
            DEVICE => {
                let b = self.device_config(&s.media);
                out.copy_from_slice(b.get(i..end).ok_or_else(|| fault("device config bounds"))?);
                if net_config {
                    net::trace::event(format_args!(
                        "config[{i}..{end}] indirect={indirect} data={out:02x?}"
                    ));
                }
            }
            TABLE if end <= r.irq.table.len() * 16 => {
                out.copy_from_slice(&r.irq.table.as_flattened()[i..end])
            }
            PBA if end <= 8 => out.copy_from_slice(&r.irq.pba.to_le_bytes()[i..end]),
            ISR if end == 1 => {
                out[0] = r.irq.isr;
                r.irq.isr = 0;
                drop(s);
                self.deliver()?
            }
            _ => out.fill(0),
        }
        Ok(())
    }
    fn device_config_write(&self, m: &mut Media, i: usize, data: &[u8]) {
        match self.backend {
            Backend::Gpu(_) => {
                let mut clear = [0; 8];
                if i + data.len() <= 8 {
                    clear[i..i + data.len()].copy_from_slice(data);
                    m.events &= !le32(&clear[4..]);
                }
            }
            Backend::Input(_) => m.input.select(i, data),
            _ => {}
        }
    }
    fn write_bar(&self, a: u64, data: &[u8], indirect: bool) -> Result<()> {
        let mut s = self.lock()?;
        if s.paused
            || s.resetting
            || (!indirect && s.regs.command & 2 == 0)
            || !access(a, data.len())
            || a >= BAR_SIZE
        {
            return Err(fault("BAR write"));
        }
        let i = a as usize % 4096;
        let end = i + data.len();
        let r = &mut s.regs;
        match a & !4095 {
            COMMON if i == 20 && data == [0] => {
                drop(s);
                return self.reset();
            }
            DEVICE => self.device_config_write(&mut s.media, i, data),
            COMMON if end <= 56 => {
                let running = r.running();
                self.common_write(r, i, data)?;
                if i == 20 && r.running() {
                    if !running && self.synchronous() {
                        drop(s);
                        return self.poll();
                    }
                    if matches!(self.backend, Backend::Vsock(..)) {
                        drop(s);
                        return self.notify(2);
                    }
                    if matches!(self.backend, Backend::Input(_)) {
                        drop(s);
                        return self.notify(0);
                    }
                    if let Some(worker) = &self.gpu_worker {
                        worker.wake()?;
                    }
                }
            }
            TABLE if end <= r.irq.table.len() * 16 => {
                r.irq.table.as_flattened_mut()[i..end].copy_from_slice(data);
                let row = &mut r.irq.table[i / 16];
                row[12] &= 1;
                row[13..].fill(0);
            }
            NOTIFY if matches!(data.len(), 2 | 4) && i == 4 * usize::from(le16(data)) => {
                drop(s);
                return self.notify(le16(data));
            }
            _ => {}
        }
        drop(s);
        self.deliver()
    }
}
fn window(r: &Regs, i: usize, n: usize) -> Result<(u64, usize)> {
    let a = le32(&r.window[4..]) as u64;
    let len = le32(&r.window[8..]) as usize;
    if r.window[0] != 0 || i != DATA || len > n || !access(a, len) {
        return Err(fault("invalid PCI_CFG window"));
    }
    Ok((a, len))
}
fn valid_transition(old: u8, new: u8) -> bool {
    if new == old || new == old | FAILED {
        return true;
    }
    if old & (FAILED | NEEDS_RESET) != 0 {
        return false;
    }
    matches!(
        (old, new & !FAILED),
        (0, 1 | 3) | (1, 3) | (3, 11) | (11, 15)
    )
}
pub(super) fn valid_status(v: u8) -> bool {
    v & 0x30 == 0 && matches!(v & 15, 0 | 1 | 3 | 11 | 15)
}
impl MmioHandler for VirtioPci {
    fn mmio_read(&self, a: u64, b: &mut [u8]) -> BusAccessResult {
        if a >= BAR_SIZE || self.lock().is_ok_and(|s| s.regs.command & 2 == 0) {
            return Unmapped;
        }
        match self.read_bar(a, b, false) {
            Ok(()) => Handled,
            Err(_) => Fault,
        }
    }
    fn mmio_write(&self, a: u64, b: &[u8]) -> BusAccessResult {
        if a >= BAR_SIZE || self.lock().is_ok_and(|s| s.regs.command & 2 == 0) {
            return Unmapped;
        }
        match self.write_bar(a, b, false) {
            Ok(()) => Handled,
            Err(_) => Fault,
        }
    }
}
