//! EL0/EL1 architectural snapshot. Cache entries and host handles are never guest state.

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Pstate {
    /// NZCV and DAIF are stored as unshifted nibbles.
    pub nzcv: u8,
    pub daif: u8,
    pub el: u8,
    pub spsel: bool,
}

impl Default for Pstate {
    fn default() -> Self {
        Self {
            nzcv: 0,
            daif: 15,
            el: 1,
            spsel: true,
        }
    }
}

impl Pstate {
    pub(crate) fn saved(self) -> u64 {
        (u64::from(self.nzcv & 15) << 28)
            | (u64::from(self.daif & 15) << 6)
            | (u64::from(self.el) << 2)
            | self.spsel as u64
    }

    pub(crate) fn restore(s: u64) -> Option<Self> {
        matches!(s & 31, 0 | 4 | 5).then_some(Self {
            nzcv: (s >> 28) as u8 & 15,
            daif: (s >> 6) as u8 & 15,
            el: (s >> 2) as u8 & 1,
            spsel: s & 1 != 0,
        })
    }

    pub(crate) fn holds(self, cond: u8) -> bool {
        let [n, z, c, v] = [8, 4, 2, 1].map(|bit| self.nzcv & bit != 0);
        let result = match cond >> 1 {
            0 => z,
            1 => c,
            2 => n,
            3 => v,
            4 => c && !z,
            5 => n == v,
            6 => n == v && !z,
            _ => true,
        };
        result ^ (cond & 1 != 0 && cond != 15)
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SystemRegisters {
    pub sctlr_el1: u64,
    pub tcr_el1: u64,
    pub ttbr0_el1: u64,
    pub ttbr1_el1: u64,
    pub mair_el1: u64,
    pub vbar_el1: u64,
    pub esr_el1: u64,
    pub far_el1: u64,
    pub elr_el1: u64,
    pub spsr_el1: u64,
    pub cpacr_el1: u64,
    pub tpidr_el0: u64,
    pub tpidrro_el0: u64,
    pub tpidr_el1: u64,
    pub cntfrq_el0: u64,
    pub cntkctl_el1: u64,
}

impl SystemRegisters {
    pub(crate) fn tbi(&self, upper: bool, instruction: bool) -> bool {
        let tcr = self.tcr_el1 >> u32::from(upper);
        tcr & (1 << 37) != 0 && (!instruction || tcr & (1 << 51) == 0)
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PauthKeys {
    pub ia: u128,
    pub ib: u128,
    pub da: u128,
    pub db: u128,
    pub ga: u128,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CpuState {
    pub x: [u64; 31],
    pub sp_el0: u64,
    pub sp_el1: u64,
    pub pc: u64,
    pub pstate: Pstate,
    /// Live PSTATE bits, independent of the saved SPSR_EL1 copy.
    pub pan: bool,
    pub uao: bool,
    pub dit: bool,
    pub ssbs: bool,
    pub v: [u128; 32],
    pub fpcr: u32,
    pub fpsr: u32,
    pub sys: SystemRegisters,
    pub keys: PauthKeys,
    pub system_state: SystemState,
}

impl CpuState {
    pub(crate) fn saved_pstate(&self) -> u64 {
        self.pstate.saved()
            | (u64::from(self.ssbs) << 12)
            | (u64::from(self.pan) << 22)
            | (u64::from(self.uao) << 23)
            | (u64::from(self.dit) << 24)
    }

    pub fn sp(&self) -> u64 {
        if self.pstate.el == 1 && self.pstate.spsel {
            self.sp_el1
        } else {
            self.sp_el0
        }
    }

    pub(crate) fn reg(&self, r: u8, sp: bool) -> u64 {
        if r != 31 {
            self.x[r as usize]
        } else if sp {
            self.sp()
        } else {
            0
        }
    }

    pub(crate) fn put(&mut self, r: u8, sp: bool, value: u64) {
        if r != 31 {
            self.x[r as usize] = value;
        } else if sp {
            if self.pstate.el == 1 && self.pstate.spsel {
                self.sp_el1 = value;
            } else {
                self.sp_el0 = value;
            }
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Arm64CpuProfile {
    #[default]
    Default,
    Vmapple,
}

impl Arm64CpuProfile {
    pub(crate) fn id(self, id: u16, policy: crate::PauthPolicy) -> Option<u64> {
        if self == Self::Default {
            return None;
        }
        Some(match id {
            0xc028 => (0xf << 36) | 6,
            0xc030 => 0x0021_1120,
            0xc031 if policy == crate::PauthPolicy::FullQarma5 => 0x0000_0010_0120_0011,
            0xc031 => 0x0000_0010_1020_0101,
            0xc038 => 0x0f10_0022,
            0xc039 => 0x0020_1000,
            // PFR0, PFR1 and MMFR2 already match the default profile.
            _ => return None,
        })
    }
}

pub(crate) const DCZ_BS: u64 = 4;

/// Per-PE extensions outside the fixed v1/v2 CPU snapshot layout.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SystemState {
    pub csselr_el1: u64,
    pub contextidr_el1: u64,
    pub par_el1: u64,
    pub actlr_el1: u64,
    pub afsr0_el1: u64,
    pub afsr1_el1: u64,
    pub amair_el1: u64,
    pub mdscr_el1: u64,
}

impl SystemState {
    pub(crate) fn identification(&self, id: u16, vcpu: u16, dzp: bool) -> Option<u64> {
        Some(match id {
            0xc000 => 0x000f_0000, // synthetic core, architecture from ID registers
            0xc005 => 0x8000_0000 | crate::gic::state::vcpu_mpidr(usize::from(vcpu)),
            0xc006 => 0,
            0xd801 => 0x8444_c004, // 64-byte lines, PIPT
            0xd807 => DCZ_BS | (u64::from(dzp) << 4),
            0xc801 => (1 << 24) | 4, // single unified L1
            0xc800 if self.csselr_el1 == 0 => (63 << 13) | (7 << 3) | 2,
            0xc800 => 0,
            0xc020 => (1 << 24) | (1 << 20) | (1 << 16) | 0x11, // GIC, AdvSIMD+FP16, EL1/0 AArch64
            0xc030 => 0x0021_1120, // AES+PMULL, SHA1, SHA2, CRC32, FEAT_LSE
            0xc038 => 0x0f10_0025, // 4K/16K, 16-bit ASIDs, 48-bit PA
            0xc021 | 0xc028 | 0xc031 | 0xc039 | 0xc03a => 0,
            _ => return None,
        })
    }
}

/// Per-PE programming state, separate from the fixed v3 SystemState wire layout.
#[derive(Default)]
pub(crate) struct DebugRegisters {
    breakpoints: [[u64; 2]; 6],
    watchpoints: [[u64; 2]; 4],
    pub pmccfiltr_el0: u64,
}

impl DebugRegisters {
    pub fn access(&mut self, id: u16, write: Option<u64>) -> Option<u64> {
        let index = usize::from((id >> 3) & 15);
        let pair = match id & 6 {
            4 => self.breakpoints.get_mut(index)?,
            6 => self.watchpoints.get_mut(index)?,
            _ => return None,
        };
        let control = usize::from(id & 1);
        if let Some(value) = write {
            // Preserve the diagnostic exit on unsupported enabled comparators.
            if control == 1 && value & 1 != 0 && !Self::valid_bas(id, pair[0], value) {
                return None;
            }
            pair[control] = if control == 0 {
                crate::decode::sign(value & !3, 49)
            } else {
                value & 0xffff_ffff
            };
        }
        Some(pair[control])
    }

    // Arm DDI 0601, DBGBCR.BAS and DBGWCR.BAS. Disabled controls can be staged freely.
    fn valid_bas(id: u16, address: u64, value: u64) -> bool {
        let bas = (value >> 5) as u8;
        if id & 2 == 0 {
            return matches!(bas & 15, 3 | 12 | 15);
        }
        let mask = if address & 4 != 0 { bas & 15 } else { bas };
        mask != 0 && mask.count_ones() + mask.leading_zeros() + mask.trailing_zeros() == 8
    }
}
