use vmm_contracts::VmmError;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AccessKind {
    Fetch,
    Read,
    Write,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TranslationMode {
    Uncached,
    SoftTlb,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExitReason {
    Budget,
    Wfi,
    SystemOff,
    SystemReset,
    CpuOff,
    Hvc(u16),
    Unimplemented(u32),
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HvcOutcome {
    Continue,
    SystemOff,
    SystemReset,
    CpuOff,
    Wfi,
    Exit,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StepOutcome {
    Retired,
    Exception,
    Exit(ExitReason),
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RunOutcome {
    pub reason: ExitReason,
    pub steps: u64,
    pub retired: u64,
}
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ExecutionStats {
    pub retired: u64,
    pub exceptions: u64,
    pub tlb_hits: u64,
    pub tlb_refills: u64,
    pub tlb_invalidations: u64,
    pub data_hits: u64,
    pub data_refills: u64,
    pub walks: u64,
}

pub(crate) enum Trap {
    Host(VmmError),
    Sync { ec: u8, iss: u32, far: Option<u64> },
    Unsupported(u32),
}
impl From<VmmError> for Trap {
    fn from(err: VmmError) -> Self {
        Self::Host(err)
    }
}
impl Trap {
    pub(crate) fn sync(ec: u8) -> Self {
        Self::Sync {
            ec,
            iss: 0,
            far: None,
        }
    }
    pub(crate) fn abort(kind: AccessKind, addr: u64, fsc: u8) -> Self {
        Self::Sync {
            ec: if kind == AccessKind::Fetch {
                0x20
            } else {
                0x24
            },
            iss: u32::from(fsc) | (u32::from(kind == AccessKind::Write) << 6),
            far: Some(addr),
        }
    }
}
