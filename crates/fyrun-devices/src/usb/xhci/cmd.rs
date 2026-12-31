use super::{
    Result, UsbDeviceBackend, XhciController,
    backend::address,
    context::{Endpoint, Slot, input},
    controller::Engine,
    ring::*,
};

impl Engine {
    pub(super) fn resume_commands(&mut self, hc: &XhciController) -> Result<()> {
        if self.commands_pending
            && self.regs.cmd & 1 != 0
            && self.regs.pci.bus_master_enabled()
            && self.blocked.is_none()
        {
            self.commands(hc)?;
        }
        Ok(())
    }
    pub(super) fn commands(&mut self, hc: &XhciController) -> Result<()> {
        self.regs.cr_running = true;
        self.commands_pending = true;
        for _ in 0..BUDGET {
            if self.blocked.is_some() {
                return Ok(());
            }
            let mut cursor = self.regs.cr;
            let fetched = hc.fetch(&mut cursor);
            let (addr, t) = match fetched {
                Ok(None) => {
                    self.regs.cr = cursor;
                    self.commands_pending = false;
                    return Ok(());
                }
                Ok(Some(pair)) => pair,
                Err(code) => {
                    self.regs.cr_running = false;
                    self.commands_pending = false;
                    self.command_event(hc, self.regs.cr & !15, 0, code)?;
                    return Ok(());
                }
            };
            if !self.room(hc, 0)? {
                return Ok(());
            }
            self.regs.cr = cursor;
            let mut id = (t.flags >> 24) as u8;
            let stopped = if t.kind() == 15 {
                let dci = (t.flags >> 16) & 31;
                self.slots
                    .get(usize::from(id.wrapping_sub(1)))
                    .and_then(Option::as_ref)
                    .and_then(|s| {
                        let ep = s.eps[dci as usize];
                        ep.nak_target.map(|target| {
                            (
                                target,
                                Trb {
                                    ptr: ep.cursor() & !15,
                                    status: 26 << 24,
                                    flags: (32 << 10) | (dci << 16) | (u32::from(id) << 24),
                                },
                            )
                        })
                    })
            } else {
                None
            };
            let code = match self.execute(hc, t, &mut id) {
                Ok(()) => SUCCESS,
                Err(code) => code,
            };
            if code == SUCCESS
                && let Some((target, event)) = stopped
            {
                self.event(hc, usize::from(target), event)?;
            }
            self.command_event(hc, addr, id, code)?;
        }
        Ok(())
    }
    fn command_event(&mut self, hc: &XhciController, ptr: u64, id: u8, cc: u8) -> Result<()> {
        self.event(
            hc,
            0,
            Trb {
                ptr,
                status: u32::from(cc) << 24,
                flags: (u32::from(id) << 24) | (33 << 10),
            },
        )
    }
    fn execute(&mut self, hc: &XhciController, t: Trb, id: &mut u8) -> Completion<()> {
        match t.kind() {
            23 => {
                *id = 0;
                return Ok(());
            }
            9 => {
                *id = 0;
                let i = self.slots[..self.regs.config as usize]
                    .iter()
                    .position(Option::is_none)
                    .ok_or(9)?;
                self.slots[i] = Some(Box::default());
                *id = i as u8 + 1;
                return Ok(());
            }
            10..=17 => {}
            _ => return Err(TRB_ERROR),
        }
        let i = usize::from(id.checked_sub(1).ok_or(11)?);
        let mut slot = self
            .slots
            .get(i)
            .and_then(Option::as_ref)
            .ok_or(11)?
            .clone();
        if t.kind() == 10 {
            if slot.port != 0 && !slot.disconnected {
                self.backend(slot.port)?.cancel(None).map_err(|_| 4)?;
            }
            self.slots[i] = None;
            return Ok(());
        }
        if slot.disconnected {
            return Err(4);
        }
        if t.kind() == 11 {
            self.address_device(hc, t, *id, &mut slot)?;
        } else {
            if slot.port == 0 {
                return Err(CONTEXT_ERROR);
            }
            let dev = self.backend(slot.port)?;
            match t.kind() {
                12 => slot.configure(hc, t, dev)?,
                13 => slot.evaluate(hc, t.ptr)?,
                14..=16 => slot.endpoint_command(t, dev)?,
                17 => {
                    dev.cancel(None).and_then(|()| dev.reset()).map_err(|_| 4)?;
                    slot.eps[2..].fill(Endpoint::default());
                    slot.eps[1].set_state(1);
                    slot.words[0] = (slot.words[0] & 0x07ff_ffff) | (1 << 27);
                    slot.words[3] = 1 << 27;
                }
                _ => return Err(TRB_ERROR),
            }
        }
        slot.save(hc)?;
        self.slots[i] = Some(slot);
        Ok(())
    }
    pub(super) fn backend(&mut self, port: u8) -> Completion<&mut dyn UsbDeviceBackend> {
        self.devices
            .get_mut(usize::from(port.wrapping_sub(1)))
            .and_then(Option::as_mut)
            .map(|d| d.backend())
            .ok_or(4)
    }
    fn address_device(
        &mut self,
        hc: &XhciController,
        t: Trb,
        id: u8,
        s: &mut Slot,
    ) -> Completion<()> {
        let bsr = t.flags & 0x200 != 0;
        if s.state() > 1 || (bsr && s.state() != 0) {
            return Err(CONTEXT_ERROR);
        }
        if self.regs.dcbaa == 0 || input(hc, t.ptr, 0)?[..2] != [0, 3] {
            return Err(TRB_ERROR);
        }
        let mut bytes = [0; 8];
        let entry = self
            .regs
            .dcbaa
            .checked_add(8 * u64::from(id))
            .ok_or(BUFFER)?;
        hc.dma_read(entry, &mut bytes).map_err(|_| BUFFER)?;
        s.output = u64::from_le_bytes(bytes);
        if s.output == 0 || s.output & 63 != 0 || s.output.checked_add(1024).is_none() {
            return Err(TRB_ERROR);
        }
        s.words = input(hc, t.ptr, 1)?;
        let port = (s.words[1] >> 16) as u8;
        if !(1..=14).contains(&port)
            || s.words[0] & 0xfffff != 0
            || s.words[2] >> 22 >= 16
            || (s.port != 0 && port != s.port)
            || self.slots.iter().enumerate().any(|(i, other)| {
                i + 1 != id as usize
                    && other
                        .as_ref()
                        .is_some_and(|o| o.port == port && !o.disconnected)
            })
        {
            return Err(TRB_ERROR);
        }
        if self.regs.ports[usize::from(port - 1)][0] & 3 != 3 {
            return Err(4);
        }
        s.port = port;
        s.eps[1] = Endpoint::input(hc, t.ptr, 1)?;
        let dev = self.backend(port)?;
        if bsr {
            s.words[3] = 1 << 27
        } else {
            dev.control([0, 5, id, 0, 0, 0, 0, 0], &mut [])
                .map_err(|_| 4)?;
            s.words[3] = (2 << 27) | u32::from(id);
        }
        Ok(())
    }
}
impl Slot {
    fn configure(
        &mut self,
        hc: &XhciController,
        t: Trb,
        dev: &mut dyn UsbDeviceBackend,
    ) -> Completion<()> {
        if self.state() < 2 {
            return Err(CONTEXT_ERROR);
        }
        if t.flags & 0x200 != 0 {
            dev.cancel(None).map_err(|_| 4)?;
            self.eps[2..].fill(Endpoint::default());
            self.words[0] = (self.words[0] & 0x07ff_ffff) | (1 << 27);
            self.words[3] = (self.words[3] & 255) | (2 << 27);
            return Ok(());
        }
        let [drop_mask, add, ..] = input(hc, t.ptr, 0)?;
        if drop_mask & 3 != 0 || add & 3 != 1 {
            return Err(TRB_ERROR);
        }
        let sc = input(hc, t.ptr, 1)?;
        for (n, ep) in self.eps.iter_mut().enumerate().skip(2) {
            if drop_mask & (1 << n) != 0 {
                *ep = Endpoint::default()
            }
            if add & (1 << n) != 0 {
                *ep = Endpoint::input(hc, t.ptr, n)?
            }
        }
        for n in 2..32 {
            if drop_mask & (1 << n) != 0 {
                dev.cancel(Some(address(n))).map_err(|_| 4)?
            }
        }
        self.words[0] = (self.words[0] & 0x07ff_ffff) | (sc[0] & 0xf800_0000);
        self.words[3] = (self.words[3] & 255) | (3 << 27);
        Ok(())
    }
    fn evaluate(&mut self, hc: &XhciController, ptr: u64) -> Completion<()> {
        let [drop_mask, add, ..] = input(hc, ptr, 0)?;
        if drop_mask != 0 || add & !3 != 0 {
            return Err(TRB_ERROR);
        }
        if add & 1 != 0 {
            let sc = input(hc, ptr, 1)?;
            if sc[2] >> 22 >= 16 {
                return Err(TRB_ERROR);
            }
            self.words[1] = (self.words[1] & !65535) | (sc[1] & 65535);
            self.words[2] = (self.words[2] & 0x003f_ffff) | (sc[2] & 0xffc0_0000);
        }
        if add & 2 != 0 {
            let ep = input(hc, ptr, 2)?;
            if ep[1] >> 16 == 0 {
                return Err(TRB_ERROR);
            }
            self.eps[1].words[1] = (self.eps[1].words[1] & 65535) | (ep[1] & !65535);
        }
        Ok(())
    }
    fn endpoint_command(&mut self, t: Trb, dev: &mut dyn UsbDeviceBackend) -> Completion<()> {
        let dci = ((t.flags >> 16) & 31) as u8;
        let ep = &mut self.eps[dci as usize];
        if ep.state() == 0 {
            return Err(12);
        }
        match (t.kind(), ep.state()) {
            (15, 2 | 3) => {} // A late Stop must not clear a halt.
            (14, 2 | 3) | (15, 1) => {
                // TSP retains backend transfer state. The dequeue pointer
                // stays at the failed TD until software explicitly moves it.
                if t.kind() == 15 || t.flags & (1 << 9) == 0 {
                    dev.cancel(Some(address(dci))).map_err(|_| 4)?;
                }
                ep.set_state(3);
            }
            (16, 3 | 4) => {
                if t.ptr & 14 != 0 || t.ptr < 16 || t.status >> 16 != 0 {
                    return Err(TRB_ERROR);
                }
                ep.point(t.ptr);
                ep.set_state(3);
            }
            _ => return Err(CONTEXT_ERROR),
        }
        Ok(())
    }
}
