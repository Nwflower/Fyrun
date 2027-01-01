//! Fixed-size little-endian v1 section. Guest RAM and disk contents are external.
use super::{
    AERL, COUNT, CompletionQueue, Lifecycle, MAX_ALLOCATION, MAX_IO_QUEUES, MQES, NvmeController,
    NvmeState, Ring, power::Power, regs,
};
use fyrun_types::{BlockCaps, VmStateCodec, VmmError};
use std::io::{Read, Write};

type Result<T> = std::result::Result<T, VmmError>;

fn invalid() -> VmmError {
    VmmError::VmState("invalid NVMe v1 section or lifecycle".into())
}

fn stream(error: std::io::Error) -> VmmError {
    VmmError::VmState(format!("NVMe snapshot: {error}"))
}

fn check(ok: bool) -> Result<()> {
    if ok { Ok(()) } else { Err(invalid()) }
}

fn crc32(bytes: &[u8]) -> u32 {
    let mut crc = u32::MAX;
    for byte in bytes {
        crc ^= u32::from(*byte);
        for _ in 0..8 {
            crc = (crc >> 1) ^ (0xedb8_8320 & 0u32.wrapping_sub(crc & 1));
        }
    }
    !crc
}

const PCI: [(u16, u8); 5] = [(4, 2), (0x10, 4), (0x14, 4), (0x3c, 1), (0x82, 2)];

fn put_ring(out: &mut Vec<u8>, ring: Option<Ring>) {
    if let Some(r) = ring {
        out.extend(r.base.0.to_le_bytes());
        for n in [r.size, r.head, r.tail] {
            out.extend(n.to_le_bytes());
        }
    } else {
        out.extend([0; 14]);
    }
}

impl NvmeState {
    fn encode(&self, caps: BlockCaps) -> Vec<u8> {
        let mut out = Vec::new();
        out.extend(*b"NVM2");
        out.extend(regs::CAP.to_le_bytes());
        out.extend(caps.capacity_bytes.to_le_bytes());
        out.extend(caps.sector_size.to_le_bytes());
        out.extend([
            caps.read_only as u8,
            caps.supports_flush as u8,
            caps.supports_trim as u8,
        ]);
        for (offset, width) in PCI {
            out.extend(self.pci.config_read(offset, width).to_le_bytes());
        }
        for v in self.msix.table {
            for n in v {
                out.extend(n.to_le_bytes());
            }
        }
        for n in [self.msix.pending, self.mask, self.cc, self.csts, self.aqa] {
            out.extend(n.to_le_bytes());
        }
        out.extend(self.asq.to_le_bytes());
        out.extend(self.acq.to_le_bytes());
        for n in self.power.encode(self.features) {
            out.extend(n.to_le_bytes());
        }
        out.extend([
            self.allocated as u8,
            self.cursor as u8,
            self.async_cids.len() as u8,
        ]);
        for i in 0..=usize::from(AERL) {
            out.extend(
                self.async_cids
                    .get(i)
                    .copied()
                    .unwrap_or_default()
                    .to_le_bytes(),
            );
        }
        out.extend(self.logs.error);
        out.extend(self.logs.reads.to_le_bytes());
        out.extend(self.logs.writes.to_le_bytes());
        for q in self.queues {
            put_ring(&mut out, q.sq);
            out.extend(q.target.to_le_bytes());
            put_ring(&mut out, q.cq.map(|cq| cq.ring));
            if let Some(cq) = q.cq {
                out.extend(cq.vector.to_le_bytes());
                out.extend([cq.phase as u8, cq.ien as u8]);
            } else {
                out.extend([0; 4]);
            }
        }
        out.push(self.epoch_io_failed as u8);
        out.extend(crc32(&out).to_le_bytes());
        out
    }

    fn validate(&self, caps: BlockCaps) -> Result<()> {
        check(self.cc & !0x00ff_fff1 == 0 && self.aqa & !0x0fff_0fff == 0)?;
        check(
            matches!(self.csts, 0 | 1 | 2 | 3 | 9 | 11) && (self.cc & 1 == 0) == (self.csts == 0),
        )?;
        let ready = self.csts & regs::RDY != 0;
        if ready {
            let admin = self.admin_queues().map_err(|_| invalid())?;
            let geometry = |r: Ring| (r.base, r.size);
            let q = self.queues[0];
            let cq = q.cq.ok_or_else(invalid)?;
            check(
                cq.ien
                    && cq.vector == 0
                    && q.target == 0
                    && q.sq.map(geometry) == admin.sq.map(geometry)
                    && Some(geometry(cq.ring)) == admin.cq.map(|c| geometry(c.ring)),
            )?;
        } else {
            check(
                !self.allocated
                    && self.async_cids.is_empty()
                    && self.queues[0].sq.is_none()
                    && self.queues[0].cq.is_none(),
            )?;
        }
        check(
            self.cursor < COUNT - 1
                && self.msix.pending >> COUNT == 0
                && (self.msix.pending == 0 || (ready && self.pci.msix_enabled())),
        )?;
        check(self.msix.table.iter().all(|v| v[0] & 3 == 0 && v[3] <= 1))?;
        let f = self.power.encode(self.features);
        check(
            f[1] & 0xf8 == 0
                && f[6] <= u32::from(caps.supports_flush && !caps.read_only)
                && f[8] <= 0xffff
                && f[9..11] == [0, 0]
                && self.valid_idle_timer()
                && (ready || f == Self::new().features),
        )?;
        let nsq = f[7] as u16;
        let ncq = (f[7] >> 16) as u16;
        check(
            nsq < MAX_IO_QUEUES
                && ncq < MAX_IO_QUEUES
                && (self.allocated || f[7] == MAX_ALLOCATION),
        )?;
        for (id, q) in self.queues.iter().enumerate().skip(1) {
            if let Some(cq) = q.cq {
                check(self.allocated && id <= usize::from(ncq) + 1 && cq.vector <= MAX_IO_QUEUES)?;
            }
            if q.sq.is_some() {
                check(
                    self.allocated
                        && id <= usize::from(nsq) + 1
                        && q.target != 0
                        && q.target <= MAX_IO_QUEUES
                        && self.queues[usize::from(q.target)].cq.is_some(),
                )?;
            } else {
                check(q.target == 0)?;
            }
        }
        Ok(())
    }

    fn decode(bytes: &[u8], caps: BlockCaps) -> Result<Self> {
        let (payload, crc) = bytes.split_last_chunk::<4>().ok_or_else(invalid)?;
        check(u32::from_le_bytes(*crc) == crc32(payload))?;
        let mut d = Decoder(payload);
        let mut s = Self::new();
        // Constant header, backend identity, reserved bits and padding are
        // checked by canonical re-encoding after structural validation.
        d.take::<27>()?;
        for (offset, width) in PCI {
            s.pci.config_write(offset, width, d.u32()?);
        }
        for v in &mut s.msix.table {
            for n in v {
                *n = d.u32()?;
            }
        }
        s.msix.pending = d.u32()?;
        s.mask = d.u32()?;
        s.cc = d.u32()?;
        s.csts = d.u32()?;
        s.aqa = d.u32()?;
        s.asq = d.u64()?;
        s.acq = d.u64()?;
        for n in &mut s.features {
            *n = d.u32()?;
        }
        s.power = Power::decode(&mut s.features).ok_or_else(invalid)?;
        let [allocated, cursor, count] = d.take()?;
        s.allocated = allocated != 0;
        s.cursor = usize::from(cursor);
        check(count <= AERL + 1)?;
        for i in 0..=AERL {
            let cid = d.u16()?;
            if i < count {
                check(!s.async_cids.contains(&cid))?;
                s.async_cids.push(cid);
            }
        }
        s.logs.error = d.take()?;
        s.logs.reads = d.u64()?;
        s.logs.writes = d.u64()?;
        for (id, q) in s.queues.iter_mut().enumerate() {
            let limit = if id == 0 { 4095 } else { MQES };
            q.sq = d.ring(limit)?;
            q.target = d.u16()?;
            let ring = d.ring(limit)?;
            let vector = d.u16()?;
            let [phase, ien] = d.take()?;
            q.cq = ring.map(|ring| CompletionQueue {
                ring,
                vector,
                phase: phase != 0,
                ien: ien != 0,
                publishing: false,
            });
        }
        let [failed] = d.take()?;
        check(failed <= 1)?;
        s.epoch_io_failed = failed != 0;
        s.validate(caps)?;
        check(s.encode(caps) == bytes)?;
        s.pci.interrupt_pending = s.intx_pending();
        Ok(s)
    }
}

struct Decoder<'a>(&'a [u8]);

impl Decoder<'_> {
    fn take<const N: usize>(&mut self) -> Result<[u8; N]> {
        let (v, rest) = self.0.split_first_chunk().ok_or_else(invalid)?;
        self.0 = rest;
        Ok(*v)
    }
    fn u16(&mut self) -> Result<u16> {
        Ok(u16::from_le_bytes(self.take()?))
    }
    fn u32(&mut self) -> Result<u32> {
        Ok(u32::from_le_bytes(self.take()?))
    }
    fn u64(&mut self) -> Result<u64> {
        Ok(u64::from_le_bytes(self.take()?))
    }
    fn ring(&mut self, limit: u16) -> Result<Option<Ring>> {
        let base = self.u64()?;
        let size = self.u16()?;
        let head = self.u16()?;
        let tail = self.u16()?;
        if size == 0 {
            return Ok(None);
        }
        let mut ring = Ring::new(base, size - 1, limit).map_err(|_| invalid())?;
        check(head < size && tail < size)?;
        ring.head = head;
        ring.tail = tail;
        Ok(Some(ring))
    }
}

impl VmStateCodec for NvmeController {
    fn device_kind(&self) -> &'static str {
        "nvme"
    }
    fn instance_id(&self) -> String {
        format!("nvme-gsi{}", self.irq_gsi)
    }
    fn state_version(&self) -> u32 {
        2
    }

    fn check_save_ready(&self) -> Result<()> {
        let s = self.state()?;
        check(!matches!(s.lifecycle, Lifecycle::Draining))?;
        if s.shutting_down != 0 || s.csts & regs::SHST_MASK == regs::SHST_OCCURRING {
            return Err(VmmError::VmState("NVMe shutdown in progress".into()));
        }
        Ok(())
    }

    fn quiesce(&self) -> Result<()> {
        let mut s = self.state()?;
        if matches!(s.lifecycle, Lifecycle::Paused) {
            return Ok(());
        }
        s.require_running()?;
        if s.shutting_down != 0 || s.csts & regs::SHST_MASK == regs::SHST_OCCURRING {
            return Err(VmmError::VmState("NVMe shutdown in progress".into()));
        }
        s.lifecycle = Lifecycle::Draining;
        while s.busy != 0 || s.signaling {
            s = self.drained.wait(s).map_err(|_| invalid())?;
        }
        s.power.pause();
        if !self.caps.supports_flush {
            s.lifecycle = Lifecycle::Paused;
            return Ok(());
        }
        drop(s);
        let result = self.block.flush();
        let mut s = self.state()?;
        s.lifecycle = if result.is_ok() {
            Lifecycle::Paused
        } else {
            s.arm_idle_timer();
            Lifecycle::Running
        };
        drop(s);
        if let Err(flush) = result {
            // The manager resumes only devices that quiesced successfully.
            // Completions could have arrived while draining this one.
            return match self.service() {
                Ok(()) => Err(flush),
                Err(restart) => Err(VmmError::VmState(format!(
                    "{flush}, restart failed: {restart}"
                ))),
            };
        }
        Ok(())
    }

    fn resume(&self) -> Result<()> {
        let mut s = self.state()?;
        check(!matches!(s.lifecycle, Lifecycle::Draining))?;
        s.lifecycle = Lifecycle::Running;
        s.arm_idle_timer();
        drop(s);
        self.service()
    }

    fn save_to(&self, w: &mut dyn Write) -> Result<()> {
        let s = self.state()?;
        check(matches!(s.lifecycle, Lifecycle::Paused))?;
        let bytes = s.encode(self.caps);
        drop(s);
        w.write_all(&bytes).map_err(stream)
    }

    fn load_from(&self, version: u32, r: &mut dyn Read) -> Result<()> {
        if version != 2 {
            return Err(VmmError::VmState(format!(
                "unsupported NVMe section v{version}, expected v2 (v1 lacks epoch_io_failed)"
            )));
        }
        check(matches!(self.state()?.lifecycle, Lifecycle::Paused))?;
        let mut bytes = [0; 1077];
        r.read_exact(&mut bytes).map_err(stream)?;
        check(r.read(&mut [0]).map_err(stream)? == 0)?;
        let mut next = NvmeState::decode(&bytes, self.caps)?;
        let mut s = self.state()?;
        check(matches!(s.lifecycle, Lifecycle::Paused))?;
        next.epoch = s.epoch.wrapping_add(1);
        next.lifecycle = Lifecycle::Paused;
        // Reconcile against the actual physical line of this instance on resume.
        next.irq_high = s.irq_high;
        *s = next;
        Ok(())
    }
}
