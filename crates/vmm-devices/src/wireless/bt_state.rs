use super::{
    BtBackend, Result, UsbReimsBt,
    backend::MAX_BACKEND_STATE,
    bt_h4::{ACL, CLOCK_MASK, EVENT, H4, LIMIT, Packet, SCO, length},
    bt_usb::State,
    snapshot::*,
    wire::Writer,
};
use std::{
    io::{Read, Write},
    sync::{Arc, Mutex},
};
use vmm_contracts::VmStateCodec;

const MAGIC: [u8; 4] = *b"RBT1";
const CLOCK_TAG: [u8; 4] = *b"CLK1";
// Two-byte events are the worst case for per-packet metadata.
const MAX_IMAGE: usize = 1536 * 1024;

fn encode(h: &H4, backend: &[u8]) -> Vec<u8> {
    let mut w = Writer::default();
    w.put([h.address, h.config, h.alt, h.discard_sco as u8]);
    w.u64(h.events_queued);
    w.u64(h.events_read);
    for v in [&h.input, &h.acl_out, &h.sco_out] {
        blob(&mut w, v)
    }
    for q in &h.queues {
        w.u32(q.len() as u32);
        for p in q {
            w.u64(p.after);
            w.u32(p.sent as u32);
            blob(&mut w, &p.data)
        }
    }
    blob(&mut w, backend);
    // Keep pre-clock RBT1 images canonical, including nested xHCI snapshots.
    if h.clock != 0 {
        w.put(CLOCK_TAG);
        w.u32(h.clock);
    }
    wrap(MAGIC, w)
}
fn partial(kind: u8, bytes: &[u8]) -> Result<()> {
    ensure(length(kind, bytes).is_none_or(|len| bytes.len() < len))
}
fn decode(bytes: &[u8]) -> Result<(H4, &[u8])> {
    let mut r = parse(bytes, MAGIC, MAX_IMAGE)?;
    let mut h = H4 {
        address: r.byte()?,
        config: r.byte()?,
        alt: r.byte()?,
        discard_sco: r.byte()? != 0,
        events_queued: r.u64()?,
        events_read: r.u64()?,
        input: read_blob(&mut r, 65539)?.to_vec(),
        acl_out: read_blob(&mut r, 65538)?.to_vec(),
        sco_out: read_blob(&mut r, 257)?.to_vec(),
        ..H4::default()
    };
    ensure(h.address <= 127 && h.config <= 1 && h.alt <= 5 && h.events_read <= h.events_queued)?;
    ensure(!h.discard_sco || h.input.first() == Some(&SCO))?;
    if let Some((&kind, data)) = h.input.split_first() {
        ensure((ACL..=EVENT).contains(&kind))?;
        partial(kind, data)?
    }
    partial(ACL, &h.acl_out)?;
    partial(SCO, &h.sco_out)?;
    for (i, q) in h.queues.iter_mut().enumerate() {
        let kind = i as u8 + ACL;
        let count = r.u32()? as usize;
        ensure(count <= LIMIT / 2)?;
        let mut last = 0;
        for j in 0..count {
            let after = r.u64()?;
            let sent = r.u32()? as usize;
            let data = read_blob(&mut r, 65539)?;
            ensure(
                length(kind, data) == Some(data.len())
                    && sent < data.len()
                    && (sent == 0 || j == 0),
            )?;
            ensure(if kind == ACL {
                after >= last && after <= h.events_queued && (sent == 0 || after <= h.events_read)
            } else {
                after == 0
            })?;
            last = after;
            h.held += data.len();
            ensure(h.held + h.input.len() <= LIMIT)?;
            q.push_back(Packet {
                data: data.to_vec(),
                sent,
                after,
            })
        }
    }
    ensure(h.events_queued - h.events_read == h.queues[2].len() as u64)?;
    let backend = read_blob(&mut r, MAX_BACKEND_STATE)?;
    if !r.0.is_empty() {
        ensure(r.bytes::<4>()? == CLOCK_TAG)?;
        h.clock = r.u32()?;
        ensure((1..=CLOCK_MASK).contains(&h.clock) && u64::from(h.clock) <= h.events_queued)?;
    }
    r.end()?;
    ensure(encode(&h, backend) == bytes)?;
    Ok((h, backend))
}
impl UsbReimsBt {
    /// Build a candidate bound to the same adapter. No live state changes until
    /// xHCI has checked every device, endpoint, event and continuation record.
    pub(crate) fn stage(&self, bytes: &[u8]) -> Result<(Self, Vec<u8>)> {
        ensure(self.state.lock().map_err(|_| invalid())?.frozen)?;
        let (h4, backend) = decode(bytes)?;
        self.backend.validate_state(backend)?;
        Ok((
            Self {
                backend: Arc::clone(&self.backend),
                state: Mutex::new(State { h4, frozen: true }),
            },
            backend.to_vec(),
        ))
    }
    pub(crate) fn adapter(&self) -> Arc<dyn BtBackend> {
        self.backend.clone()
    }
}
impl VmStateCodec for UsbReimsBt {
    fn device_kind(&self) -> &'static str {
        "usb-reims-bt"
    }
    fn instance_id(&self) -> String {
        "usb-reims-bt".into()
    }
    fn state_version(&self) -> u32 {
        1
    }
    fn check_save_ready(&self) -> Result<()> {
        self.backend.check_save_ready()
    }
    fn quiesce(&self) -> Result<()> {
        let mut s = self.state.lock().map_err(|_| invalid())?;
        if !s.frozen {
            self.check_save_ready()?;
            self.backend.quiesce()?;
            s.frozen = true
        }
        Ok(())
    }
    fn resume(&self) -> Result<()> {
        let mut s = self.state.lock().map_err(|_| invalid())?;
        if s.frozen {
            self.backend.resume()?;
            s.frozen = false
        }
        Ok(())
    }
    fn save_to(&self, w: &mut dyn Write) -> Result<()> {
        let bytes = {
            let s = self.state.lock().map_err(|_| invalid())?;
            ensure(s.frozen)?;
            encode(&s.h4, &backend_bytes(self.backend.as_ref())?)
        };
        write(w, &bytes)
    }
    fn load_from(&self, version: u32, input: &mut dyn Read) -> Result<()> {
        ensure(version == 1)?;
        let bytes = read(input, MAX_IMAGE)?;
        let (h, backend) = decode(&bytes)?;
        let mut s = self.state.lock().map_err(|_| invalid())?;
        ensure(s.frozen)?;
        self.backend.validate_state(backend)?;
        self.backend.load_state(backend);
        s.h4 = h;
        Ok(())
    }
}
