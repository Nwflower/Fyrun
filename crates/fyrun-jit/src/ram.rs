//! Bind a borrowed RAM window to the native code cache and fast TLB.
pub use fyrun_arm64::native::{JitPlatform, LeasedRam, Ram, Window};

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) struct CodeWindows {
    pub primary: Window,
    pub secondary: Option<Window>,
}

impl CodeWindows {
    pub fn new(ram: &Ram<'_>, firmware: Option<&Ram<'_>>) -> Self {
        Self {
            primary: ram.window(),
            secondary: firmware
                .map(Ram::window)
                .or_else(|| ram.extra_code_window()),
        }
    }

    pub fn contains_fetch(self, pa: u64) -> bool {
        self.primary.index(pa, 4).is_some()
            || self.secondary.is_some_and(|w| w.index(pa, 4).is_some())
    }
}

/// The host addresses are valid only while the corresponding RAM is pinned.
pub(super) trait RamExt {
    fn extra_code_window(&self) -> Option<Window>;
    fn pointer(&mut self) -> *mut u8;
    fn extra_code_pointer(&self, firmware: Option<&mut Ram<'_>>) -> Option<usize>;
}

impl RamExt for Ram<'_> {
    fn extra_code_window(&self) -> Option<Window> {
        match self {
            Self::DualLease { code, .. } => Some(Ram::Lease(code).window()),
            Self::Slice(_, _) | Self::Lease(_) => None,
        }
    }
    fn pointer(&mut self) -> *mut u8 {
        match self {
            Self::Slice(_, data) => data.as_mut_ptr(),
            Self::Lease(l) | Self::DualLease { ram: l, .. } => l.host_ptr(),
        }
    }
    fn extra_code_pointer(&self, firmware: Option<&mut Ram<'_>>) -> Option<usize> {
        if let Some(fw) = firmware {
            return Some(fw.pointer() as usize);
        }
        match self {
            Self::DualLease { code, .. } => Some(code.host_ptr() as usize),
            Self::Slice(_, _) | Self::Lease(_) => None,
        }
    }
}
