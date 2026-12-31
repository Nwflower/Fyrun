//! Interrupt-driven COM1, CMOS and PIT. One stopped-machine codec owns the ISA timeline.
mod pit;
mod serial;
use crate::{
    Result, lock,
    platform_wire::{Console, Timeline},
    vmstate::{bytes, state},
};
use pit::Counter;
use std::{
    collections::VecDeque,
    io::{Read, Write},
    sync::{Arc, Mutex, mpsc::Receiver},
    time::{SystemTime, UNIX_EPOCH},
};
use vmm_contracts::{BusAccessResult as Access, IoPortHandler, VmStateCodec};
use vmm_core::bus::DeviceBus;
use vmm_devices::pc::{PlatformConfig, VirtualClock};

const RX_LIMIT: usize = 65536;
struct Registers {
    rx: VecDeque<u8>,
    uart: [u8; 8],
    divisor: [u8; 2],
    index: u8,
    cmos: [u8; 128],
    epoch: u64,
    pit: [Counter; 3],
    gate: u8,
}
impl Registers {
    fn rtc(&self, now: u64) -> u8 {
        let i = usize::from(self.index & 127);
        if !matches!(i, 0 | 2 | 4 | 6..=9 | 0x32) || self.cmos[11] & 0x80 != 0 {
            return self.cmos[i];
        }
        let secs = self.epoch + now / 1_000_000_000;
        let days = secs / 86400;
        let mut day = days % 146097;
        let mut year = 1970 + (days / 146097) * 400;
        let leap =
            |y: u64| y.is_multiple_of(4) && (!y.is_multiple_of(100) || y.is_multiple_of(400));
        loop {
            let len = 365 + u64::from(leap(year));
            if day < len {
                break;
            }
            day -= len;
            year += 1;
        }
        let mut month = 1;
        for len in [
            31,
            28 + u64::from(leap(year)),
            31,
            30,
            31,
            30,
            31,
            31,
            30,
            31,
            30,
            31,
        ] {
            if day < len {
                break;
            }
            day -= len;
            month += 1;
        }
        let hour = secs / 3600 % 24;
        let half = self.cmos[11] & 2 == 0 && i == 4;
        let value = match i {
            0 => secs % 60,
            2 => secs / 60 % 60,
            4 if half => (hour + 11) % 12 + 1,
            4 => hour,
            6 => (days + 4) % 7 + 1,
            7 => day + 1,
            8 => month,
            9 => year % 100,
            _ => year / 100 % 100,
        } as u8;
        let encoded = if self.cmos[11] & 4 == 0 {
            (value / 10) * 16 + value % 10
        } else {
            value
        };
        encoded | if half && hour >= 12 { 128 } else { 0 }
    }
    fn read(&mut self, p: u16, ns: u64) -> u8 {
        match p {
            0x40..=0x42 => self.pit[(p - 0x40) as usize].read(ns),
            0x61 => {
                self.gate
                    | (((ns / 15000) & 1) as u8) << 4
                    | u8::from(self.gate & 1 != 0 && self.pit[2].sample(ns).1) << 5
            }
            0x70 => self.index,
            0x71 => self.rtc(ns),
            0x3f8..=0x3ff => self.serial_read(usize::from(p & 7)),
            _ => 0xff,
        }
    }
    fn write(&mut self, p: u16, v: u8, ns: u64, tx: &Console) -> Access {
        match p {
            0x40..=0x42 => self.pit[(p - 0x40) as usize].write(ns, v),
            0x43 => {
                if let Some(c) = self.pit.get_mut(usize::from(v >> 6)) {
                    if v & 0x30 == 0 {
                        if !c.latched {
                            c.latch = c.sample(ns).0;
                            c.latched = true;
                        }
                    } else {
                        *c = Counter::reset(v & 63, ns);
                    }
                }
            }
            0x61 => {
                if self.gate & 1 == 0 && v & 1 != 0 {
                    self.pit[2].start = ns;
                }
                self.gate = v & 15;
            }
            0x70 => self.index = v,
            0x71 => match self.index & 127 {
                10 => self.cmos[10] = v & 127,
                12 | 13 => {}
                i => self.cmos[usize::from(i)] = v,
            },
            0x3f8..=0x3ff => return self.serial_write(usize::from(p & 7), v, tx),
            _ => {}
        }
        Access::Handled
    }
}
pub(crate) struct Isa {
    regs: Mutex<Registers>,
    pub(crate) control: std::sync::OnceLock<std::sync::Weak<crate::vcpu_loop::Control>>,
    clock: Arc<Timeline>,
    tx: Console,
    irq: Arc<dyn vmm_contracts::IrqSink>,
    identity: Vec<u8>,
}
struct Ports(Arc<Isa>, u16);
impl IoPortHandler for Ports {
    fn io_read(&self, o: u16, d: &mut [u8]) -> Access {
        let [b] = d else { return Access::Unmapped };
        let Ok(mut r) = lock(&self.0.regs) else {
            return Access::Fault;
        };
        *b = r.read(self.1 + o, self.0.clock.now_ns());
        self.publish(&r, Access::Handled)
    }
    fn io_write(&self, o: u16, d: &[u8]) -> Access {
        let &[v] = d else { return Access::Unmapped };
        let Ok(mut r) = lock(&self.0.regs) else {
            return Access::Fault;
        };
        let status = r.write(self.1 + o, v, self.0.clock.now_ns(), &self.0.tx);
        let status = self.publish(&r, status);
        drop(r);
        if (self.1 + o == 0x40 || (self.1 + o == 0x43 && v >> 6 == 0 && v & 0x30 != 0))
            && let Some(control) = self.0.control.get().and_then(std::sync::Weak::upgrade)
        {
            control.endpoints.signal();
        }
        status
    }
}
impl Ports {
    fn publish(&self, r: &Registers, status: Access) -> Access {
        if self.1 == 0x3f8
            && let Err(e) = self.0.irq.set_gsi_level(4, r.asserted())
        {
            eprintln!("COM1 IRQ: {e}");
            return Access::Fault;
        }
        status
    }
}
const LAST_RTC_SECOND: u64 = 253402300799;

impl crate::Machine {
    /// Set UTC seconds at virtual time zero, e.g. for reproducible cold boots.
    /// By default the RTC uses host UTC at construction.
    pub fn set_rtc_epoch(&mut self, seconds: u64) -> Result<()> {
        self.idle()?;
        if seconds > LAST_RTC_SECOND {
            return Err(crate::invalid("invalid RTC epoch"));
        }
        lock(&self.platform.isa.regs)?.epoch = seconds;
        Ok(())
    }
}

impl Isa {
    pub fn receive(&self, data: &[u8]) -> Result<()> {
        let mut regs = lock(&self.regs)?;
        if data.len() > RX_LIMIT - regs.rx.len() {
            return Err(crate::device("COM1 RX full"));
        }
        regs.rx.extend(data);
        self.irq.set_gsi_level(4, regs.asserted())
    }
    pub fn asserted(&self) -> Result<bool> {
        Ok(lock(&self.regs)?.asserted())
    }
    pub fn install(
        bus: &DeviceBus,
        clock: Arc<Timeline>,
        config: &PlatformConfig,
        irq: Arc<dyn vmm_contracts::IrqSink>,
    ) -> Result<(Arc<Self>, Receiver<u8>)> {
        let low = config.ram_bytes.min(config.memory.low_ram_limit);
        let high = config.ram_bytes - low;
        let mut cmos = [0; 128];
        cmos[10] = 0x26;
        cmos[11] = 2;
        cmos[13] = 0x80;
        cmos[0x15..0x17].copy_from_slice(&640u16.to_le_bytes());
        for i in [0x17, 0x30] {
            let kb = (low.min(64 << 20).saturating_sub(1 << 20) >> 10) as u16;
            cmos[i..i + 2].copy_from_slice(&kb.to_le_bytes());
        }
        cmos[0x34..0x36].copy_from_slice(&(low.saturating_sub(16 << 20) >> 16).to_le_bytes()[..2]);
        cmos[0x5b..0x5e].copy_from_slice(&(high >> 16).to_le_bytes()[..3]);
        cmos[0x5f] = config.cpu.count()? as u8 - 1;
        let (tx, rx) = Console::new(0x3f8);
        let epoch = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_err(state)?
            .as_secs();
        let regs = Registers {
            rx: VecDeque::new(),
            uart: [0, 0, 0, 3, 0, 0, 0, 0],
            divisor: [1, 0],
            index: 0,
            cmos,
            epoch,
            pit: [Counter::default(); 3],
            gate: 0,
        };
        let mut identity = config.pm.base.to_le_bytes().to_vec();
        identity.extend([config.pm.s5, u8::from(config.pm.timer_32bit)]);
        for n in [
            config.reserved_end,
            config.mmio64.map_or(0, |w| w.base),
            config.mmio64.map_or(0, |w| w.size),
        ] {
            identity.extend(n.to_le_bytes());
        }
        let isa = Arc::new(Self {
            regs: Mutex::new(regs),
            control: Default::default(),
            clock,
            tx,
            irq,
            identity,
        });
        for (base, n) in [(0x40, 4), (0x61, 1), (0x70, 2), (0x3f8, 8)] {
            bus.register_io(base, n, Arc::new(Ports(isa.clone(), base)))?;
        }
        Ok((isa, rx))
    }
}
impl VmStateCodec for Isa {
    fn device_kind(&self) -> &'static str {
        "isa"
    }
    fn instance_id(&self) -> String {
        "q35-isa".into()
    }
    fn state_version(&self) -> u32 {
        1
    }
    fn quiesce(&self) -> Result<()> {
        Ok(())
    }
    fn resume(&self) -> Result<()> {
        Ok(())
    }
    fn save_to(&self, w: &mut dyn Write) -> Result<()> {
        let r = lock(&self.regs)?;
        let mut buf = self.identity.clone();
        buf.extend(self.clock.now_ns().to_le_bytes());
        buf.extend(r.epoch.to_le_bytes());
        buf.extend(r.uart);
        buf.extend(r.divisor);
        buf.extend([r.index, r.gate]);
        buf.extend(r.cmos);
        for c in r.pit {
            buf.extend(c.start.to_le_bytes());
            buf.extend(c.reload.to_le_bytes());
            buf.extend(c.latch.to_le_bytes());
            buf.extend([
                c.mode,
                c.low.unwrap_or_default(),
                u8::from(c.low.is_some()),
                u8::from(c.upper),
                u8::from(c.latched),
            ]);
        }
        // Empty queues retain the original v1 wire image.
        if !r.rx.is_empty() {
            buf.extend(b"RX");
            buf.extend((r.rx.len() as u32).to_le_bytes());
            buf.extend(&r.rx);
        }
        drop(r);
        w.write_all(&buf).map_err(state)
    }
    fn load_from(&self, v: u32, r: &mut dyn Read) -> Result<()> {
        let mut target = vec![0; self.identity.len()];
        r.read_exact(&mut target).map_err(state)?;
        if v != 1 || target != self.identity {
            return Err(state("ISA platform mismatch"));
        }
        let ns = u64::from_le_bytes(bytes(r)?);
        let epoch = u64::from_le_bytes(bytes(r)?);
        let uart = bytes::<8>(r)?;
        if uart[0] > 1 {
            return Err(state("invalid COM1 THRE latch"));
        }
        let divisor = bytes(r)?;
        let [index, gate] = bytes(r)?;
        let cmos = bytes(r)?;
        if epoch > LAST_RTC_SECOND || gate > 15 {
            return Err(state("invalid RTC or gate"));
        }
        let mut pit = [Counter::default(); 3];
        for c in &mut pit {
            c.start = u64::from_le_bytes(bytes(r)?);
            c.reload = u16::from_le_bytes(bytes(r)?);
            c.latch = u16::from_le_bytes(bytes(r)?);
            let [mode, low, pending, upper, latched] = bytes(r)?;
            if mode > 63 || pending | upper | latched > 1 || c.start > ns {
                return Err(state("invalid PIT"));
            }
            c.mode = mode;
            c.low = (pending == 1).then_some(low);
            c.upper = upper == 1;
            c.latched = latched == 1;
        }
        pit[0].restore_runtime(ns);
        let mut rx = Vec::new();
        let mut tag = [0];
        if r.read(&mut tag).map_err(state)? != 0 {
            if tag != *b"R" || bytes::<1>(r)? != *b"X" {
                return Err(state("invalid COM1 state"));
            }
            let len = u32::from_le_bytes(bytes(r)?) as usize;
            if !(1..=RX_LIMIT).contains(&len) {
                return Err(state("invalid COM1 length"));
            }
            rx.resize(len, 0);
            r.read_exact(&mut rx).map_err(state)?;
        }
        *lock(&self.regs)? = Registers {
            rx: rx.into(),
            uart,
            divisor,
            index,
            cmos,
            epoch,
            pit,
            gate,
        };
        self.clock.restore(ns);
        Ok(())
    }
}
