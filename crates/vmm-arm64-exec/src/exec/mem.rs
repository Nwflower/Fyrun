use crate::ExclusiveInsn;
use crate::decode::sign;
use crate::interp::Trap;
use crate::{AccessKind, Index, Interpreter, Platform, Transfer};
use vmm_contracts::{BusAccessResult, Gpa};

/// A single A64 instruction stores at most 64 contiguous virtual bytes.
/// The two physical pages may be unrelated. Keep an overflow fallback for
/// future scatter stores. No allocations or second translation on a JIT exit.
#[derive(Default)]
pub(crate) struct WritePages {
    pages: [u64; 2],
    count: usize,
}
impl WritePages {
    pub(super) fn record(&mut self, pa: u64, len: usize) {
        let first = pa >> 12;
        let last = pa.wrapping_add(len as u64 - 1) >> 12;
        for page in first..=last {
            if self.count >= 3 {
                return;
            }
            if self.pages[..self.count].contains(&page) {
                continue;
            }
            if self.count < 2 {
                self.pages[self.count] = page;
            }
            self.count += 1;
        }
    }
    #[cfg(all(target_arch = "x86_64", any(windows, target_os = "linux")))]
    pub(crate) fn hits(&self, mut compiled: impl FnMut(u64) -> bool) -> bool {
        self.count > 2
            || self.pages[..self.count]
                .iter()
                .any(|page| compiled(page << 12))
    }
}

fn is_scalar_width(len: usize) -> bool {
    matches!(len, 1 | 2 | 4 | 8)
}

impl<P: Platform> Interpreter<P> {
    pub(super) fn bus_read(&mut self, pa: u64, buf: &mut [u8]) -> Result<BusAccessResult, Trap> {
        if is_scalar_width(buf.len())
            && pa.is_multiple_of(buf.len() as u64)
            && self.platform.read_ram_scalar(Gpa(pa), buf)?
        {
            return Ok(BusAccessResult::Handled);
        }
        Ok(self.platform.read(Gpa(pa), buf)?)
    }

    pub(super) fn bus_write(&mut self, pa: u64, buf: &[u8]) -> Result<BusAccessResult, Trap> {
        let status = if is_scalar_width(buf.len())
            && pa.is_multiple_of(buf.len() as u64)
            && self.platform.write_ram_scalar(Gpa(pa), buf)?
        {
            BusAccessResult::Handled
        } else {
            self.platform.write(Gpa(pa), buf)?
        };
        if status == BusAccessResult::Handled {
            self.writes.record(pa, buf.len());
        }
        Ok(status)
    }

    /// Validate both translations before a scalar store crosses a page boundary.
    pub(crate) fn access(
        &mut self,
        addr: u64,
        kind: AccessKind,
        bytes: &mut [u8],
    ) -> Result<(), Trap> {
        self.access_checked(addr, kind, bytes, false)
    }

    fn access_checked(
        &mut self,
        addr: u64,
        kind: AccessKind,
        bytes: &mut [u8],
        forbid_device: bool,
    ) -> Result<(), Trap> {
        let unaligned = addr & (bytes.len() as u64 - 1) != 0;
        if unaligned && self.cpu.sys.sctlr_el1 & 2 != 0 {
            return Err(Trap::abort(kind, addr, 0x21));
        }
        let (first, remaining) = self.translate_checked(addr, kind, unaligned, forbid_device)?;
        let n = bytes.len().min(remaining);
        let next = addr.wrapping_add(n as u64);
        let second = if n < bytes.len() {
            self.translate_checked(next, kind, unaligned, forbid_device)?
                .0
        } else {
            0
        };
        let (a, b) = bytes.split_at_mut(n);
        for (va, pa, buf) in [(addr, first, a), (next, second, b)] {
            if buf.is_empty() {
                continue;
            }
            let status = if kind == AccessKind::Write {
                let monitor = self
                    .platform
                    .exclusive_monitor()
                    .cloned()
                    .unwrap_or_else(|| self.local_monitor.clone());
                let res = monitor.with_store(pa, buf.len() as u64, || {
                    let s = self.bus_write(pa, buf)?;
                    if s != BusAccessResult::Handled {
                        return Err(Trap::abort(kind, va, 0x10));
                    }
                    Ok(())
                })?;
                res?;
                BusAccessResult::Handled
            } else {
                self.bus_read(pa, buf)?
            };
            if status != BusAccessResult::Handled {
                return Err(Trap::abort(kind, va, 0x10));
            }
        }
        Ok(())
    }

    pub(crate) fn transfer(&mut self, t: Transfer) -> Result<(), Trap> {
        self.transfer_inner(t, None, false)
    }
    fn transfer_inner(
        &mut self,
        t: Transfer,
        literal: Option<u64>,
        narrow: bool,
    ) -> Result<(), Trap> {
        if t.vector {
            self.check_fp()?;
        }
        let base = match literal {
            Some(addr) => addr,
            None => self.checked_base(t.rn)?,
        };
        let updated = base.wrapping_add(self.cpu.operand(t.offset, 64));
        let addr = if t.index == Index::Post {
            base
        } else {
            updated
        };
        let mut loads = [0u128; 2];
        let regs = [Some(t.rt), t.second];
        for (i, reg) in regs.into_iter().flatten().enumerate() {
            let va = addr.wrapping_add(i as u64 * u64::from(t.bytes));
            let value = if t.vector {
                self.cpu.v[reg as usize]
            } else {
                self.cpu.reg(reg, false).into()
            };
            let mut buf = if t.load { [0; 16] } else { value.to_le_bytes() };
            let kind = if t.load {
                AccessKind::Read
            } else {
                AccessKind::Write
            };
            self.access(va, kind, &mut buf[..usize::from(t.bytes)])?;
            loads[i] = u128::from_le_bytes(buf);
        }
        if t.load {
            for (i, reg) in regs.into_iter().flatten().enumerate() {
                let value = loads[i] as u64;
                if t.vector {
                    // Scalar B/H/S/D loads zero-extend upper bits of the 128-bit V register.
                    self.cpu.v[reg as usize] = loads[i];
                } else {
                    self.cpu.put(
                        reg,
                        false,
                        if t.signed {
                            sign(value, t.bytes * 8) & if narrow { 0xffff_ffff } else { u64::MAX }
                        } else {
                            value
                        },
                    );
                }
            }
        }
        if t.index != Index::Offset {
            self.cpu.put(t.rn, true, updated);
        }
        Ok(())
    }

    pub(super) fn checked_base(&self, rn: u8) -> Result<u64, Trap> {
        let addr = self.cpu.reg(rn, true);
        let sa = if self.cpu.pstate.el == 0 { 16 } else { 8 };
        if rn == 31 && addr & 15 != 0 && self.cpu.sys.sctlr_el1 & sa != 0 {
            return Err(Trap::sync(0x26));
        }
        Ok(addr)
    }
    pub(crate) fn cache_zero(&mut self, rt: u8, word: u32) -> Result<(), Trap> {
        if self.cpu.pstate.el == 0 && self.cpu.sys.sctlr_el1 & (1 << 14) == 0 {
            return Err(Self::reg_trap(word));
        }
        const SIZE: usize = 4 << crate::state::DCZ_BS;
        let addr = self.cpu.reg(rt, false) & !(SIZE as u64 - 1);
        self.access_checked(addr, AccessKind::Write, &mut [0; SIZE], true)
    }
    pub(crate) fn ordered(&mut self, op: ExclusiveInsn) -> Result<(), Trap> {
        use std::sync::atomic::{Ordering, fence};
        let addr = self.checked_base(op.rn)?;
        let kind = if op.load {
            AccessKind::Read
        } else {
            AccessKind::Write
        };
        if addr & (u64::from(op.bytes) - 1) != 0 {
            return Err(Trap::abort(kind, addr, 0x21));
        }
        // Aligned scalar access without reserving the address. Preserve
        // release -> acquire order even across a return to native code.
        let mut data = if op.load {
            [0; 8]
        } else {
            fence(Ordering::Release);
            self.cpu.reg(op.rt, false).to_le_bytes()
        };
        self.access(addr, kind, &mut data[..usize::from(op.bytes)])?;
        if op.load {
            fence(Ordering::Acquire);
            self.cpu.put(op.rt, false, u64::from_le_bytes(data));
        } else {
            fence(Ordering::SeqCst);
        }
        Ok(())
    }

    pub(crate) fn pauth_load(
        &mut self,
        rt: u8,
        rn: u8,
        offset: u64,
        writeback: bool,
        key_b: bool,
    ) -> Result<(), Trap> {
        let raw = self.checked_base(rn)?;
        let addr = self
            .cpu
            .pauth_value(self.policy, 6 + u8::from(key_b), raw, 0)
            .wrapping_add(offset);
        let mut buf = [0; 8];
        self.access(addr, AccessKind::Read, &mut buf)?;
        self.cpu.put(rt, false, u64::from_le_bytes(buf));
        if writeback {
            self.cpu.put(rn, true, addr);
        }
        Ok(())
    }

    pub(crate) fn rcpc(&mut self, t: Transfer, narrow: bool) -> Result<(), Trap> {
        use std::sync::atomic::{Ordering, fence};
        let addr = self
            .checked_base(t.rn)?
            .wrapping_add(self.cpu.operand(t.offset, 64));
        if addr & (u64::from(t.bytes) - 1) != 0 {
            return Err(Trap::abort(
                if t.load {
                    AccessKind::Read
                } else {
                    AccessKind::Write
                },
                addr,
                0x21,
            ));
        }
        if !t.load {
            fence(Ordering::Release);
        }
        self.transfer_inner(t, None, narrow)?;
        if t.load {
            fence(Ordering::Acquire);
        }
        Ok(())
    }

    pub(crate) fn mem_ext(&mut self, op: crate::MemExt, next: &mut u64) -> Result<(), Trap> {
        use crate::MemExt::*;
        let (load, rn, rt, count, bytes, elem, post, lane, interleaved, replicate) = match op {
            IsaExt(op) => return self.isa_ext(op, next),
            Signed(mut t, narrow) if t.index == Index::Unprivileged => {
                t.index = Index::Offset;
                self.unprivileged_access = !(self.cpu.pstate.el == 1 && self.cpu.uao);
                let result = self.transfer_inner(t, None, narrow);
                self.unprivileged_access = false;
                return result;
            }
            Signed(t, narrow) => return self.transfer_inner(t, None, narrow),
            NonTemporal(t) => return self.transfer(t),
            Literal(t, offset) => {
                return self.transfer_inner(t, Some(self.cpu.pc.wrapping_add(offset)), false);
            }
            Structure {
                load,
                rn,
                rt,
                count,
                bytes,
                elem,
                post,
                lane,
                interleaved,
                replicate,
            } => (
                load,
                rn,
                rt,
                count,
                bytes,
                elem,
                post,
                lane,
                interleaved,
                replicate,
            ),
        };
        self.check_fp()?;
        let base = self.checked_base(rn)?;
        let mut addr = base;
        let mut values = [[0; 16]; 4];
        let regs = || (0..count).map(|i| usize::from((rt + i) & 31));
        let start = usize::from(lane.unwrap_or(0) * elem);
        for (buf, r) in values.iter_mut().zip(regs()) {
            if !load || lane.is_some() {
                *buf = self.cpu.v[r].to_le_bytes();
            }
        }
        let width = usize::from(elem);
        let lanes = if replicate {
            1
        } else {
            usize::from(bytes) / width
        };
        let n = usize::from(count);
        for i in 0..lanes * n {
            let (reg, index) = if interleaved {
                (i % n, i / n)
            } else {
                (i / lanes, i % lanes)
            };
            let pos = start + index * width;
            let buf = &mut values[reg];
            self.access(
                addr,
                if load {
                    AccessKind::Read
                } else {
                    AccessKind::Write
                },
                &mut buf[pos..pos + width],
            )?;
            addr = addr.wrapping_add(elem.into());
            if replicate {
                for off in (width..usize::from(bytes)).step_by(width) {
                    buf.copy_within(0..width, off);
                }
            }
        }
        if load {
            for (buf, r) in values.into_iter().zip(regs()) {
                self.cpu.v[r] = u128::from_le_bytes(buf);
            }
        }
        if let Some(r) = post {
            let next = if r == 31 {
                addr
            } else {
                base.wrapping_add(self.cpu.reg(r, false))
            };
            self.cpu.put(rn, true, next);
        }
        Ok(())
    }
}
