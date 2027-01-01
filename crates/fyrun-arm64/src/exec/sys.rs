//! System register numbers are op0:op1:CRn:CRm:op2 (bits 20..5).
use crate::interp::Trap;
use crate::{AccessKind, Interpreter, Platform};

/// M and WXN affect translation or cached execute permissions. Other bits
/// are checked at execution time or specialize the native block context.
pub const SCTLR_TLB_MASK: u64 = 1 | (1 << 19);

impl<P: Platform> Interpreter<P> {
    pub fn system_state(&self) -> &crate::SystemState {
        &self.cpu.system_state
    }

    pub(crate) fn system(&mut self, read: bool, id: u16, rt: u8, word: u32) -> Result<(), Trap> {
        let user = self.cpu.pstate.el == 0;
        // 26B131 XNU error dump at 0xfffffe000a8496e0. No pending errors.
        if matches!(id, 0xf780 | 0xdfc0 | 0xdfc8 | 0xdfd0 | 0xdf80 | 0xe780) {
            if !read || self.cpu.pstate.el != 1 {
                return Err(Trap::sync(0));
            }
            self.cpu.put(rt, false, 0);
            return Ok(());
        }
        if user {
            match id {
                // UNDEFINED probes for PAN, UAO, PMCR, debug claims and feature IDs.
                0xc213
                | 0xc214
                | 0xdce0
                | 0x83c6
                | 0x83ce
                | 0xc020..=0xc022
                | 0xc024
                | 0xc025
                | 0xc027..=0xc029
                | 0xc030..=0xc033
                | 0xc038..=0xc03c => return Err(Trap::sync(0)),
                0xda10 | 0xda11 | 0xda15 | 0xda16 | 0xda20 | 0xda21 | 0xde82 => {}
                0xdcf0 | 0x9808 | 0xd801 | 0xd807 | 0xdf00..=0xdf02 | 0xdf05 | 0xdf06 | 0xde83
                    if read => {}
                _ => return Err(Self::reg_trap(word)),
            }
        }
        if id == crate::arch::ISR_EL1 {
            if !read {
                return Err(Trap::sync(0));
            }
            let status = self.platform.isr_el1(self.vcpu)?;
            self.cpu.put(rt, false, status);
            return Ok(());
        }
        if matches!(id, 0xdf05 | 0xdf06) {
            if !read {
                return Err(Trap::sync(0));
            }
            if user && self.cpu.sys.cntkctl_el1 & u64::from(id & 3) == 0 {
                return Err(Self::reg_trap(word));
            }
            let count = self.platform.cntvct(self.vcpu, self.stats.retired)?;
            self.cpu.put(rt, false, count);
            return Ok(());
        }
        // MDSCR_EL1.TDCC traps EL0 DCC accesses even with an empty channel.
        if user && id == 0x9808 && self.cpu.system_state.mdscr_el1 & (1 << 12) != 0 {
            return Err(Self::reg_trap(word));
        }
        let sctlr = self.cpu.sys.sctlr_el1;
        let identification = self.cpu_profile.id(id, self.policy).or_else(|| match id {
            // ID_AA64DFR0_EL1.DoubleLock = 0xf denotes no OS Double Lock.
            0xc028 => Some(0xf << 36),
            // ID_AA64PFR2, ZFR0, SMFR0, FPFR0, DFR1, ISAR2/3, MMFR3/4: none of these extensions
            // are implemented. Keep the same privilege and RO checks as PFR1.
            0xc022 | 0xc024 | 0xc025 | 0xc027 | 0xc029 | 0xc032 | 0xc033 | 0xc03b | 0xc03c => {
                Some(0)
            }
            _ => {
                self.cpu
                    .system_state
                    .identification(id, self.vcpu, user && sctlr & (1 << 14) == 0)
            }
        });
        if let Some(value) = identification {
            if !read {
                return Err(Trap::sync(0));
            }
            if user && id == 0xd801 && sctlr & (1 << 15) == 0 {
                return Err(Self::reg_trap(word));
            }
            self.cpu.put(rt, false, value);
            return Ok(());
        }
        if id == 0xdf01 {
            if !read {
                return Err(Trap::sync(0));
            }
            if user && self.cpu.sys.cntkctl_el1 & 1 == 0 {
                return Err(Self::reg_trap(word));
            }
        }
        let val = self.cpu.reg(rt, false);
        let field = match id {
            0xc214 => Some((&mut self.cpu.uao, 23)),
            0xda15 => Some((&mut self.cpu.dit, 24)),
            0xda16 => Some((&mut self.cpu.ssbs, 12)),
            _ => None,
        };
        if let Some((bit, shift)) = field {
            if read {
                let value = u64::from(*bit) << shift;
                self.cpu.put(rt, false, value);
            } else {
                *bit = val & (1 << shift) != 0;
            }
            return Ok(());
        }
        if id != 0xdf00 && id != 0xdf02 {
            if read {
                if let Some(value) = self.platform.sysreg_read(self.vcpu, id)? {
                    self.cpu.put(rt, false, value);
                    return Ok(());
                }
            } else if self.platform.sysreg_write(self.vcpu, id, val)? {
                return Ok(());
            }
        }
        let sys = &mut self.cpu.sys;
        let mut flush = false;
        let result = match id {
            0xc213 => {
                if !read {
                    self.set_pan(val & (1 << 22) != 0);
                }
                u64::from(self.cpu.pan) << 22
            }
            // PMU counters and interrupts are absent. PMUSERENR reads as disabled.
            0xdce0..=0xdce3 | 0xdce5..=0xdce8 | 0xdcf0 | 0xdcf3 | 0xc4f1 | 0xc4f2 => 0,
            // Debug claims, authentication status, MDCCINT/MDCCSR, MVFR and AIDR.
            0x83c6 | 0x83ce | 0x83f6 | 0x8010 | 0x9808 | 0xc018..=0xc01a | 0xc807 => 0,
            0x8004..=0x802d if id & 4 != 0 => self
                .debug
                .access(id, (!read).then_some(val))
                .ok_or(Trap::Unsupported(word))?,
            0x8032 => 0,          // OSECCR_EL1, no exception catch.
            0xdce4 if !read => 0, // PMSWINC_EL0, no event counters.
            0xdce4 => return Err(Trap::sync(0)),
            0x809c => 0, // OSDLR_EL1 is RAZ/WI without FEAT_DoubleLock.
            0x8084 if !read => {
                self.os_lock = val & 1 != 0;
                0
            }
            // OSLSR_EL1.OSLM = 0b10, OSLK reflects OSLAR_EL1.OSLK.
            0x808c if read => 8 | (u64::from(self.os_lock) << 1),
            0x8084 | 0x808c => return Err(Trap::sync(0)),
            0xda10 => {
                if !read {
                    self.cpu.pstate.nzcv = (val >> 28) as u8 & 15;
                }
                self.cpu.pstate.saved() & 0xf000_0000
            }
            0xda11 => {
                if user && sys.sctlr_el1 & (1 << 9) == 0 {
                    return Err(Self::reg_trap(word));
                }
                if !read {
                    self.cpu.pstate.daif = (val >> 6) as u8 & 15;
                }
                self.cpu.pstate.saved() & 0x3c0
            }
            0xda20 => {
                self.check_fp()?;
                if !read {
                    // ARMv8 FPCR writable bits: AHP, DN, FZ, RMode, FZ16, IDE, IXE, UFE, OFE, DZE, IOE.
                    self.cpu.fpcr = (val as u32) & 0x07c8_9f00;
                }
                u64::from(self.cpu.fpcr)
            }
            0xda21 => {
                self.check_fp()?;
                if !read {
                    // ARMv8 FPSR writable bits: N, Z, C, V, QC, IDC, IXC, UFC, OFC, DZC, IOC.
                    self.cpu.fpsr = (val as u32) & 0xf800_009f;
                }
                u64::from(self.cpu.fpsr)
            }
            0xc212 if read => u64::from(self.cpu.pstate.el) << 2,
            0xc210 => {
                if !read {
                    self.cpu.pstate.spsel = val & 1 != 0;
                }
                self.cpu.pstate.spsel.into()
            }
            0xdf01 if read => self.platform.cntvct(self.vcpu, self.stats.retired)?,
            0xdf02 if read => {
                if user && sys.cntkctl_el1 & 2 == 0 {
                    return Err(Self::reg_trap(word));
                }
                self.platform.cntvct(self.vcpu, self.stats.retired)?
            }
            0xdf00 if read || !user => {
                if user && sys.cntkctl_el1 & 3 == 0 {
                    return Err(Self::reg_trap(word));
                }
                if read {
                    match self.platform.sysreg_read(self.vcpu, 0xdf00)? {
                        Some(value) => value,
                        None => sys.cntfrq_el0,
                    }
                } else {
                    if !self.platform.sysreg_write(self.vcpu, 0xdf00, val)? {
                        sys.cntfrq_el0 = val;
                    }
                    0
                }
            }
            0xc108..=0xc10b | 0xc110..=0xc113 | 0xc118..=0xc119 => {
                let keys = &mut self.cpu.keys;
                let key = match id & !1 {
                    0xc108 => &mut keys.ia,
                    0xc10a => &mut keys.ib,
                    0xc110 => &mut keys.da,
                    0xc112 => &mut keys.db,
                    _ => &mut keys.ga,
                };
                let shift = (id & 1) * 64;
                if !read {
                    *key = (*key & !(u128::from(u64::MAX) << shift)) | (u128::from(val) << shift);
                }
                (*key >> shift) as u64
            }
            _ => {
                let slot = match id {
                    0xdf7f => &mut self.debug.pmccfiltr_el0,
                    0xd000 => &mut self.cpu.system_state.csselr_el1,
                    0xc681 => &mut self.cpu.system_state.contextidr_el1,
                    0xc3a0 => &mut self.cpu.system_state.par_el1,
                    0xc081 => &mut self.cpu.system_state.actlr_el1,
                    0xc288 => &mut self.cpu.system_state.afsr0_el1,
                    0xc289 => &mut self.cpu.system_state.afsr1_el1,
                    0xc518 => &mut self.cpu.system_state.amair_el1,
                    0x8012 => &mut self.cpu.system_state.mdscr_el1,
                    0xc080 => &mut sys.sctlr_el1,
                    0xc082 => &mut sys.cpacr_el1,
                    0xc100 => &mut sys.ttbr0_el1,
                    0xc101 => &mut sys.ttbr1_el1,
                    0xc102 => &mut sys.tcr_el1,
                    0xc200 => &mut sys.spsr_el1,
                    0xc201 => &mut sys.elr_el1,
                    0xc208 if self.cpu.pstate.spsel => &mut self.cpu.sp_el0,
                    0xc290 => &mut sys.esr_el1,
                    0xc300 => &mut sys.far_el1,
                    0xc510 => &mut sys.mair_el1,
                    0xc600 => &mut sys.vbar_el1,
                    0xc684 => &mut sys.tpidr_el1,
                    0xde82 => &mut sys.tpidr_el0,
                    0xde83 if read || !user => &mut sys.tpidrro_el0,
                    0xc708 => &mut sys.cntkctl_el1,
                    0xc208 | 0xc212 | 0xde83 | 0xdf02 | 0xdf00 => return Err(Trap::sync(0)),
                    _ => return Err(Trap::Unsupported(word)),
                };
                if !read {
                    let old = *slot;
                    *slot = match id {
                        // PMCCFILTR.P/U only. PFR0 exposes neither EL2 nor EL3.
                        0xdf7f => val & 0xc000_0000,
                        0xc600 => val & !2047,
                        0xd000 => val & 15,
                        0xc681 | 0x8012 | 0xc288 | 0xc289 => val & 0xffff_ffff,
                        _ => val,
                    };
                    flush = match id {
                        0xc080 => (old ^ *slot) & SCTLR_TLB_MASK != 0,
                        0xc102 | 0xc510 => old != *slot,
                        _ => false,
                    };
                }
                *slot
            }
        };
        if read {
            self.cpu.put(rt, false, result);
        }
        if flush {
            self.invalidate_all();
        }
        Ok(())
    }

    pub(crate) fn instruction_cache(
        &mut self,
        kind: crate::IcKind,
        rt: u8,
        shareable: bool,
    ) -> Result<(), Trap> {
        let target = if kind == crate::IcKind::All {
            if self.cpu.pstate.el == 0 {
                return Err(Trap::sync(0));
            }
            None
        } else {
            let va = self.cpu.reg(rt, false);
            Some(self.translate(va, AccessKind::Read, false)?.0 & !4095)
        };
        self.local_ic = match target {
            Some(pa) => crate::interp::LocalIc::Page(pa),
            None => crate::interp::LocalIc::All,
        };
        if shareable && self.platform.is_smp() {
            self.platform.ic_broadcast(target);
        }
        Ok(())
    }

    pub(crate) fn data_cache(
        &mut self,
        rt: u8,
        invalidate_only: bool,
        word: u32,
    ) -> Result<(), Trap> {
        if self.cpu.pstate.el == 0 {
            if invalidate_only {
                return Err(Trap::sync(0));
            }
            if self.cpu.sys.sctlr_el1 & (1 << 26) == 0 {
                return Err(Self::reg_trap(word));
            }
        }
        // Guest RAM is coherent. Check the VA without issuing a data
        // transaction, and set CM and WnR on cache maintenance aborts.
        let va = self.cpu.reg(rt, false);
        let access = if invalidate_only {
            AccessKind::Write
        } else {
            AccessKind::Read
        };
        self.translate(va, access, false).map_err(|mut trap| {
            if let Trap::Sync { iss, .. } = &mut trap {
                *iss |= (1 << 8) | (1 << 6);
            }
            trap
        })?;
        Ok(())
    }

    pub(crate) fn reg_trap(word: u32) -> Trap {
        let iss = ((word >> 21) & 1)
            | ((word & 31) << 5)
            | ((word >> 7) & 0x1e)
            | ((word >> 2) & 0x3c00)
            | ((word >> 2) & 0x1c000)
            | ((word << 12) & 0xe0000)
            | ((word << 1) & 0x300000);
        Trap::Sync {
            ec: 0x18,
            iss,
            far: None,
        }
    }
}
