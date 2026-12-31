//! Fixed-width little-endian fields. No native padding, handles or host pointers.
use super::{
    Result, VmmError,
    backend::Device,
    devices::{Hid, UsbKeyboard, UsbTablet},
    xhci::{
        Endpoint, Engine, Interrupter, MAX_BACKLOG, MAX_SEGMENTS, Posted, Registers, Segment, Slot,
        Trb, XhciPciConfig,
    },
};
use crate::wireless::BtBackend;
use std::{collections::VecDeque, sync::Arc};
use vmm_contracts::VmStateCodec;
pub(super) type Staged = Vec<(Arc<dyn BtBackend>, Vec<u8>)>;

pub(super) fn invalid() -> VmmError {
    VmmError::VmState("invalid xHCI v1 payload".into())
}
pub(super) trait Wire: Sized {
    fn put(&self, out: &mut Vec<u8>) -> Result<()>;
    fn get(input: &mut &[u8]) -> Result<Self>;
}

macro_rules! number {
    ($n:ty) => {
        impl Wire for $n {
            fn put(&self, out: &mut Vec<u8>) -> Result<()> {
                out.extend(self.to_le_bytes());
                Ok(())
            }
            fn get(input: &mut &[u8]) -> Result<Self> {
                let (raw, tail) = input.split_first_chunk().ok_or_else(invalid)?;
                *input = tail;
                Ok(Self::from_le_bytes(*raw))
            }
        }
    };
}
number!(u8);
number!(u16);
number!(u32);
number!(u64);
impl Wire for bool {
    fn put(&self, out: &mut Vec<u8>) -> Result<()> {
        u8::from(*self).put(out)
    }
    fn get(input: &mut &[u8]) -> Result<Self> {
        match u8::get(input)? {
            0 => Ok(false),
            1 => Ok(true),
            _ => Err(invalid()),
        }
    }
}
impl<T: Wire, const N: usize> Wire for [T; N] {
    fn put(&self, out: &mut Vec<u8>) -> Result<()> {
        for v in self {
            v.put(out)?
        }
        Ok(())
    }
    fn get(input: &mut &[u8]) -> Result<Self> {
        let mut fields = Vec::with_capacity(N);
        for _ in 0..N {
            fields.push(T::get(input)?)
        }
        fields.try_into().map_err(|_| invalid())
    }
}
impl<T: Wire> Wire for Option<T> {
    fn put(&self, out: &mut Vec<u8>) -> Result<()> {
        self.is_some().put(out)?;
        if let Some(v) = self {
            v.put(out)?
        }
        Ok(())
    }
    fn get(input: &mut &[u8]) -> Result<Self> {
        bool::get(input)?.then(|| T::get(input)).transpose()
    }
}
impl Wire for Box<Slot> {
    fn put(&self, out: &mut Vec<u8>) -> Result<()> {
        self.as_ref().put(out)
    }
    fn get(input: &mut &[u8]) -> Result<Self> {
        Ok(Box::new(Slot::get(input)?))
    }
}
impl<T: Wire> Wire for VecDeque<T> {
    fn put(&self, out: &mut Vec<u8>) -> Result<()> {
        (self.len() as u16).put(out)?;
        for report in self {
            report.put(out)?
        }
        Ok(())
    }
    fn get(input: &mut &[u8]) -> Result<Self> {
        let count = u16::get(input)?;
        if usize::from(count) > MAX_BACKLOG {
            return Err(invalid());
        }
        (0..count).map(|_| Wire::get(input)).collect()
    }
}
impl Wire for Device {
    fn put(&self, out: &mut Vec<u8>) -> Result<()> {
        match self {
            Device::Keyboard(k) => {
                1u8.put(out)?;
                k.put(out)
            }
            Device::Tablet(t) => {
                2u8.put(out)?;
                t.put(out)
            }
            Device::Bluetooth(bt) => {
                3u8.put(out)?;
                let mut bytes = Vec::new();
                bt.save_to(&mut bytes)?;
                (bytes.len() as u32).put(out)?;
                out.extend(bytes);
                Ok(())
            }
            Device::Audio(d) => {
                4u8.put(out)?;
                d.put(out)
            }
            Device::Trackpad(d) => {
                5u8.put(out)?;
                d.put(out)
            }
            Device::Host(_) => Err(invalid()),
        }
    }
    fn get(input: &mut &[u8]) -> Result<Self> {
        match u8::get(input)? {
            1 => Ok(Device::Keyboard(Wire::get(input)?)),
            2 => Ok(Device::Tablet(Wire::get(input)?)),
            4 => Ok(Device::Audio(Wire::get(input)?)),
            5 => Ok(Device::Trackpad(Wire::get(input)?)),
            _ => Err(invalid()),
        }
    }
}
macro_rules! fields{
    ($name:ident,$($field:ident),+)=>{
        impl Wire for $name{
            fn put(&self,out:&mut Vec<u8>)->Result<()>{
                $(self.$field.put(out)?;)+
                Ok(())
            }
            fn get(input:&mut &[u8])->Result<Self>{
                Ok(Self{$($field:Wire::get(input)?),+})
            }
        }
    }
}
fields!(Hid, idle, elapsed, config, reports);
fields!(UsbKeyboard, hid, leds, protocol, keys, modifiers);
fields!(UsbTablet, hid, position);
// Preserve the original v1 endpoint width. Old waiting=1 means a NAK on
// interrupter zero. Additional values distinguish other targets and yields.
impl Wire for Endpoint {
    fn put(&self, out: &mut Vec<u8>) -> Result<()> {
        self.words.put(out)?;
        let code = match self.nak_target {
            Some(target @ 0..=15) => target + 1,
            Some(_) => return Err(invalid()),
            None if self.waiting => 17,
            None => 0,
        };
        code.put(out)
    }
    fn get(input: &mut &[u8]) -> Result<Self> {
        let words = Wire::get(input)?;
        let code = u8::get(input)?;
        let nak_target = match code {
            0 | 17 => None,
            1..=16 => Some(code - 1),
            _ => return Err(invalid()),
        };
        Ok(Self {
            words,
            waiting: code != 0,
            nak_target,
        })
    }
}
fields!(Trb, ptr, status, flags);
fields!(Segment, base, count);
fields!(Posted, target, trb);
fields!(Slot, port, disconnected, output, words, eps);
fields!(XhciPciConfig, command, bar, line, msix, asserted);
fields!(
    Interrupter,
    iman,
    imod,
    size,
    table,
    erdp,
    base,
    count,
    index,
    cycle,
    pending,
    vector
);
fields!(
    Registers, pci, cmd, sts, cr, cr_running, dcbaa, config, ports, mf, intrs, pba
);
// A v1 payload without the optional continuation record is already idle.
impl Engine {
    // A live ERSTSZ change can leave the cached length different from the
    // register until the next post. Single-segment images retain their layout.
    fn put_rings(&self, out: &mut Vec<u8>) -> Result<()> {
        let mut mask = 0u16;
        for (n, (i, ring)) in self.regs.intrs.iter().zip(&self.rings).enumerate() {
            if ring.segments().len() > 1 || (i.count != 0 && i.size > 1) {
                mask |= 1 << n;
            }
        }
        if mask != 0 {
            out.extend_from_slice(b"ERST");
            mask.put(out)?;
            for (n, ring) in self.rings.iter().enumerate() {
                if mask & (1 << n) != 0 {
                    (ring.segments().len() as u8).put(out)?;
                    for segment in ring.segments() {
                        segment.put(out)?;
                    }
                    ring.erdp_low.put(out)?;
                }
            }
        }
        Ok(())
    }
    fn get_rings(&mut self, input: &mut &[u8]) -> Result<()> {
        let mut mask = 0u16;
        if let Some(rest) = input.strip_prefix(b"ERST") {
            *input = rest;
            mask = u16::get(input)?;
            if mask == 0 {
                return Err(invalid());
            }
        }
        for (n, (i, ring)) in self.regs.intrs.iter().zip(&mut self.rings).enumerate() {
            if mask & (1 << n) != 0 {
                let len = usize::from(u8::get(input)?);
                if !(1..=MAX_SEGMENTS).contains(&len) || (len == 1 && i.size <= 1) {
                    return Err(invalid());
                }
                for _ in 0..len {
                    if !ring.push(Segment::get(input)?) {
                        return Err(invalid());
                    }
                }
                ring.erdp_low = Wire::get(input)?;
                if ring.erdp_low.is_some() && !ring.spans_high_words() {
                    return Err(invalid());
                }
            } else if i.count != 0 && (i.size != 1 || !ring.push(i.current())) {
                return Err(invalid());
            }
        }
        Ok(())
    }
    pub(super) fn put(&self, out: &mut Vec<u8>) -> Result<()> {
        self.regs.put(out)?;
        self.slots.put(out)?;
        self.devices.put(out)?;
        self.put_rings(out)?;
        if self.commands_pending || self.blocked.is_some() {
            out.extend_from_slice(b"CONT");
            self.commands_pending.put(out)?;
            self.blocked.put(out)?;
            self.events.put(out)?;
        }
        Ok(())
    }
    pub(super) fn decode(&self, input: &mut &[u8], staged: &mut Staged) -> Result<Self> {
        let mut engine = Self {
            regs: Wire::get(input)?,
            slots: Wire::get(input)?,
            ..Self::default()
        };
        for (old, new) in self.devices.iter().zip(&mut engine.devices) {
            if let Some(Device::Bluetooth(bt)) = old {
                if !bool::get(input)? || u8::get(input)? != 3 {
                    return Err(invalid());
                }
                let len = u32::get(input)? as usize;
                let (bytes, rest) = input.split_at_checked(len).ok_or_else(invalid)?;
                let (device, backend) = bt.stage(bytes)?;
                staged.push((bt.adapter(), backend));
                *new = Some(Device::Bluetooth(device));
                *input = rest;
            } else {
                *new = Wire::get(input)?;
                if let Some(Device::Audio(source)) = old
                    && !matches!(new,Some(Device::Audio(target)) if target.can_restore(source))
                {
                    return Err(invalid());
                }
            }
        }
        engine.get_rings(input)?;
        if !input.is_empty() {
            *input = input.strip_prefix(b"CONT").ok_or_else(invalid)?;
            engine.commands_pending = Wire::get(input)?;
            engine.blocked = Wire::get(input)?;
            let events: VecDeque<Posted> = Wire::get(input)?;
            engine.events.extend(events);
            if !engine.commands_pending && engine.blocked.is_none() {
                return Err(invalid());
            }
        }
        Ok(engine)
    }
}
