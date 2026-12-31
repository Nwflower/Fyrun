use crate::interp::Trap;
use crate::{AccessKind, AtomicInsn, AtomicOp, ExclusiveInsn, Interpreter, Platform};
use fyrun_types::{BusAccessResult, Gpa};

impl<P: Platform> Interpreter<P> {
    fn translate_aligned_ram(
        &mut self,
        addr: u64,
        kind: AccessKind,
        bytes: u8,
    ) -> Result<u64, Trap> {
        if addr & (u64::from(bytes) - 1) != 0 {
            return Err(Trap::abort(kind, addr, 0x21));
        }
        let (pa, remaining) = self.translate(addr, kind, false)?;
        if remaining < usize::from(bytes) {
            return Err(Trap::abort(kind, addr, 0x21));
        }
        // Reject non-RAM MMIO targets before performing any read or write.
        if !self.platform.is_ram_pa(Gpa(pa), usize::from(bytes)) {
            return Err(Trap::abort(kind, addr, 0x10));
        }
        Ok(pa)
    }

    pub(crate) fn exclusive(&mut self, insn: ExclusiveInsn) -> Result<(), Trap> {
        let addr = self.checked_base(insn.rn)?;
        let monitor = self
            .platform
            .exclusive_monitor()
            .cloned()
            .unwrap_or_else(|| self.local_monitor.clone());
        let mask = if insn.bytes == 8 {
            u64::MAX
        } else {
            (1u64 << (u32::from(insn.bytes) * 8)) - 1
        };
        if insn.load {
            let pa = self.translate_aligned_ram(addr, AccessKind::Read, insn.bytes)?;
            let loaded = monitor.record_with(
                usize::from(self.vcpu),
                pa,
                u64::from(insn.bytes),
                || {
                    let mut buf = [0u8; 8];
                    let s = self.bus_read(pa, &mut buf[..usize::from(insn.bytes)])?;
                    if s != BusAccessResult::Handled {
                        return Err(Trap::abort(AccessKind::Read, addr, 0x10));
                    }
                    Ok(u64::from_le_bytes(buf) & mask)
                },
            )??;
            self.cpu.put(insn.rt, false, loaded);
            return Ok(());
        }
        let pa = self.translate_aligned_ram(addr, AccessKind::Write, insn.bytes)?;
        let desired = self.cpu.reg(insn.rt, false) & mask;
        let committed = monitor.try_store(
            usize::from(self.vcpu),
            pa,
            u64::from(insn.bytes),
            |expected| {
                if let Some(old) = self.platform.atomic_ram(
                    Gpa(pa),
                    AtomicOp::Cas,
                    desired,
                    expected,
                    insn.bytes,
                )? {
                    let success = (old & mask) == (expected & mask);
                    if success {
                        self.writes.record(pa, insn.bytes.into());
                    }
                    return Ok(success);
                }
                let mut cur_buf = [0u8; 8];
                let rs = self.bus_read(pa, &mut cur_buf[..usize::from(insn.bytes)])?;
                if rs != BusAccessResult::Handled {
                    return Err(Trap::abort(AccessKind::Read, addr, 0x10));
                }
                if (u64::from_le_bytes(cur_buf) & mask) != (expected & mask) {
                    return Ok(false);
                }
                let bytes = desired.to_le_bytes();
                let ws = self.bus_write(pa, &bytes[..usize::from(insn.bytes)])?;
                if ws != BusAccessResult::Handled {
                    return Err(Trap::abort(AccessKind::Write, addr, 0x10));
                }
                Ok(true)
            },
        )??;
        self.cpu.put(insn.rs, false, u64::from(!committed));
        Ok(())
    }

    pub(crate) fn atomic(&mut self, insn: AtomicInsn) -> Result<(), Trap> {
        let addr = self.checked_base(insn.rn)?;
        let pa = self.translate_aligned_ram(addr, AccessKind::Write, insn.bytes)?;
        let (operand, compare) = if insn.op == AtomicOp::Cas {
            // A64 CAS Rs, Rt, [Rn]: Rs holds expected compare (and receives old), Rt holds new.
            (self.cpu.reg(insn.rt, false), self.cpu.reg(insn.rs, false))
        } else {
            (self.cpu.reg(insn.rs, false), self.cpu.reg(insn.rt, false))
        };
        let monitor = self
            .platform
            .exclusive_monitor()
            .cloned()
            .unwrap_or_else(|| self.local_monitor.clone());
        let mask = if insn.bytes == 8 {
            u64::MAX
        } else {
            (1u64 << (u32::from(insn.bytes) * 8)) - 1
        };
        // Serialize BOTH hardware-atomic and fallback LSE RMWs under the monitor lock so
        // memory mutation and sibling reservation invalidation cannot suffer ABA races.
        let old = monitor.with_atomic(pa, u64::from(insn.bytes), || {
            if let Some(prev) =
                self.platform
                    .atomic_ram(Gpa(pa), insn.op, operand, compare, insn.bytes)?
            {
                if insn.op != AtomicOp::Cas || prev & mask == compare & mask {
                    self.writes.record(pa, insn.bytes.into());
                }
                return Ok(prev);
            }
            let mut buf = [0u8; 8];
            let status = self.bus_read(pa, &mut buf[..usize::from(insn.bytes)])?;
            if status != BusAccessResult::Handled {
                return Err(Trap::abort(AccessKind::Read, addr, 0x10));
            }
            let current = u64::from_le_bytes(buf) & mask;
            let (write_needed, next) = if insn.op == AtomicOp::Cas {
                if current == (compare & mask) {
                    (true, operand & mask)
                } else {
                    (false, current)
                }
            } else {
                (
                    true,
                    crate::atomic::compute_lse(insn.op, current, operand, insn.bytes).1,
                )
            };
            if write_needed {
                let wbuf = next.to_le_bytes();
                let ws = self.bus_write(pa, &wbuf[..usize::from(insn.bytes)])?;
                if ws != BusAccessResult::Handled {
                    return Err(Trap::abort(AccessKind::Write, addr, 0x10));
                }
            }
            Ok(current)
        })??;
        if insn.op == AtomicOp::Cas {
            self.cpu.put(insn.rs, false, old);
        } else {
            self.cpu.put(insn.rt, false, old);
        }
        Ok(())
    }
    pub(crate) fn atomic_extrema(
        &mut self,
        [rs, rt, rn]: [u8; 3],
        bytes: u8,
        signed: bool,
        min: bool,
        acquire: bool,
        release: bool,
    ) -> Result<(), Trap> {
        use std::sync::atomic::{Ordering, fence};
        let addr = self.checked_base(rn)?;
        let pa = self.translate_aligned_ram(addr, AccessKind::Write, bytes)?;
        let monitor = self
            .platform
            .exclusive_monitor()
            .cloned()
            .unwrap_or_else(|| self.local_monitor.clone());
        let mask = crate::decode::ones(bytes * 8);
        let operand = self.cpu.reg(rs, false) & mask;
        // Flipping the sign bit maps signed order to unsigned order at this width.
        let bias = u64::from(signed) << (bytes * 8 - 1);
        if release {
            fence(Ordering::Release);
        }
        let old = monitor.with_atomic(pa, bytes.into(), || {
            let len = usize::from(bytes);
            let mut current = self.read_atomic_value(pa, addr, len)? as u64;
            loop {
                let smaller = (operand ^ bias) < (current ^ bias);
                let next = if smaller == min { operand } else { current };
                // A sibling can issue a native RMW outside the interpreter's lock.
                match self
                    .platform
                    .atomic_ram(Gpa(pa), AtomicOp::Cas, next, current, bytes)?
                {
                    Some(prev) if prev & mask != current => {
                        current = prev & mask;
                        continue;
                    }
                    Some(_) => self.writes.record(pa, len),
                    None => {
                        if self.bus_write(pa, &next.to_le_bytes()[..len])?
                            != BusAccessResult::Handled
                        {
                            return Err(Trap::abort(AccessKind::Write, addr, 0x10));
                        }
                    }
                }
                return Ok(current);
            }
        })??;
        if acquire {
            fence(Ordering::Acquire);
        }
        self.cpu.put(rt, false, old);
        Ok(())
    }

    fn read_atomic_value(&mut self, pa: u64, addr: u64, len: usize) -> Result<u128, Trap> {
        let mut buf = [0; 16];
        if self.bus_read(pa, &mut buf[..len])? != BusAccessResult::Handled {
            return Err(Trap::abort(AccessKind::Read, addr, 0x10));
        }
        Ok(u128::from_le_bytes(buf))
    }

    pub(crate) fn atomic_pair(&mut self, p: crate::Pair) -> Result<(), Trap> {
        use crate::PairKind::*;
        let addr = self.checked_base(p.rn)?;
        let kind = if p.kind == Load {
            AccessKind::Read
        } else {
            AccessKind::Write
        };
        let pa = self.translate_aligned_ram(addr, kind, p.bytes)?;
        let len = usize::from(p.bytes);
        let size = u64::from(p.bytes);
        let bits = p.bytes * 4;
        let mask = crate::decode::ones(bits);
        let id = usize::from(self.vcpu);
        let monitor = self
            .platform
            .exclusive_monitor()
            .cloned()
            .unwrap_or_else(|| self.local_monitor.clone());
        let pack = |lo, hi| {
            u128::from(self.cpu.reg(lo, false) & mask)
                | (u128::from(self.cpu.reg(hi, false) & mask) << bits)
        };
        let desired = pack(p.rt, p.rt2);
        let write = |vm: &mut Self| -> Result<(), Trap> {
            if vm.bus_write(pa, &desired.to_le_bytes()[..len])? != BusAccessResult::Handled {
                return Err(Trap::abort(AccessKind::Write, addr, 0x10));
            }
            Ok(())
        };
        let no_cx16 = || {
            Trap::Host(fyrun_types::VmmError::Unsupported(
                "128-bit SMP pair atomic requires host CMPXCHG16B",
            ))
        };
        // The shared reservation records the low 64 bits. Its per-vCPU companion
        // holds the other half, sampled inside the same critical section.
        let (lo, hi, old) = match p.kind {
            Load => {
                let mut value = 0;
                monitor.record_with(id, pa, size, || {
                    value = self.read_atomic_value(pa, addr, len)?;
                    Ok::<_, Trap>(value as u64)
                })??;
                self.pair_high = (value >> 64) as u64;
                (p.rt, p.rt2, value)
            }
            Store => {
                let stored = monitor.try_store(id, pa, size, |low| {
                    let expected = u128::from(low) | (u128::from(self.pair_high) << 64);
                    if let Some(prev) =
                        self.platform
                            .cas_pair_ram(Gpa(pa), expected, desired, p.bytes)?
                    {
                        let ok = prev == expected;
                        if ok {
                            self.writes.record(pa, len);
                        }
                        return Ok::<_, Trap>(ok);
                    }
                    if self.platform.is_smp() && len == 16 {
                        return Err(no_cx16());
                    }
                    if self.read_atomic_value(pa, addr, len)? != expected {
                        return Ok::<_, Trap>(false);
                    }
                    write(self)?;
                    Ok(true)
                })??;
                self.cpu.put(p.rs, false, u64::from(!stored));
                return Ok(());
            }
            Cas => {
                let expected = pack(p.rs, p.rs + 1);
                let old = monitor.with_atomic(pa, size, || {
                    if let Some(prev) =
                        self.platform
                            .cas_pair_ram(Gpa(pa), expected, desired, p.bytes)?
                    {
                        if prev == expected {
                            self.writes.record(pa, len);
                        }
                        return Ok::<_, Trap>(prev);
                    }
                    if self.platform.is_smp() && len == 16 {
                        return Err(no_cx16());
                    }
                    let old = self.read_atomic_value(pa, addr, len)?;
                    if old == expected {
                        write(self)?;
                    }
                    Ok::<_, Trap>(old)
                })??;
                (p.rs, p.rs + 1, old)
            }
        };
        self.cpu.put(lo, false, old as u64 & mask);
        self.cpu.put(hi, false, (old >> bits) as u64);
        Ok(())
    }
}
