use super::{
    Result,
    controller::{Engine, XhciController},
    fault,
    ring::Trb,
};
#[derive(Clone, Copy)]
pub(in crate::usb) struct Posted {
    pub target: u8,
    pub trb: Trb,
}
pub(in crate::usb) const MAX_BACKLOG: usize = 512;
use fyrun_types::MsiMessage;

pub(in crate::usb) const MAX_SEGMENTS: usize = 16;

#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub(in crate::usb) struct Segment {
    pub base: u64,
    pub count: u32,
}
impl Segment {
    fn end(self) -> u64 {
        self.base + u64::from(self.count) * 16
    }
    fn contains(self, addr: u64) -> bool {
        (self.base..self.end()).contains(&addr)
    }
}

// Keep the cache out of Registers: visible MMIO snapshots are copied on every
// work item. Only the engine owner needs the non-current ERST entries.
#[derive(Default)]
pub(in crate::usb) struct EventRing {
    entries: [Segment; MAX_SEGMENTS],
    len: usize,
    pub erdp_low: Option<u32>,
}
impl EventRing {
    pub fn segments(&self) -> &[Segment] {
        &self.entries[..self.len]
    }
    pub fn spans_high_words(&self) -> bool {
        self.segments()
            .iter()
            .any(|s| s.base >> 32 != self.entries[0].base >> 32)
    }
    pub fn push(&mut self, segment: Segment) -> bool {
        let Segment { base, count } = segment;
        let bytes = u64::from(count) * 16;
        if self.len == MAX_SEGMENTS
            || !(16..=4096).contains(&count)
            || base == 0
            || base & 63 != 0
            || base.checked_add(bytes).is_none()
            || (base & 0xffff) + bytes > 65536
            || self
                .segments()
                .iter()
                .any(|s| s.contains(base) || segment.contains(s.base))
        {
            return false;
        }
        self.entries[self.len] = segment;
        self.len += 1;
        true
    }
    pub fn valid_table(&self, table: u64) -> bool {
        table != 0
            && table.checked_add(self.len as u64 * 16).is_some_and(|end| {
                self.segments()
                    .iter()
                    .all(|s| s.end() <= table || s.base >= end)
            })
    }
    fn prepare(&mut self, hc: &XhciController, intr: &mut Interrupter) -> Result<()> {
        let size = intr.size as usize;
        if !(1..=MAX_SEGMENTS).contains(&size) || intr.table == 0 {
            return Err(fault("invalid ERST"));
        }
        if self.len < size {
            let old = self.len;
            let result = self.extend(hc, intr.table, size);
            if result.is_err() {
                self.len = old;
                return result;
            }
            if old == 0 {
                intr.select(self.entries[0]);
            }
        }
        // On a live shrink, retain the tail until both pointers leave it.
        if self.len > size
            && self.erdp_low.is_none()
            && !self.segments()[size..]
                .iter()
                .any(|s| s.base == intr.base || s.contains(intr.erdp & !15))
        {
            self.len = size;
        }
        Ok(())
    }
    fn extend(&mut self, hc: &XhciController, table: u64, size: usize) -> Result<()> {
        table
            .checked_add(size as u64 * 16)
            .ok_or_else(|| fault("ERST overflow"))?;
        for n in self.len..size {
            let t = hc.trb(table + n as u64 * 16)?;
            if t.flags != 0
                || !self.push(Segment {
                    base: t.ptr,
                    count: t.status,
                })
            {
                return Err(fault("invalid event segment"));
            }
        }
        if !self.valid_table(table) {
            return Err(fault("event segment overlaps ERST"));
        }
        Ok(())
    }
}

#[derive(Clone, Copy)]
pub(in crate::usb) struct Interrupter {
    pub iman: u32,
    pub imod: u32,
    pub size: u32,
    pub table: u64,
    pub erdp: u64,
    pub base: u64,
    pub count: u32,
    pub index: u32,
    pub cycle: bool,
    pub pending: bool,
    pub vector: [u32; 4],
}
impl Default for Interrupter {
    fn default() -> Self {
        Self {
            iman: 0,
            imod: 0,
            size: 0,
            table: 0,
            erdp: 0,
            base: 0,
            count: 0,
            index: 0,
            cycle: true,
            pending: false,
            vector: [0, 0, 0, 1],
        }
    }
}
impl Interrupter {
    pub fn write_dequeue_low(&mut self, value: u32) {
        let busy = self.erdp as u32 & 8 & !value;
        self.erdp = (self.erdp & !0xffff_ffff) | u64::from((value & !8) | busy);
        if value & 8 != 0 && self.count != 0 {
            self.pending = (self.erdp & !15) != self.enqueue();
        }
    }
    pub fn reset_ring(&mut self) {
        self.count = 0;
        self.base = 0;
        self.index = 0;
        self.cycle = true;
        self.pending = false;
    }
    pub fn update(&mut self) -> bool {
        if !self.pending || self.erdp & 8 != 0 || self.imod >> 16 != 0 {
            return false;
        }
        self.pending = false;
        self.erdp |= 8;
        self.iman |= 1;
        self.imod |= self.imod << 16;
        true
    }
    pub fn current(&self) -> Segment {
        Segment {
            base: self.base,
            count: self.count,
        }
    }
    fn select(&mut self, segment: Segment) {
        self.base = segment.base;
        self.count = segment.count;
        self.index = 0;
    }
    pub fn enqueue(&self) -> u64 {
        self.base + u64::from(self.index) * 16
    }
    fn advance(&mut self, ring: &EventRing) -> Result<()> {
        self.index += 1;
        if self.index == self.count {
            let n = ring
                .segments()
                .iter()
                .position(|s| s.base == self.base)
                .ok_or_else(|| fault("missing current segment"))?
                + 1;
            let wrap = n >= self.size as usize;
            self.select(ring.entries[if wrap { 0 } else { n }]);
            self.cycle ^= wrap;
        }
        Ok(())
    }
    fn space(&mut self, hc: &XhciController, ring: &mut EventRing) -> Result<u32> {
        ring.prepare(hc, self)?;
        let mut consumer = self.erdp & !15;
        let n = ring
            .segments()
            .iter()
            .position(|s| s.contains(consumer))
            .ok_or_else(|| fault("ERDP outside event ring"))?;
        if n >= self.size as usize && self.base != ring.entries[n].base {
            // The producer wrapped while software is draining a removed tail.
            consumer = ring.entries[0].base;
        }
        // Reserve a gap and one cc=21 slot across the entire ring, even
        // when either position is the first entry in a different segment.
        let mut next = *self;
        for free in 0..2 {
            next.advance(ring)?;
            if next.enqueue() == consumer {
                return Ok(free);
            }
        }
        Ok(2)
    }
    fn publish(&mut self, hc: &XhciController, ring: &EventRing, t: Trb) -> Result<()> {
        let addr = self.enqueue();
        let mut payload = [0; 12];
        payload[..8].copy_from_slice(&t.ptr.to_le_bytes());
        payload[8..].copy_from_slice(&t.status.to_le_bytes());
        hc.dma_write(addr, &payload)?;
        hc.dma_write(addr + 12, &(t.flags | u32::from(self.cycle)).to_le_bytes())?;
        self.advance(ring)?;
        self.pending = true;
        Ok(())
    }
}

impl Engine {
    pub(super) fn target(&self, hc: &XhciController, target: usize) -> usize {
        if hc.conditional_intr_mapping && !self.regs.pci.msix_enabled() {
            0
        } else {
            target
        }
    }
    fn event_fault(&mut self, e: super::VmmError) -> super::VmmError {
        self.regs.sts |= 0x1001;
        self.regs.cmd &= !1;
        self.regs.cr_running = false;
        self.commands_pending = false;
        e
    }
    fn publish(&mut self, hc: &XhciController, target: usize, t: Trb) -> Result<()> {
        let intr = &mut self.regs.intrs[target];
        if let Err(e) = intr.publish(hc, &self.rings[target], t) {
            return Err(self.event_fault(e));
        }
        if intr.update() {
            self.regs.sts |= 8
        }
        Ok(())
    }
    pub(super) fn room(&mut self, hc: &XhciController, target: usize) -> Result<bool> {
        if self.blocked.is_some() {
            return Ok(false);
        }
        if !self.regs.pci.bus_master_enabled() {
            return Err(fault("bus mastering disabled"));
        }
        let intr = self
            .regs
            .intrs
            .get_mut(target)
            .ok_or_else(|| fault("bad interrupter"))?;
        let space = intr
            .space(hc, &mut self.rings[target])
            .map_err(|e| self.event_fault(e))?;
        if space > 1 {
            return Ok(true);
        }
        if space == 1 {
            self.publish(
                hc,
                target,
                Trb {
                    ptr: 0,
                    status: 21 << 24,
                    flags: 37 << 10,
                },
            )?;
        }
        self.blocked = Some(target as u8);
        Ok(false)
    }
    pub(super) fn event(&mut self, hc: &XhciController, target: usize, t: Trb) -> Result<()> {
        let target = self.target(hc, target);
        if self.room(hc, target)? {
            return self.publish(hc, target, t);
        }
        // A full ring can delay port notifications past a PORTSC clear
        // and another change. The unpublished TRB names only the port;
        // the driver will read its current status. Never merge completions.
        if t.kind() == 34
            && self.events.iter().any(|post| {
                usize::from(post.target) == target && post.trb.kind() == 34 && post.trb.ptr == t.ptr
            })
        {
            return Ok(());
        }
        // A single completed TD may post multiple events. Preserve its tail
        // and asynchronous port changes without replaying the USB transaction.
        if self.events.len() >= MAX_BACKLOG {
            self.dump_backlog(target, t);
            return Err(fault("event backlog full"));
        }
        self.events.push_back(Posted {
            target: target as u8,
            trb: t,
        });
        Ok(())
    }
    #[cold]
    fn dump_backlog(&self, target: usize, incoming: Trb) {
        use std::collections::BTreeMap;
        let r = &self.regs;
        let mut counts = BTreeMap::new();
        for post in &self.events {
            let t = post.trb;
            let id = if t.kind() == 34 {
                (t.ptr >> 24) as u8
            } else {
                (t.flags >> 24) as u8
            };
            *counts
                .entry((post.target, t.kind(), id, t.status >> 24))
                .or_insert(0) += 1;
        }
        eprintln!(
            "xHCI backlog (intr,type,port/slot,cc)={counts:?} blocked={:?} incoming={target}/{}/{:#x}/{:#x}/{:#x} USBCMD={:#x} USBSTS={:#x} MF={} MSI-X={:#x} PBA={:#x} INTx={} PORTSC={:x?}",
            self.blocked,
            incoming.kind(),
            incoming.ptr,
            incoming.status,
            incoming.flags,
            r.cmd,
            r.sts,
            r.mf,
            r.pci.msix,
            r.pba,
            r.pci.asserted,
            r.ports.map(|p| p[0]),
        );
        for (n, i) in r.intrs.iter().enumerate() {
            if i.size != 0 || self.blocked == Some(n as u8) {
                eprintln!(
                    "xHCI intr={n} ERDP={:#x} EHB={} IMAN={:#x} IMOD={:#x} enqueue={:#x} segment={:#x}+{}/{} cycle={} pending={} mask={}",
                    i.erdp,
                    i.erdp & 8 != 0,
                    i.iman,
                    i.imod,
                    i.enqueue(),
                    i.base,
                    i.index,
                    i.count,
                    i.cycle,
                    i.pending,
                    i.vector[3] & 1,
                );
            }
        }
    }
    pub(super) fn resume_events(&mut self, hc: &XhciController) -> Result<()> {
        if self.regs.cmd & 1 == 0 || !self.regs.pci.bus_master_enabled() {
            return Ok(());
        }
        self.blocked = None;
        while let Some(post) = self.events.front().copied() {
            let target = self.target(hc, usize::from(post.target));
            if !self.room(hc, target)? {
                return Ok(());
            }
            self.publish(hc, target, post.trb)?;
            self.events.pop_front();
        }
        self.resume_commands(hc)?;
        for p in 0..14 {
            if self.blocked.is_some() {
                break;
            }
            self.retry(hc, p)?;
        }
        Ok(())
    }
    // A doorbell or EHB acknowledgement may be the last work item on
    // machines without a continuous microframe clock. Coalesce within
    // the service pass, then expire IMODC only for unblocked pending rings.
    pub(super) fn flush_unclocked(&mut self) {
        for i in &mut self.regs.intrs {
            if i.pending && i.erdp & 8 == 0 {
                i.imod &= 0xffff;
                if i.update() {
                    self.regs.sts |= 8;
                }
            }
        }
    }
    pub(super) fn irqs(&mut self, hc: &XhciController) -> Result<()> {
        let r = &mut self.regs;
        let enabled = r.cmd & 4 != 0;
        let high = !r.pci.msix_enabled()
            && r.pci.command & 0x400 == 0
            && enabled
            && r.intrs[0].iman & 3 == 3;
        if r.pci.asserted != high {
            hc.irq.set_gsi_level(hc.gsi, high)?;
            r.pci.asserted = high;
        }
        if r.pci.msix_enabled() {
            for (i, intr) in r.intrs.iter_mut().enumerate() {
                if enabled && intr.iman & 3 == 3 {
                    r.pba |= 1 << i
                }
                if r.pba & (1 << i) != 0 && r.pci.msix & 0x4000 == 0 && intr.vector[3] & 1 == 0 {
                    hc.check_reset()?;
                    let [lo, hi, data, _] = intr.vector;
                    hc.irq.signal_msi(MsiMessage {
                        address: (u64::from(hi) << 32) | u64::from(lo),
                        data,
                    })?;
                    intr.iman &= !1;
                    r.pba &= !(1 << i);
                }
            }
        }
        Ok(())
    }
}
