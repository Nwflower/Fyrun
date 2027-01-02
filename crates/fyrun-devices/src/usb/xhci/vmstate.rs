use super::{Result, VmmError, XhciController, backend::Device, controller::Engine, wire::invalid};
use fyrun_types::VmStateCodec;
use std::io::{Read, Write};

fn io(e: std::io::Error) -> VmmError {
    VmmError::VmState(format!("xHCI snapshot: {e}"))
}
fn checksum(bytes: &[u8]) -> u32 {
    let (mut a, mut b) = (1u32, 0u32);
    for &byte in bytes {
        a = (a + u32::from(byte)) % 65521;
        b = (b + a) % 65521
    }
    (b << 16) | a
}
fn ensure(valid: bool) -> Result<()> {
    if valid { Ok(()) } else { Err(invalid()) }
}

impl Engine {
    fn check_ports(&self) -> Result<()> {
        if self
            .devices
            .iter()
            .any(|d| matches!(d, Some(Device::Host(_))))
        {
            return Err(VmmError::VmState(
                "detach USB passthrough before saving".into(),
            ));
        }
        if self.reset_remaining.iter().any(|&n| n != 0) {
            return Err(busy());
        }
        Ok(())
    }
    fn ready(&self) -> Result<()> {
        self.check_ports()?;
        for bt in self.bluetooth() {
            bt.check_save_ready()?
        }
        Ok(())
    }
    fn bluetooth(&self) -> impl Iterator<Item = &crate::wireless::UsbReimsBt> {
        self.devices.iter().filter_map(|d| match d {
            Some(Device::Bluetooth(bt)) => Some(bt),
            _ => None,
        })
    }
    fn validate(&self) -> Result<()> {
        let r = &self.regs;
        ensure(r.pci.command & !0x406 == 0 && r.pci.bar & 0x3fff == 0 && r.pci.msix & 0x3fff == 0)?;
        ensure(
            r.cmd & !13 == 0 && r.sts & !0x141d == 0 && (r.cmd ^ r.sts) & 1 == 1 && r.mf < 16384,
        )?;
        ensure(r.config <= 64 && r.cr & 14 == 0 && r.dcbaa & 63 == 0)?;
        ensure(self.blocked.is_none_or(|n| n < 16) && (!self.commands_pending || r.cr_running))?;
        ensure(self.events.is_empty() || self.blocked.is_some())?;
        for e in &self.events {
            ensure(e.target < 16 && matches!(e.trb.kind(), 32..=34) && e.trb.flags & 1 == 0)?;
        }
        for (i, ring) in r.intrs.iter().zip(&self.rings) {
            ensure(i.iman < 4 && i.vector[3] <= 1 && i.table & 63 == 0 && i.size <= 65535)?;
            if i.count != 0 {
                ensure(
                    (1..=super::event::MAX_SEGMENTS).contains(&(i.size as usize))
                        && i.index < i.count
                        && ring.valid_table(i.table)
                        && ring.segments().contains(&i.current()),
                )?;
            } else {
                ensure(i.index == 0 && i.base == 0 && ring.segments().is_empty())?
            }
        }
        for (p, d) in self.devices.iter().enumerate() {
            let sc = r.ports[p][0];
            ensure(sc & super::regs::PR == 0 && (sc & 1 != 0) == d.is_some())?;
            if let Some(d) = d {
                ensure(p >= 7 && sc >> 10 & 15 == 1)?;
                let hid = match d {
                    Device::Keyboard(k) => {
                        ensure(k.leds < 32 && k.protocol <= 1 && k.keys[0] & 15 == 0)?;
                        ensure(
                            k.hid
                                .reports
                                .iter()
                                .all(|r| r[1] == 0 && r[2..].iter().all(|&u| u < 224)),
                        )?;
                        &k.hid
                    }
                    Device::Tablet(t) => {
                        ensure(
                            t.position[5] == 0
                                && t.hid.reports.iter().chain([&t.position]).all(|r| {
                                    r[0] < 32 && r[2] < 128 && r[4] < 128 && r[6..] == [0, 0]
                                }),
                        )?;
                        &t.hid
                    }
                    Device::Bluetooth(_) | Device::Audio(_) | Device::Trackpad(_) => continue,
                    Device::Host(_) => return Err(invalid()),
                };
                ensure(
                    hid.config <= 1 && (hid.elapsed == 0 || hid.elapsed < u32::from(hid.idle) * 32),
                )?;
            }
        }
        let mut used = [false; 14];
        for (idx, s) in self.slots.iter().enumerate() {
            let Some(s) = s else { continue };
            if s.port == 0 {
                ensure(
                    s.state() == 0
                        && s.output == 0
                        && !s.disconnected
                        && s.eps.iter().all(|ep| ep.state() == 0),
                )?;
                continue;
            }
            ensure(s.port <= 14 && (1..=3).contains(&s.state()) && s.words[2] >> 22 < 16)?;
            ensure(
                (s.words[1] >> 16) as u8 == s.port
                    && s.words[3] & 255 == if s.state() == 1 { 0 } else { idx as u32 + 1 },
            )?;
            ensure(s.output != 0 && s.output & 63 == 0 && s.output.checked_add(1024).is_some())?;
            let p = usize::from(s.port - 1);
            if !s.disconnected {
                ensure(!used[p] && self.devices[p].is_some())?;
                used[p] = true
            }
            ensure(s.eps[0].state() == 0 && s.eps[1].state() != 0)?;
            for (n, ep) in s.eps.iter().enumerate() {
                ensure(ep.nak_target.is_none_or(|n| n < 16 && ep.waiting))?;
                ensure(!ep.waiting || ep.state() == 1)?;
                if ep.state() != 0 {
                    ensure(ep.state() <= 4 && ep.valid(n))?
                }
            }
        }
        Ok(())
    }
}
fn busy() -> VmmError {
    VmmError::VmState("xHCI work in flight".into())
}
impl XhciController {
    // Run adapter callbacks outside the register lock. Concurrent lifecycle
    // operations wait for the owner and guest writes see a frozen controller.
    fn snapshot_access<T>(
        &self,
        op: impl FnOnce(&mut Engine, &mut bool, &mut bool) -> Result<T>,
    ) -> Result<T> {
        let mut state = self.drained()?;
        let mut engine = state.engine.take().ok_or_else(busy)?;
        let mut frozen = state.frozen;
        let mut irq = state.restore_irq;
        state.frozen = true;
        state.owner = Some(std::thread::current().id());
        drop(state);
        let result = op(&mut engine, &mut frozen, &mut irq);
        let mut state = self.lock()?;
        state.visible = engine.regs;
        state.engine = Some(engine);
        state.frozen = frozen;
        state.restore_irq = irq;
        state.owner = None;
        self.idle.notify_all();
        result
    }
}
impl VmStateCodec for XhciController {
    fn device_kind(&self) -> &'static str {
        "xhci"
    }
    fn instance_id(&self) -> String {
        "xhci-0".into()
    }
    fn state_version(&self) -> u32 {
        1
    }
    fn check_save_ready(&self) -> Result<()> {
        let adapters = {
            let state = self.drained()?;
            let engine = state.engine.as_ref().ok_or_else(busy)?;
            engine.check_ports()?;
            engine
                .bluetooth()
                .map(|bt| bt.adapter())
                .collect::<Vec<_>>()
        };
        for bt in adapters {
            bt.check_save_ready()?
        }
        Ok(())
    }
    fn quiesce(&self) -> Result<()> {
        self.snapshot_access(|e, frozen, _| {
            if *frozen {
                return Ok(());
            }
            e.ready()?;
            for (i, bt) in e.bluetooth().enumerate() {
                if let Err(err) = bt.quiesce() {
                    *frozen = true;
                    for previous in e.bluetooth().take(i) {
                        previous.resume()?
                    }
                    *frozen = false;
                    return Err(err);
                }
            }
            *frozen = true;
            Ok(())
        })
    }
    fn resume(&self) -> Result<()> {
        self.snapshot_access(|e, frozen, irq| {
            if *irq {
                self.irq.set_gsi_level(self.gsi, e.regs.pci.asserted)?;
                *irq = false
            }
            for bt in e.bluetooth() {
                bt.resume()?
            }
            *frozen = false;
            Ok(())
        })
    }
    fn save_to(&self, writer: &mut dyn Write) -> Result<()> {
        let mut bytes = Vec::new();
        self.snapshot_access(|engine, frozen, _| {
            ensure(*frozen)?;
            engine.ready()?;
            engine.validate()?;
            engine.put(&mut bytes)
        })?;
        writer.write_all(b"XHC1").map_err(io)?;
        writer
            .write_all(&(bytes.len() as u32).to_le_bytes())
            .map_err(io)?;
        writer
            .write_all(&checksum(&bytes).to_le_bytes())
            .map_err(io)?;
        writer.write_all(&bytes).map_err(io)
    }
    fn load_from(&self, state_version: u32, reader: &mut dyn Read) -> Result<()> {
        ensure(state_version == 1 && self.lock()?.frozen)?;
        let mut word = [0; 4];
        reader.read_exact(&mut word).map_err(io)?;
        ensure(&word == b"XHC1")?;
        reader.read_exact(&mut word).map_err(io)?;
        let size = u32::from_le_bytes(word) as usize;
        // Up to seven full-speed connectors, each with its bounded H4 image.
        ensure(size <= 128 * 1024 + 7 * 1536 * 1024)?;
        reader.read_exact(&mut word).map_err(io)?;
        let mut bytes = vec![0; size];
        reader.read_exact(&mut bytes).map_err(io)?;
        ensure(reader.read(&mut [0]).map_err(io)? == 0)?;
        ensure(checksum(&bytes) == u32::from_le_bytes(word))?;
        self.snapshot_access(|current, frozen, restore_irq| {
            ensure(*frozen)?;
            let mut remaining = bytes.as_slice();
            let mut staged = Vec::new();
            let mut engine = current.decode(&mut remaining, &mut staged)?;
            ensure(remaining.is_empty())?;
            engine.validate()?;
            for (old, new) in current.devices.iter_mut().zip(&engine.devices) {
                if let (Some(Device::Audio(source)), Some(Device::Audio(target))) = (old, new) {
                    target.prepare_restore(source)?;
                }
            }
            for (old, new) in current.devices.iter_mut().zip(&mut engine.devices) {
                if let (Some(Device::Audio(source)), Some(Device::Audio(target))) = (old, new) {
                    target.restore_streams(source);
                }
            }
            for (bt, backend) in staged {
                bt.load_state(&backend)
            }
            let mut kbd_mask = 0u16;
            for (p, dev) in engine.devices.iter().enumerate() {
                if matches!(dev, Some(Device::Keyboard(_))) {
                    kbd_mask |= 1u16 << p;
                }
            }
            self.keyboard_ports
                .store(kbd_mask, std::sync::atomic::Ordering::Release);
            *current = engine;
            *restore_irq = true;
            Ok(())
        })
    }
}
