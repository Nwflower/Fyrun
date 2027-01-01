//! Fixed-width little-endian fields, bounded variable tails, and a checksum
//! over the entire device section. Host objects and runtime epochs stay local.
use super::*;
use fyrun_types::VmStateCodec;
use std::io::{Read, Write};
pub(in crate::virtio) use vmstate_decode::Decoder;

pub(in crate::virtio) fn invalid() -> VmmError {
    VmmError::VmState("invalid VirtIO v1 section".into())
}
pub(in crate::virtio) fn io(e: std::io::Error) -> VmmError {
    VmmError::VmState(e.to_string())
}
fn checksum(bytes: &[u8]) -> u32 {
    bytes.iter().fold(2166136261, |acc, b| {
        (acc ^ u32::from(*b)).wrapping_mul(16777619)
    })
}
impl VirtioPci {
    fn identity(&self, legacy_block: bool) -> Vec<u8> {
        let mut out = b"RVIO".to_vec();
        out.extend(self.state_version().to_le_bytes());
        out.push(self.slot() as u8);
        let features = self.offered_features();
        out.extend(
            (if legacy_block {
                features & !blk::MQ
            } else {
                features
            })
            .to_le_bytes(),
        );
        if let Backend::Fs(f) = &self.backend {
            out.extend(f.config);
            out.extend(f.dax.unwrap_or(0).to_le_bytes());
        }
        if let Backend::Console(_, ports) = self.backend {
            out.push(ports);
        }
        if let Backend::Vsock(_, cid) = self.backend {
            out.extend(cid.to_le_bytes());
        }
        if let Backend::Block(_, mut config, id, _) = self.backend {
            if legacy_block {
                config.profile = BlockProfile::Standard;
            }
            out.extend(id);
            out.extend(blk::config(config));
            if let BlockProfile::AppleVmapple { plaintext, .. } = config.profile {
                out.push(plaintext.into());
            }
        }
        if let Backend::Gpu(g) = &self.backend {
            g.identity(&mut out);
        }
        out
    }
    fn encode(&self, s: &State, snapshot: &[u8]) -> Vec<u8> {
        let mut out = self.identity(false);
        let r = &s.regs;
        macro_rules! fields {
            ($($field:expr),+) => {
                $(out.extend(($field).to_le_bytes());)+
            }
        }
        fields!(r.command, r.bar, r.line);
        out.extend(r.window);
        fields!(r.irq.control, r.irq.isr);
        // The old five-vector v1 layout left PBA bit 7 reserved.
        if r.irq.table.len() > msix::MIN_VECTORS {
            out.push(0x80);
            fields!(r.irq.pba);
        } else {
            out.push(r.irq.pba as u8);
        }
        out.extend(r.irq.table.as_flattened());
        fields!(
            r.status,
            r.generation,
            r.device_select,
            r.driver_select,
            r.features,
            r.config_vector,
            r.selected
        );
        for q in &r.queues {
            fields!(
                q.size,
                q.vector,
                q.enabled as u8,
                q.desc,
                q.avail,
                q.used,
                q.cursor,
                q.published
            );
        }
        match self.backend {
            Backend::Console(..) => s.media.console.encode(&mut out),
            Backend::Fs(_) => {
                fields!(
                    r.bar4,
                    s.media.fs.minor,
                    s.media.fs.flags,
                    snapshot.len() as u32
                );
                out.extend(snapshot);
            }
            Backend::Net(..) => {
                let n = &s.media.net;
                out.extend(n.mac);
                out.extend([n.link as u8, n.promisc as u8, n.allmulti as u8]);
                out.push(n.guest_csum_disabled.into());
                // Bit 15 of the bounded filter count carries cursor bit 16.
                fields!(
                    n.tx_offset as u16,
                    n.filters.len() as u16 | ((n.tx_offset >> 16) as u16) << 15
                );
                out.extend(n.filters.as_flattened());
                if let Some(frame) = &n.pending {
                    out.extend(frame)
                }
            }
            Backend::Sound(..) => {
                let pcm = &s.media.pcm;
                out.push(pcm.phase as u8);
                if let Some(p) = pcm.params {
                    fields!(
                        p.buffer,
                        p.period,
                        0u32,
                        p.channels,
                        p.format as u8,
                        p.rate,
                        0u8
                    );
                }
                if let Some(work) = &pcm.progress {
                    fields!(work.head, work.size as u32, work.offset as u32);
                    out.extend(&work.captured);
                }
            }
            Backend::Gpu(_) => {
                fields!(s.media.events);
                out.extend(snapshot);
            }
            Backend::Input(_) => s.media.input.encode(&mut out),
            Backend::Vsock(..) | Backend::Rng(_) | Backend::Block(..) => {}
        }
        out.extend(checksum(&out).to_le_bytes());
        out
    }
    fn decode(&self, bytes: &[u8], count: usize) -> Result<(Regs, Media, Vec<u8>)> {
        let (body, sum) = bytes
            .split_at_checked(bytes.len().checked_sub(4).ok_or_else(invalid)?)
            .ok_or_else(invalid)?;
        if le32(sum) != checksum(body) {
            return Err(invalid());
        }
        // Old Q35 disks used the same five MSI-X rows but only one queue.
        // Match the entire previous identity before defaulting the extra queues.
        let mq = matches!(self.backend, Backend::Block(_, c, ..) if c.profile == BlockProfile::MultiQueue);
        let (payload, saved) = if let Some(rest) =
            body.strip_prefix(self.identity(false).as_slice())
        {
            (rest, count)
        } else if mq {
            (
                body.strip_prefix(self.identity(true).as_slice())
                    .ok_or_else(invalid)?,
                1,
            )
        } else if matches!(self.backend, Backend::Net(..)) {
            return Err(VmmError::VmState(
                    "VirtIO network device configuration mismatch (queue count or feature profile differs)"
                        .into(),
                ));
        } else {
            return Err(invalid());
        };
        let mut d = Decoder(payload);
        let mut r = Regs::new(count);
        r.command = d.word()?;
        r.bar = d.dword()?;
        r.line = d.byte()?;
        r.window = d.take()?;
        r.irq.control = d.word()?;
        r.irq.isr = d.byte()?;
        let vectors = r.irq.table.len();
        let marker = d.byte()?;
        let rows = if marker == 0x80 && vectors > msix::MIN_VECTORS {
            r.irq.pba = d.qword()?;
            vectors
        } else {
            r.irq.pba = marker.into();
            msix::MIN_VECTORS
        };
        for row in &mut r.irq.table[..rows] {
            *row = d.take()?;
            if le32(&row[12..]) > 1 {
                return Err(invalid());
            }
        }
        r.status = d.byte()?;
        r.generation = d.byte()?;
        r.device_select = d.dword()?;
        r.driver_select = d.dword()?;
        r.features = d.qword()?;
        r.config_vector = d.vector(rows)?;
        r.selected = d.word()?;
        if r.command & !0x406 != 0
            || !u64::from(r.bar).is_multiple_of(BAR_SIZE)
            || r.irq.control & !0xc000 != 0
            || r.irq.isr > 3
            || r.irq.pba >= (1 << rows)
            || !pci::valid_status(r.status)
            || (r.status & FEATURES_OK != 0 && !self.valid_features(r.features))
        {
            return Err(invalid());
        }
        if saved != count && r.features & blk::MQ != 0 {
            return Err(invalid());
        }
        for (i, q) in r.queues[..saved].iter_mut().enumerate() {
            *q = d.queue(rows)?;
            if q.size > self.backend.max_size(i)
                || (mq && i != 0 && q.enabled && r.features & blk::MQ == 0)
            {
                return Err(invalid());
            }
        }
        let mut m = Media::default();
        let mut snapshot = vec![];
        match self.backend {
            Backend::Console(_, ports) => m.console = console::Console::decode(&mut d, ports, &r)?,
            Backend::Fs(_) => {
                r.bar4 = d.qword()?;
                let minor = d.dword()?;
                let flags = d.dword()?;
                if self
                    .dax_size()
                    .map_or(r.bar4 != 0, |size| !r.bar4.is_multiple_of(size))
                    || !matches!(minor, 0 | 12..=31)
                    || flags & !fs::flags(minor) != 0
                    || (minor == 0 && flags != 0)
                    || (minor != 0 && r.status & DRIVER_OK == 0)
                {
                    return Err(invalid());
                }
                m.fs = fs::Session { minor, flags };
                let len = d.dword()? as usize;
                snapshot = d.slice(len, fs::STATE_LIMIT)?.to_vec();
            }
            Backend::Net(..) => {
                let n = &mut m.net;
                n.mac = d.take()?;
                n.link = d.boolean()?;
                n.promisc = d.boolean()?;
                n.allmulti = d.boolean()?;
                n.guest_csum_disabled = d.boolean()?;
                let low = d.word()?;
                let count = d.word()?;
                n.tx_offset = u32::from(low) | (u32::from(count >> 15) << 16);
                let dynamic = net::CTRL_GUEST_OFFLOADS | net::GUEST_CSUM;
                if (n.guest_csum_disabled && r.features & dynamic != dynamic)
                    || (n.tx_offset != 0 && (r.features & net::TSO == 0 || !r.queues[1].enabled))
                {
                    return Err(invalid());
                }
                let len = count & 0x7fff;
                if len > 512 || n.tx_offset as usize >= net::MAX_GSO_FRAME {
                    return Err(invalid());
                }
                for _ in 0..len {
                    n.filters.push(d.take()?)
                }
                if !d.0.is_empty() {
                    if !(14..=net::MAX_FRAME).contains(&d.0.len()) || r.features & (1 << 15) == 0 {
                        return Err(invalid());
                    }
                    n.pending = Some(d.0.to_vec());
                    d.0 = &[];
                }
            }
            Backend::Sound(_, dir) => m.pcm = d.pcm(dir, &r)?,
            Backend::Gpu(_) => {
                m.events = d.dword()?;
                if m.events > 1 {
                    return Err(invalid());
                }
                snapshot = d.0.to_vec();
                d.0 = &[];
            }
            Backend::Input(k) => m.input = input::InputState::decode(&mut d, k)?,
            Backend::Vsock(..) | Backend::Rng(_) | Backend::Block(..) => {}
        }
        if !d.0.is_empty() {
            return Err(invalid());
        }
        Ok((r, m, snapshot))
    }
}
impl VmStateCodec for VirtioPci {
    fn device_kind(&self) -> &'static str {
        match self.backend {
            Backend::Console(..) => "virtio-console",
            Backend::Fs(_) => "virtio-fs",
            Backend::Gpu(_) => "virtio-gpu",
            Backend::Input(VirtioInput::Keyboard) => "virtio-keyboard",
            Backend::Input(VirtioInput::Tablet) => "virtio-tablet",
            Backend::Rng(_) => "virtio-rng",
            Backend::Vsock(..) => "virtio-vsock",
            Backend::Net(..) => "virtio-net",
            Backend::Block(..) => "virtio-blk",
            Backend::Sound(_, AudioDirection::Output) => "virtio-sound-out",
            Backend::Sound(_, AudioDirection::Input) => "virtio-sound-in",
        }
    }
    fn instance_id(&self) -> String {
        format!("00:{:02x}.0", self.slot() as u8)
    }
    fn state_version(&self) -> u32 {
        1
    }
    fn check_save_ready(&self) -> Result<()> {
        let s = self.lock()?;
        if s.busy || s.delivering {
            return Err(VmmError::VmState("VirtIO busy, retry quiesce".into()));
        }
        drop(s);
        if let Some(worker) = &self.gpu_worker {
            worker.check()?;
        }
        Ok(())
    }
    fn quiesce(&self) -> Result<()> {
        let mut s = self.lock()?;
        if s.busy || s.delivering {
            return Err(VmmError::VmState("VirtIO busy, retry quiesce".into()));
        }
        if s.paused {
            return Ok(());
        }
        s.paused = true;
        s.busy = true;
        let open = s.media.pcm.open();
        drop(s);
        let result = match &self.backend {
            Backend::Gpu(_) => self.gpu_worker.as_ref().ok_or_else(invalid)?.check(),
            Backend::Sound(b, _) if open => b.close_stream(),
            _ => Ok(()),
        };
        let mut s = self.lock()?;
        s.busy = false;
        s.paused = result.is_ok();
        result
    }
    fn resume(&self) -> Result<()> {
        let mut s = self.lock()?;
        if s.busy {
            return Err(fault("VirtIO busy"));
        }
        if !s.paused {
            return Ok(());
        }
        s.busy = true;
        let format = s.media.pcm.active_format();
        let mac = s.media.net.mac;
        drop(s);
        let result = match &self.backend {
            Backend::Sound(b, _) => match format {
                Some(fmt) => b.open_stream(fmt),
                None => Ok(()),
            },
            Backend::Net(b, ..) => b.set_mac(mac),
            _ => Ok(()),
        };
        let mut s = self.lock()?;
        s.busy = false;
        result?;
        s.paused = false;
        let reset = s.media.vsock_reset;
        if let Some(worker) = &self.gpu_worker {
            worker.wake()?;
        }
        drop(s);
        if reset {
            self.notify(2)?;
        }
        self.deliver()
    }
    fn save_to(&self, w: &mut dyn Write) -> Result<()> {
        let mut s = self.lock()?;
        if s.busy || s.delivering {
            return Err(fault("VirtIO busy"));
        }
        if matches!(self.backend, Backend::Fs(_) | Backend::Console(..)) && !s.paused {
            return Err(invalid());
        }
        let bytes = if let Backend::Fs(f) = &self.backend {
            s.busy = true;
            drop(s);
            let snapshot = f.backend().and_then(|b| b.save());
            let mut s = self.lock()?;
            s.busy = false;
            let snapshot = snapshot?;
            if snapshot.len() > fs::STATE_LIMIT - 4096 {
                return Err(invalid());
            }
            self.encode(&s, &snapshot)
        } else if let Some(worker) = &self.gpu_worker {
            let paused = s.paused;
            s.busy = true;
            s.paused = true;
            drop(s);
            let snapshot = worker.save();
            let mut s = self.lock()?;
            s.paused = paused;
            s.busy = false;
            if !paused {
                worker.wake()?;
            }
            self.encode(&s, &snapshot?)
        } else {
            let bytes = self.encode(&s, &[]);
            drop(s);
            bytes
        };
        w.write_all(&bytes).map_err(io)
    }
    fn load_from(&self, version: u32, reader: &mut dyn Read) -> Result<()> {
        if version != self.state_version() {
            return Err(invalid());
        }
        let mut bytes = vec![];
        // Bound allocations before parsing untrusted section lengths.
        let limit = match self.backend {
            Backend::Console(..) => 1 << 20,
            Backend::Fs(_) => fs::STATE_LIMIT,
            Backend::Gpu(_) => gpu::STATE_LIMIT,
            Backend::Sound(..) => queue::MAX_BYTES + 4096,
            _ => 73728,
        };
        reader
            .take(limit as u64 + 1)
            .read_to_end(&mut bytes)
            .map_err(io)?;
        if bytes.len() > limit {
            return Err(invalid());
        }
        let count = self.lock()?.regs.queues.len();
        let (r, mut m, snapshot) = self.decode(&bytes, count)?;
        drop(bytes);
        let mut s = self.lock()?;
        if !s.paused || s.busy || s.delivering {
            return Err(VmmError::VmState("quiesce before restore".into()));
        }
        if let Some(worker) = &self.gpu_worker {
            s.busy = true;
            drop(s);
            let result = worker.restore(snapshot);
            s = self.lock()?;
            s.busy = false;
            result?;
        } else if let Backend::Fs(f) = &self.backend {
            s.busy = true;
            drop(s);
            let result = f.backend().and_then(|mut b| b.restore(&snapshot));
            s = self.lock()?;
            s.busy = false;
            result?;
        }
        if let Backend::Vsock(b, _) = &self.backend {
            s.busy = true;
            drop(s);
            let result = b.reset();
            s = self.lock()?;
            s.busy = false;
            result?;
            m.vsock_reset = true;
        }
        s.regs = r;
        s.media = m;
        s.pending = 0;
        s.forgets.clear();
        s.epoch = s.epoch.wrapping_add(1);
        Ok(())
    }
}
