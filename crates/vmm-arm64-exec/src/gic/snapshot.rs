//! Deterministic binary serialization for the GICv3 state.
use super::state::{
    CpuIfState, DistState, GicState, ItEntry, LPI_FIRST, LPI_IDBITS, LpiState, MAX_LPI_EXCLUSIVE,
    RedistState, SPI_COUNT, SPI_WORDS,
};
use std::collections::BTreeMap;
use vmm_contracts::VmmError;

pub(super) const SNAPSHOT_VERSION: u32 = 3;
const V2: u32 = 2;
// Optional v3 block before GITS_CTLR. The tag cannot be a valid ITS control value.
const ACTIVE_GROUPS: u32 = u32::from_le_bytes(*b"AGRP");
const MAX_MAP_ENTRIES: usize = 65_536;

pub struct Writer {
    pub buf: Vec<u8>,
}

impl Writer {
    pub fn new() -> Self {
        Self { buf: Vec::new() }
    }
    pub fn u8(&mut self, value: u8) {
        self.buf.push(value);
    }
    pub fn u16(&mut self, value: u16) {
        self.buf.extend_from_slice(&value.to_le_bytes());
    }
    pub fn u32(&mut self, value: u32) {
        self.buf.extend_from_slice(&value.to_le_bytes());
    }
    pub fn u64(&mut self, value: u64) {
        self.buf.extend_from_slice(&value.to_le_bytes());
    }
    pub fn bytes(&mut self, value: &[u8]) {
        self.buf.extend_from_slice(value);
    }
}

pub struct Reader<'a> {
    data: &'a [u8],
    pos: usize,
}

impl<'a> Reader<'a> {
    pub fn new(data: &'a [u8]) -> Self {
        Self { data, pos: 0 }
    }
    fn take(&mut self, len: usize) -> Result<&'a [u8], VmmError> {
        let end = self
            .pos
            .checked_add(len)
            .ok_or_else(|| VmmError::VmState("gic snapshot length overflow".into()))?;
        let slice = self
            .data
            .get(self.pos..end)
            .ok_or_else(|| VmmError::VmState("truncated gic snapshot".into()))?;
        self.pos = end;
        Ok(slice)
    }
    pub fn u8(&mut self) -> Result<u8, VmmError> {
        Ok(self.take(1)?[0])
    }
    pub fn u16(&mut self) -> Result<u16, VmmError> {
        let b = self.take(2)?;
        Ok(u16::from_le_bytes([b[0], b[1]]))
    }
    pub fn u32(&mut self) -> Result<u32, VmmError> {
        let b = self.take(4)?;
        Ok(u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
    }
    pub fn u64(&mut self) -> Result<u64, VmmError> {
        let b = self.take(8)?;
        Ok(u64::from_le_bytes([
            b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7],
        ]))
    }
    pub fn bytes(&mut self, out: &mut [u8]) -> Result<(), VmmError> {
        out.copy_from_slice(self.take(out.len())?);
        Ok(())
    }
    pub fn finished(&self) -> bool {
        self.pos == self.data.len()
    }
}

fn write_bits(w: &mut Writer, bits: &[u64; SPI_WORDS]) {
    for &word in bits {
        w.u64(word);
    }
}

fn read_bits(r: &mut Reader<'_>) -> Result<[u64; SPI_WORDS], VmmError> {
    let mut bits = [0u64; SPI_WORDS];
    for word in &mut bits {
        *word = r.u64()?;
    }
    Ok(bits)
}

fn write_dist(w: &mut Writer, d: &DistState) {
    w.u32(d.ctlr);
    write_bits(w, &d.group);
    write_bits(w, &d.enable);
    write_bits(w, &d.pending);
    write_bits(w, &d.active);
    write_bits(w, &d.line);
    w.bytes(&d.priority);
    w.bytes(&d.edge);
    for &router in &d.router {
        w.u64(router);
    }
}

fn read_dist(r: &mut Reader<'_>) -> Result<DistState, VmmError> {
    let ctlr = r.u32()?;
    if ctlr & !0xf7 != 0 || ctlr & 0x30 != 0x30 {
        return Err(VmmError::VmState("invalid distributor control".into()));
    }
    let group = read_bits(r)?;
    let enable = read_bits(r)?;
    let pending = read_bits(r)?;
    let active = read_bits(r)?;
    let line = read_bits(r)?;
    let mut priority = [0u8; SPI_COUNT];
    r.bytes(&mut priority)?;
    let mut edge = [0u8; SPI_COUNT];
    r.bytes(&mut edge)?;
    let mut router = [0u64; SPI_COUNT];
    for value in &mut router {
        *value = r.u64()?;
    }
    Ok(DistState {
        ctlr,
        group,
        enable,
        pending,
        active,
        active_g0: [0; SPI_WORDS],
        line,
        priority,
        edge,
        router,
    })
}

fn write_redist(w: &mut Writer, d: &RedistState) {
    w.u32(d.ctlr);
    w.u32(d.waker);
    w.u64(d.propbaser);
    w.u64(d.pendbaser);
    w.u32(d.enable);
    w.u32(d.pending);
    w.u32(d.active);
    w.u32(d.group);
    w.u32(d.line);
    w.bytes(&d.priority);
    w.u32(d.config[0]);
    w.u32(d.config[1]);
}

fn read_redist(r: &mut Reader<'_>) -> Result<RedistState, VmmError> {
    let ctlr = r.u32()?;
    let waker = r.u32()?;
    if !matches!(waker, 0 | 6) {
        return Err(VmmError::VmState("invalid GICR_WAKER".into()));
    }
    let propbaser = r.u64()?;
    let pendbaser = r.u64()?;
    let enable = r.u32()?;
    let pending = r.u32()?;
    let active = r.u32()?;
    let group = r.u32()?;
    let line = r.u32()?;
    let mut priority = [0u8; 32];
    r.bytes(&mut priority)?;
    let config = [r.u32()?, r.u32()?];
    Ok(RedistState {
        ctlr,
        waker,
        propbaser,
        pendbaser,
        enable,
        pending,
        active,
        active_g0: 0,
        group,
        line,
        priority,
        config,
    })
}

fn write_cpuif(w: &mut Writer, d: &CpuIfState) {
    w.u8(d.pmr);
    w.u8(d.bpr1);
    w.u64(d.ctlr);
    w.u8(d.igrpen1);
    w.u32(d.ap1r0);
}

fn read_cpuif(r: &mut Reader<'_>) -> Result<CpuIfState, VmmError> {
    Ok(CpuIfState {
        pmr: r.u8()?,
        bpr1: r.u8()?,
        ctlr: r.u64()?,
        igrpen1: r.u8()?,
        ap1r0: r.u32()?,
        ..CpuIfState::default()
    })
}

pub fn serialize(st: &GicState) -> Vec<u8> {
    let mut w = Writer::new();
    // Keep the v2 wire layout for machines without extended CPU interface state.
    let extended = st.dist.active_g0 != [0; SPI_WORDS]
        || st.redist.iter().any(|r| r.active_g0 != 0)
        || st
            .cpuif
            .iter()
            .any(|ci| ci.igrpen0 != 0 || ci.bpr0 != CpuIfState::default().bpr0 || ci.ap0r0 != 0);
    w.u32(if extended { SNAPSHOT_VERSION } else { V2 });
    write_dist(&mut w, &st.dist);
    w.u16(st.redist.len() as u16);
    for redist in &st.redist {
        write_redist(&mut w, redist);
    }
    w.u16(st.cpuif.len() as u16);
    for cpuif in &st.cpuif {
        write_cpuif(&mut w, cpuif);
    }
    if extended {
        for ci in &st.cpuif {
            w.u8(ci.igrpen0);
            w.u8(ci.bpr0);
            w.u32(ci.ap0r0);
        }
    }
    if extended && (st.dist.active != [0; SPI_WORDS] || st.redist.iter().any(|r| r.active != 0)) {
        w.u32(ACTIVE_GROUPS);
        write_bits(&mut w, &st.dist.active_g0);
        for red in &st.redist {
            w.u32(red.active_g0);
        }
    }
    let its = &st.its;
    w.u32(its.ctlr);
    w.u64(its.cbaser);
    w.u64(its.cwriter);
    w.u64(its.creadr);
    for &baser in &its.baser {
        w.u64(baser);
    }
    w.u32(its.devices.len() as u32);
    for (&devid, device) in &its.devices {
        w.u32(devid);
        w.u8(u8::from(device.valid));
        w.u32(device.size);
        w.u64(device.itt_addr);
        w.u32(device.events.len() as u32);
        for (&event_id, ite) in &device.events {
            w.u32(event_id);
            w.u8(u8::from(ite.valid));
            w.u32(ite.intid);
            w.u16(ite.icid);
        }
    }
    w.u32(its.collections.len() as u32);
    for (&icid, collection) in &its.collections {
        w.u16(icid);
        w.u8(u8::from(collection.valid));
        w.u16(collection.rdbase);
    }
    w.u32(st.lpis.len() as u32);
    for (&intid, lpi) in &st.lpis {
        w.u32(intid);
        w.u8(u8::from(lpi.pending));
        w.u8(u8::from(lpi.active));
        w.u16(lpi.target);
        w.u8(lpi.priority);
    }
    w.buf
}

fn count(r: &mut Reader<'_>, max: usize) -> Result<usize, VmmError> {
    let n = r.u32()? as usize;
    if n > max {
        return Err(VmmError::VmState("gic snapshot count exceeds limit".into()));
    }
    Ok(n)
}

pub fn deserialize(data: &[u8], expected_vcpus: usize, version: u32) -> Result<GicState, VmmError> {
    let mut r = Reader::new(data);
    let format = r.u32()?;
    if !(V2..=version).contains(&format) {
        return Err(VmmError::VmState("unsupported gic snapshot version".into()));
    }
    let mut dist = read_dist(&mut r)?;
    let redist_count = usize::from(r.u16()?);
    if redist_count != expected_vcpus || redist_count > 64 {
        return Err(VmmError::VmState("gic snapshot vcpu count mismatch".into()));
    }
    let mut redist = Vec::with_capacity(redist_count);
    for _ in 0..redist_count {
        redist.push(read_redist(&mut r)?);
    }
    let cpuif_count = usize::from(r.u16()?);
    if cpuif_count != expected_vcpus {
        return Err(VmmError::VmState(
            "gic snapshot cpuif count mismatch".into(),
        ));
    }
    let mut cpuif = Vec::with_capacity(cpuif_count);
    for _ in 0..cpuif_count {
        cpuif.push(read_cpuif(&mut r)?);
    }
    for ci in &mut cpuif {
        if format == SNAPSHOT_VERSION {
            ci.igrpen0 = r.u8()?;
            ci.bpr0 = r.u8()?;
            ci.ap0r0 = r.u32()?;
        }
        if ci.igrpen0 > 1
            || ci.igrpen1 > 1
            || !(super::state::MIN_BPR_NS - 1..=7).contains(&ci.bpr0)
            || !(super::state::MIN_BPR_NS..=7).contains(&ci.bpr1)
            || ci.ctlr & !0x43 != 0
            || ci.pmr & 7 != 0
        {
            return Err(VmmError::VmState("invalid GIC CPU interface state".into()));
        }
    }
    let mut ctlr = r.u32()?;
    if format == SNAPSHOT_VERSION {
        if ctlr == ACTIVE_GROUPS {
            dist.active_g0 = read_bits(&mut r)?;
            for red in &mut redist {
                red.active_g0 = r.u32()?;
            }
            if (0..SPI_WORDS).any(|i| dist.active_g0[i] & !dist.active[i] != 0)
                || redist.iter().any(|red| red.active_g0 & !red.active != 0)
            {
                return Err(VmmError::VmState("invalid active Group 0 bitmap".into()));
            }
            ctlr = r.u32()?;
        } else {
            // Earlier v3 images only recorded IGROUPR. v2 only acknowledged G1.
            for i in 0..SPI_WORDS {
                dist.active_g0[i] = dist.active[i] & !dist.group[i];
            }
            for red in &mut redist {
                red.active_g0 = red.active & !red.group;
            }
        }
    }
    if !matches!(
        ctlr,
        super::state::GITS_CTLR_ENABLED | super::state::GITS_CTLR_QUIESCENT
    ) {
        return Err(VmmError::VmState("invalid GITS_CTLR".into()));
    }
    let cbaser = r.u64()?;
    let cwriter = r.u64()?;
    let creadr = r.u64()?;
    let mut baser = [0u64; 8];
    for value in &mut baser {
        *value = r.u64()?;
    }
    let device_count = count(&mut r, MAX_MAP_ENTRIES)?;
    let mut devices = BTreeMap::new();
    for _ in 0..device_count {
        let devid = r.u32()?;
        let valid = r.u8()? != 0;
        let size = r.u32()?;
        if size > LPI_IDBITS {
            return Err(VmmError::VmState(
                "gic snapshot ITS device size exceeds IDbits".into(),
            ));
        }
        let itt_addr = r.u64()?;
        if itt_addr & !0x000F_FFFF_FFFF_FF00 != 0 {
            return Err(VmmError::VmState(
                "gic snapshot ITS ITT address invalid".into(),
            ));
        }
        let event_count = count(&mut r, MAX_MAP_ENTRIES)?;
        let mut device_events = BTreeMap::new();
        for _ in 0..event_count {
            let event_id = r.u32()?;
            if event_id >= (1u32 << (size + 1)) {
                return Err(VmmError::VmState(
                    "gic snapshot ITS event ID out of range".into(),
                ));
            }
            let ite = ItEntry {
                valid: r.u8()? != 0,
                intid: r.u32()?,
                icid: r.u16()?,
            };
            if ite.valid && !(LPI_FIRST..MAX_LPI_EXCLUSIVE).contains(&ite.intid) {
                return Err(VmmError::VmState(
                    "gic snapshot ITS LPI out of range".into(),
                ));
            }
            device_events.insert(event_id, ite);
        }
        if devices
            .insert(
                devid,
                super::state::DeviceEntry {
                    valid,
                    size,
                    itt_addr,
                    events: device_events,
                },
            )
            .is_some()
        {
            return Err(VmmError::VmState(
                "gic snapshot duplicate ITS device".into(),
            ));
        }
    }
    let collection_count = count(&mut r, MAX_MAP_ENTRIES)?;
    let mut collections = BTreeMap::new();
    for _ in 0..collection_count {
        let icid = r.u16()?;
        let valid = r.u8()? != 0;
        let rdbase = r.u16()?;
        if usize::from(rdbase) >= expected_vcpus {
            return Err(VmmError::VmState(
                "gic snapshot ITS collection target out of range".into(),
            ));
        }
        if collections
            .insert(icid, super::state::CollectionEntry { valid, rdbase })
            .is_some()
        {
            return Err(VmmError::VmState(
                "gic snapshot duplicate ITS collection".into(),
            ));
        }
    }
    let lpi_count = count(&mut r, MAX_MAP_ENTRIES)?;
    let mut lpis = BTreeMap::new();
    for _ in 0..lpi_count {
        let intid = r.u32()?;
        if !(LPI_FIRST..MAX_LPI_EXCLUSIVE).contains(&intid) {
            return Err(VmmError::VmState("gic snapshot LPI out of range".into()));
        }
        let pending = r.u8()? != 0;
        let active = r.u8()? != 0;
        let target = r.u16()?;
        let priority = r.u8()?;
        if usize::from(target) >= expected_vcpus {
            return Err(VmmError::VmState(
                "gic snapshot LPI target out of range".into(),
            ));
        }
        if lpis
            .insert(
                intid,
                LpiState {
                    pending,
                    active,
                    target,
                    priority,
                },
            )
            .is_some()
        {
            return Err(VmmError::VmState("gic snapshot duplicate LPI".into()));
        }
    }
    if !r.finished() {
        return Err(VmmError::VmState("trailing bytes in gic snapshot".into()));
    }
    Ok(GicState {
        dist,
        redist,
        cpuif,
        its: super::state::ItsState {
            ctlr,
            cbaser,
            cwriter,
            creadr,
            baser,
            devices,
            collections,
        },
        lpis,
    })
}
