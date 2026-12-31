use super::{
    Result, XhciController,
    context::Endpoint,
    controller::Engine,
    fault,
    ring::*,
    td::{IOC, ISP, Stage, Td},
};
struct Pipe {
    slot: u8,
    dci: u8,
}
impl Pipe {
    fn event(
        &self,
        s: &mut Engine,
        hc: &XhciController,
        stage: Stage,
        code: u8,
        len: usize,
    ) -> Result<()> {
        let mut flags = (32 << 10) | (u32::from(self.dci) << 16) | (u32::from(self.slot) << 24);
        let ptr = if stage.trb.kind() == 7 {
            flags |= 4;
            stage.trb.ptr
        } else {
            stage.addr
        };
        let status = (u32::from(code) << 24) | (len as u32 & 0xffffff);
        s.event(hc, stage.trb.target(), Trb { ptr, status, flags })
    }
    fn complete(
        &self,
        s: &mut Engine,
        hc: &XhciController,
        td: &Td,
        mut left: usize,
    ) -> Result<()> {
        let mut short = false;
        let mut reported = false;
        let mut reported_residue = None;
        let mut edtla = 0;
        for &stage in &td.stages {
            let t = stage.trb;
            let mut post = t.flags & IOC != 0;
            let mut length = 0;
            if stage.is_buffer() {
                let chunk = left.min(t.len());
                left -= chunk;
                edtla += chunk;
                // Later IOC events repeat the TD completion residue (xHCI 4.10.1.1.2).
                length = reported_residue.unwrap_or(t.len() - chunk);
                if length != 0 && !short {
                    short = true;
                    post |= t.flags & ISP != 0;
                }
            } else if t.kind() == 7 {
                // Event Data substitutes the guest cookie and the accumulated
                // actual length since the previous posted Event Data event.
                post &= !reported;
                length = edtla;
            } else if t.kind() == 4 {
                short = false;
                reported = false;
                reported_residue = None;
            }
            if post {
                self.event(s, hc, stage, if short { 13 } else { SUCCESS }, length)?;
                if t.kind() == 7 {
                    edtla = 0;
                } else if short {
                    reported_residue = Some(length);
                }
                reported |= short;
            }
        }
        Ok(())
    }
    fn sync(&self, s: &mut Engine, hc: &XhciController, ep: Endpoint) -> Result<()> {
        let slot = s.slots[self.slot as usize - 1]
            .as_mut()
            .ok_or_else(|| fault("missing slot"))?;
        slot.eps[self.dci as usize] = ep;
        slot.save_ep(hc, self.dci as usize)
            .map_err(|_| fault("endpoint DMA failed"))
    }
}
impl Engine {
    pub(super) fn transfer(&mut self, hc: &XhciController, id: u8, dci: u8) -> Result<()> {
        // The engine is exclusively owned. Return scratch on every exit,
        // including faults and NAKs, before processing queued work.
        let mut td = std::mem::take(&mut self.td);
        let result = self.run_endpoint(hc, id, dci, &mut td);
        self.td = td;
        result
    }
    fn run_endpoint(&mut self, hc: &XhciController, id: u8, dci: u8, td: &mut Td) -> Result<()> {
        let slot = self.slots[id as usize - 1]
            .as_ref()
            .ok_or_else(|| fault("slot disabled"))?;
        let port = slot.port;
        let disconnected = slot.disconnected;
        let mut ep = slot.eps[dci as usize];
        let pipe = Pipe { slot: id, dci };
        if !matches!(ep.state(), 1 | 3) {
            return Err(fault("endpoint disabled or halted"));
        }
        if ep.state() == 3 {
            ep.set_state(1)
        }
        let iso = matches!(ep.kind(), 1 | 5);
        for _ in 0..BUDGET {
            if self.blocked.is_some() {
                break;
            }
            let nak_target = ep.nak_target;
            ep.set_state(1);
            let mut cursor = ep.cursor();
            let mut stage = Stage {
                addr: cursor & !15,
                ..Stage::default()
            };
            let result = match td.parse(hc, &mut cursor, ep, &mut stage) {
                Ok(false) => return pipe.sync(self, hc, ep),
                Ok(true) => {
                    if let Some(first) = td.stages.iter().find(|s| s.trb.flags & IOC != 0)
                        && !self.room(hc, self.target(hc, first.trb.target()))?
                    {
                        ep.nak_target = nak_target;
                        break;
                    }
                    if disconnected {
                        Err(4)
                    } else {
                        self.backend(port)
                            .and_then(|dev| td.submit(hc, dev, dci, ep, &mut stage))
                    }
                }
                Err(cc) => Err(cc),
            };
            match result {
                Ok(None) => {
                    let first = td.stages[0];
                    ep.point(first.addr | u64::from(first.trb.flags & 1));
                    ep.nak_target = Some(first.trb.target() as u8);
                    break;
                }
                Ok(Some(actual)) => {
                    ep.point(cursor);
                    pipe.sync(self, hc, ep)?;
                    pipe.complete(self, hc, td, actual)?;
                }
                Err(cc) => {
                    let progressed = cursor != ep.cursor();
                    if iso {
                        ep.point(cursor)
                    } else {
                        ep.set_state(2)
                    }
                    pipe.sync(self, hc, ep)?;
                    pipe.event(self, hc, stage, cc, stage.trb.len())?;
                    if !iso || !progressed {
                        return Ok(());
                    }
                }
            }
        }
        ep.waiting = true;
        pipe.sync(self, hc, ep)
    }
}
