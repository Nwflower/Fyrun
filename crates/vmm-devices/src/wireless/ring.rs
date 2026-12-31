//! Pinned control rings. Payload mappings remain short lived.
use super::{Result, Side, WlanBackend, awdl, fault, station, wire::*};
use crate::virtio::SendOutcome;
use std::sync::atomic::{AtomicBool, Ordering};
use vmm_contracts::{Gpa, GuestMemory, PinnedGuestSlice, guest_mem_ops::guest_seq_cst_fence};

pub fn rwl_passed(at: u32, now: u32, before: u32) -> bool {
    now.wrapping_sub(at).wrapping_sub(1) < now.wrapping_sub(before)
}
pub(super) struct Ring {
    pub gpa: u64,
    pub size: u32,
    pub buffers: Vec<u64>,
    pub next: u32,
    pin: PinnedGuestSlice,
    takes: bool,
}
pub(super) type Rings = [Ring; 4];
fn validate(gpa: u64, slots: u32, size: u32, min: u32) -> Result<usize> {
    check(
        slots.is_power_of_two() && (16..=4096).contains(&slots) && (min..=65536).contains(&size),
    )?;
    let len = 128 + 16 * slots as usize;
    check(gpa.is_multiple_of(64) && gpa.checked_add(len as u64).is_some())?;
    Ok(len)
}
pub(super) fn minima(side: Side) -> [u32; 4] {
    if side == Side::Wifi {
        WIFI_MIN
    } else {
        AWDL_MIN
    }
}
pub(super) fn start(mem: &dyn GuestMemory, addr: u64, side: Side) -> Result<Rings> {
    check(addr.checked_add(72).is_some())?;
    let mut cfg = [0; 72];
    mem.read_gpa(Gpa(addr), &mut cfg)?;
    let mut r = Reader(&cfg);
    check(r.u32()? == VERSION && r.u32()? == 4)?;
    let mut rings = Vec::new();
    for (i, min) in minima(side).into_iter().enumerate() {
        let gpa = r.u64()?;
        let slots = r.u32()?;
        let size = r.u32()?;
        let len = validate(gpa, slots, size, min)?;
        let pin = mem.pin_range(Gpa(gpa), len)?;
        let mut buffers = Vec::with_capacity(slots as usize);
        for n in 0..slots as usize {
            let mut b = [0; 8];
            pin.read_atomic(128 + n * 16, &mut b)?;
            buffers.push(u64::from_le_bytes(b));
        }
        let ring = Ring::new(pin, gpa, size, buffers, 0, i)?;
        ring.available()?;
        rings.push(ring)
    }
    rings.try_into().map_err(|_| invalid())
}

struct Scratch([u8; 1848]);
impl Drop for Scratch {
    fn drop(&mut self) {
        for byte in &mut self.0 {
            // SAFETY: each byte is exclusively borrowed from this live stack allocation.
            unsafe { std::ptr::write_volatile(byte, 0) }
        }
    }
}
impl Ring {
    pub fn restore(
        mem: &dyn GuestMemory,
        side: Side,
        i: usize,
        r: &mut Reader<'_>,
    ) -> Result<Self> {
        let gpa = r.u64()?;
        let count = r.u32()?;
        let size = r.u32()?;
        let next = r.u32()?;
        let len = validate(gpa, count, size, minima(side)[i])?;
        let buffers = (0..count).map(|_| r.u64()).collect::<Result<Vec<_>>>()?;
        Self::new(mem.pin_range(Gpa(gpa), len)?, gpa, size, buffers, next, i)
    }
    fn new(
        pin: PinnedGuestSlice,
        gpa: u64,
        size: u32,
        buffers: Vec<u64>,
        next: u32,
        i: usize,
    ) -> Result<Self> {
        check(pin.prot().read && pin.prot().write && pin.host_va().is_multiple_of(4))?;
        check(buffers.iter().all(|b| b.checked_add(size.into()).is_some()))?;
        Ok(Self {
            gpa,
            size,
            buffers,
            next,
            pin,
            takes: i.is_multiple_of(2),
        })
    }
    fn slots(&self) -> u32 {
        self.buffers.len() as u32
    }
    fn available(&self) -> Result<u32> {
        let used = if self.takes {
            self.pin.load_u32_acquire(0)?.wrapping_sub(self.next)
        } else {
            self.next.wrapping_sub(self.pin.load_u32_acquire(64)?)
        };
        if used > self.slots() {
            return Err(fault("impossible ring index"));
        }
        Ok(if self.takes {
            used
        } else {
            self.slots() - used
        })
    }
    fn ready(&self) -> Result<bool> {
        if self.available()? != 0 {
            return Ok(true);
        }
        if self.takes {
            self.pin.store_u32_release(68, self.next)?
        } else {
            self.pin
                .store_u32_release(4, self.next.wrapping_sub(self.slots()))?
        }
        guest_seq_cst_fence();
        Ok(self.available()? != 0)
    }
    fn take(&self, io: &Io<'_>, i: usize, slot: usize) -> Result<bool> {
        let len = self.pin.load_u32_acquire(136 + slot * 16)? as usize;
        let addr = Gpa(self.buffers[slot]);
        if i == 0 {
            if !(14..=1518).contains(&len) {
                return Ok(true);
            }
            let mut frame = [0; 1518];
            let bytes = &mut frame[..len];
            io.mem.read_gpa(addr, bytes)?;
            io.live()?;
            return Ok(match io.side {
                Side::Wifi => io.backend.send(bytes)?,
                Side::Awdl => io.backend.awdl_send(bytes)?,
            } == SendOutcome::Sent);
        }
        let max = minima(io.side)[2] as usize;
        if len > max {
            if io.side == Side::Wifi {
                io.mem.write_gpa(Gpa(addr.0 + 60), &[0; 64])?;
            }
            return Ok(true);
        }
        let mut buf = Scratch([0; 1848]);
        let bytes = &mut buf.0[..len];
        let submission = io.mem.read_gpa(addr, bytes).and_then(|()| match io.side {
            Side::Wifi => match station::Request::decode(bytes) {
                Ok((id, req)) => io.backend.request(id, req),
                Err(_) => Ok(SendOutcome::Sent), // discard malformed records, never forward them
            },
            Side::Awdl => match awdl::Request::decode(bytes) {
                Ok((id, req)) => io.backend.awdl_request(id, req),
                Err(_) => Ok(SendOutcome::Sent),
            },
        });
        drop(buf);
        io.live()?;
        if matches!(submission, Ok(SendOutcome::WouldBlock)) {
            return Ok(false);
        }
        // Erase the guest key before publishing consumption, also on backend error.
        if io.side == Side::Wifi && len > 60 {
            io.mem.write_gpa(Gpa(addr.0 + 60), &[0; 64])?;
        }
        submission.map(|_| true)
    }
    fn give(&self, io: &Io<'_>, i: usize, slot: usize) -> Result<bool> {
        let packet = match (io.side, i) {
            (Side::Wifi, 1) => io.backend.receive()?,
            (Side::Awdl, 1) => io.backend.awdl_receive()?,
            (Side::Wifi, _) => io
                .backend
                .event()?
                .map(|(id, e)| e.encode(id))
                .transpose()?,
            (Side::Awdl, _) => io
                .backend
                .awdl_event()?
                .map(|(id, e)| e.encode(id))
                .transpose()?,
        };
        io.live()?;
        let Some(bytes) = packet else {
            return Ok(false);
        };
        check(bytes.len() <= minima(io.side)[i] as usize && (i != 1 || bytes.len() >= 14))?;
        io.mem.write_gpa(Gpa(self.buffers[slot]), &bytes)?;
        io.live()?;
        self.pin.store_u32_release(140 + slot * 16, 0)?;
        self.pin
            .store_u32_release(136 + slot * 16, bytes.len() as u32)?;
        Ok(true)
    }
    fn pass(&mut self, io: &Io<'_>, i: usize) -> Result<(bool, bool)> {
        let before = self.next;
        let mut more = false;
        for _ in 0..256 {
            if !self.ready()? {
                break;
            }
            let slot = (self.next & (self.slots() - 1)) as usize;
            let advanced = if self.takes {
                self.take(io, i, slot)?
            } else {
                self.give(io, i, slot)?
            };
            io.live()?;
            if !advanced {
                break;
            }
            self.next = self.next.wrapping_add(1);
        }
        if before == self.next {
            return Ok((false, false));
        }
        self.pin
            .store_u32_release(if self.takes { 64 } else { 0 }, self.next)?;
        guest_seq_cst_fence();
        let threshold = self.pin.load_u32_acquire(if self.takes { 4 } else { 68 })?;
        if self.next.wrapping_sub(before) == 256 {
            more = self.ready()?
        }
        Ok((more, rwl_passed(threshold, self.next, before)))
    }
}
struct Io<'a> {
    mem: &'a dyn GuestMemory,
    backend: &'a dyn WlanBackend,
    side: Side,
    detached: &'a AtomicBool,
}
impl Io<'_> {
    fn live(&self) -> Result<()> {
        if self.detached.load(Ordering::Acquire) {
            Err(fault("WLAN detached during callback"))
        } else {
            Ok(())
        }
    }
}
pub(super) fn service(
    rings: &mut Rings,
    mem: &dyn GuestMemory,
    backend: &dyn WlanBackend,
    side: Side,
    detached: &AtomicBool,
) -> Result<(bool, bool)> {
    let io = Io {
        mem,
        backend,
        side,
        detached,
    };
    let mut again = false;
    let mut interrupt = false;
    for i in [2, 3, 0, 1] {
        let (more, irq) = rings[i].pass(&io, i)?;
        again |= more;
        interrupt |= irq;
    }
    Ok((again, interrupt))
}
