use super::{
    ReimsWlan, Result, WlanPciConfig,
    backend::MAX_BACKEND_STATE,
    ring::Ring,
    snapshot::*,
    wire::{REFUSED, RUNNING, STOPPED, Writer},
    wlan::{Channel, Engine, SIDES},
};
use std::io::{Read, Write};
use vmm_contracts::VmStateCodec;

const LIMIT: usize = 384 * 1024;
const MAGIC: [u8; 4] = *b"RWL1";

struct Image {
    pci: WlanPciConfig,
    driver: u32,
    link: bool,
    channels: [Channel; 2],
}
fn encode(
    e: &Engine,
    p: WlanPciConfig,
    driver: u32,
    link: bool,
    channels: &[Channel; 2],
    backend: &[u8],
) -> Vec<u8> {
    let mut w = Writer::default();
    w.put(e.mac);
    w.put([e.caps.is_some() as u8]);
    if let Some(caps) = e.caps {
        w.u32(caps.channels);
        w.put(caps.ht);
        w.put(caps.vht)
    }
    w.u16(p.command);
    w.u32(p.bar);
    w.u16(p.msix);
    for v in p.table {
        w.u32(v)
    }
    w.put([p.pending]);
    w.u32(driver);
    w.put([link as u8]);
    for c in channels {
        w.u64(c.config);
        w.u32(c.status);
        if let Some(rings) = &c.rings {
            for ring in rings {
                w.u64(ring.gpa);
                w.u32(ring.buffers.len() as u32);
                w.u32(ring.size);
                w.u32(ring.next);
                for &gpa in &ring.buffers {
                    w.u64(gpa)
                }
            }
        }
    }
    blob(&mut w, backend);
    wrap(MAGIC, w)
}
impl Image {
    fn decode<'a>(e: &Engine, bytes: &'a [u8]) -> Result<(Self, &'a [u8])> {
        let mut r = parse(bytes, MAGIC, LIMIT)?;
        ensure(r.bytes::<6>()? == e.mac && r.byte()? == e.caps.is_some() as u8)?;
        if let Some(c) = e.caps {
            ensure(r.u32()? == c.channels && r.bytes::<26>()? == c.ht && r.bytes::<12>()? == c.vht)?
        }
        let pci = WlanPciConfig {
            command: r.u16()?,
            bar: r.u32()?,
            msix: r.u16()?,
            table: [r.u32()?, r.u32()?, r.u32()?, r.u32()?],
            pending: r.byte()?,
        };
        ensure(
            pci.command & !0x406 == 0
                && pci.bar & 0x1fff == 0
                && pci.msix & 0x3fff == 0
                && pci.table[3] <= 1
                && pci.pending <= 3,
        )?;
        let driver = r.u32()?;
        let link = r.byte()? != 0;
        let mut channels: [Channel; 2] = Default::default();
        for (i, c) in channels.iter_mut().enumerate() {
            c.config = r.u64()?;
            c.status = r.u32()?;
            c.epoch = e.channels[i].epoch.wrapping_add(1);
            ensure(c.status <= REFUSED && (i == 0 || e.caps.is_some() || c.status == STOPPED))?;
            ensure(c.status != STOPPED || pci.pending & (1 << i) == 0)?;
            if c.status == RUNNING {
                ensure(pci.bus_master_enabled())?;
                let mut rings = Vec::new();
                for j in 0..4 {
                    rings.push(Ring::restore(e.mem.as_ref(), SIDES[i], j, &mut r)?)
                }
                c.rings = Some(rings.try_into().map_err(|_| invalid())?);
            }
        }
        ensure(!link || channels[0].status == RUNNING)?;
        let backend = read_blob(&mut r, MAX_BACKEND_STATE)?;
        r.end()?;
        ensure(encode(e, pci, driver, link, &channels, backend) == bytes)?;
        e.backend.validate_state(backend)?;
        Ok((
            Self {
                pci,
                driver,
                link,
                channels,
            },
            backend,
        ))
    }
}

impl VmStateCodec for ReimsWlan {
    fn device_kind(&self) -> &'static str {
        "reims-wlan"
    }
    fn instance_id(&self) -> String {
        "00:1c.0".into()
    }
    fn state_version(&self) -> u32 {
        1
    }
    fn check_save_ready(&self) -> Result<()> {
        self.run(|e| e.backend.check_save_ready())
    }
    fn quiesce(&self) -> Result<()> {
        self.run(|e| {
            if !e.frozen {
                e.backend.check_save_ready()?;
                e.backend.quiesce()?;
                e.frozen = true
            }
            Ok(())
        })
    }
    fn resume(&self) -> Result<()> {
        self.run(|e| {
            if e.frozen {
                e.backend.resume()?;
                e.frozen = false;
                for c in &mut e.channels {
                    c.schedule()
                }
                e.pci.deliver(e.irq.as_ref())?;
            }
            Ok(())
        })
    }
    fn save_to(&self, out: &mut dyn Write) -> Result<()> {
        let bytes = self.run(|e| {
            ensure(e.frozen)?;
            let backend = backend_bytes(e.backend.as_ref())?;
            Ok(encode(e, e.pci, e.driver, e.link, &e.channels, &backend))
        })?;
        write(out, &bytes)
    }
    fn load_from(&self, version: u32, input: &mut dyn Read) -> Result<()> {
        ensure(version == 1)?;
        let bytes = read(input, LIMIT)?;
        self.run(move |e| {
            ensure(e.frozen)?;
            let (image, backend) = Image::decode(e, &bytes)?;
            e.backend.load_state(backend);
            e.channels = image.channels;
            e.pci = image.pci;
            e.link = image.link;
            e.driver = image.driver;
            Ok(())
        })
    }
}
