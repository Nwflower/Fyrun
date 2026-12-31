//! OS-agnostic hypervisor capability, doorbell, MSI-X, GSI, and vCPU contracts (`contracts-v1.2`).

use serde::{Deserialize, Serialize};

use crate::{Gpa, GuestArch, VmmError};

/// Single static CPUID leaf/subleaf policy entry (required by KVM `KVM_SET_CPUID2` and WHP).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CpuidEntry {
    pub leaf: u32,
    pub subleaf: u32,
    pub eax: u32,
    pub ebx: u32,
    pub ecx: u32,
    pub edx: u32,
}

/// Partition creation parameters passed to WHP/KVM/Mock hypervisor builders.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct VmConfig {
    pub arch: GuestArch,
    pub vcpu_count: u16,
    pub enable_x2apic: bool,
    pub intercept_msr_gp: bool,
    /// Optional static CPUID policy table installed at vCPU/VM creation (`KVM_SET_CPUID2` / WHP).
    pub cpuid_policy: Vec<CpuidEntry>,
}

/// Probed host hypervisor capabilities and verified platform quirks (E001, P001–P003, P008).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct HypervisorCaps {
    pub local_apic_emulation: bool,
    pub x2apic_emulation: bool,
    pub dirty_page_tracking: bool,
    /// Dynamic Win11 `WHvAdviseGpaRange` or Linux `KVM_PRE_FAULT_MEMORY` support.
    pub async_gpa_prefault: bool,
    /// Dynamic Win11 `WHvMapGpaRange2` support.
    pub map_gpa_range2: bool,
    /// Dynamic Win11 `WHvResetPartition` support.
    pub reset_partition: bool,
    /// Verified per-host probe of `WHvX64RegisterTscDeadline` (refused on Win10 19045 Intel & AMD).
    pub tsc_deadline_supported: bool,
    /// True on Win10 1904x where `WinHvPlatform.dll` FailFasts on duplicate doorbell match tuples.
    pub doorbell_unique_match_only: bool,
    /// True when in-kernel split irqchip / irqfd routing is active.
    pub split_irqchip: bool,
    pub max_vcpus: u32,
}

/// OS event/notification handle signaled when a hardware doorbell or irqfd fires.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NotifierHandle {
    WindowsEvent(usize),
    LinuxEventFd(i32),
    Mock(u64),
}

/// Opaque token identifying a registered hardware doorbell for explicit unregistration.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct DoorbellToken(pub u64);

/// Opaque token identifying a registered `irqfd` / interrupt event route.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct IrqFdToken(pub u64);

/// Descriptor for registering a hardware-accelerated doorbell event.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DoorbellMatch {
    pub gpa: Gpa,
    pub length: u32,
    pub match_value: Option<u64>,
}

impl DoorbellMatch {
    /// Returns the `(length, match_value)` collision key checked under Win10 `P001`.
    pub const fn win10_collision_key(self) -> (u32, Option<u64>) {
        (self.length, self.match_value)
    }
}

/// MSI/MSI-X message payload delivered directly to the in-kernel APIC/irqchip.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct MsiMessage {
    pub address: u64,
    pub data: u32,
}

/// Target of a GSI route entry installed via `HypervisorVm::set_gsi_routes`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum GsiTarget {
    Msi(MsiMessage),
    IoapicPin {
        pin: u8,
        vector: u8,
        level_triggered: bool,
    },
}

/// One GSI routing entry (required by KVM split irqchip EOI exits and `irqfd` delivery).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct GsiRoute {
    pub gsi: u32,
    pub target: GsiTarget,
}

/// Direction of a guest port I/O or MMIO access.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum IoDirection {
    Read,
    Write,
}

/// Guest x86 I/O port exit payload.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct IoAccess {
    pub port: u16,
    pub size: u8,
    pub direction: IoDirection,
    pub data: u32,
    pub instruction_len: u8,
}

/// Guest MMIO exit payload.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct MmioAccess {
    pub gpa: Gpa,
    pub size: u8,
    pub direction: IoDirection,
    pub data: u64,
    pub instruction_len: u8,
}

/// Intercepted CPUID exit state.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CpuidExit {
    pub leaf: u32,
    pub subleaf: u32,
    pub instruction_len: u8,
}

/// Intercepted MSR access exit state.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct MsrExit {
    pub index: u32,
    pub is_write: bool,
    pub value: u64,
    pub instruction_len: u8,
}

/// Platform-neutral vCPU exit classification shared by WHP, KVM, and mock backends.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum VcpuExitReason {
    IoPort(IoAccess),
    Mmio(MmioAccess),
    Cpuid(CpuidExit),
    Msr(MsrExit),
    IoapicEoi { vector: u8 },
    InterruptWindow,
    Sipi { vector: u8 },
    Halt,
    Shutdown,
    Canceled,
    Exception { vector: u8, error_code: Option<u32> },
    Unknown(u32),
}

/// Action returned by the machine dispatch loop after servicing a vCPU exit.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum VcpuRunControl {
    Continue,
    Stop,
    Reboot,
    Shutdown,
}

/// Structured result written back to the hypervisor before re-entering the guest.
///
/// **RIP ownership rule**: The hypervisor backend owns RIP advancement and emulation writeback.
/// - `Continue` completes the current exit (advancing RIP / committing write for IO, MMIO, and
///   MSR writes, and re-entering without advancing RIP for `Halt`, `Canceled`, `IoapicEoi`,
///   `InterruptWindow`, and `Sipi`).
/// - `IoRead`, `MmioRead`, `CpuidResult`, and `MsrRead` commit their read payload using the
///   exit's exact width and advance RIP once inside the backend.
/// - `InjectException` delivers an architectural exception (e.g. `#GP` on unknown MSR, P003)
///   without advancing RIP past the faulting instruction.
/// - `InjectInterrupt` injects an external interrupt vector without advancing RIP (used on
///   `InterruptWindow` exits, where instruction length is 0).
/// - `Control(..)` commits/retires a completed IO/MMIO/MSR write (advancing RIP so a subsequent
///   resume or snapshot does not replay the device side effect) before returning the control
///   action; on a read exit, `Control(..)` leaves RIP unchanged so the read is not skipped.
/// - `AdvanceRip(n)` is reserved for custom non-emulated exits where the handler owns RIP.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum ExitCompletion {
    Continue,
    AdvanceRip(u8),
    IoRead {
        value: u32,
    },
    MmioRead {
        value: u64,
    },
    CpuidResult {
        eax: u32,
        ebx: u32,
        ecx: u32,
        edx: u32,
    },
    MsrRead {
        value: u64,
    },
    InjectException {
        vector: u8,
        error_code: Option<u32>,
        payload: u64,
    },
    InjectInterrupt {
        vector: u8,
    },
    Control(VcpuRunControl),
}

/// Synchronous, lock-free exit callback invoked on the owning vCPU thread.
pub trait VcpuExitHandler: Send + Sync {
    fn on_exit(&self, vcpu_id: u32, exit: VcpuExitReason) -> Result<ExitCompletion, VmmError>;
}

/// Core x86-64 general-purpose registers + RIP/RFLAGS.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct X86CoreRegs {
    pub rax: u64,
    pub rbx: u64,
    pub rcx: u64,
    pub rdx: u64,
    pub rsi: u64,
    pub rdi: u64,
    pub rbp: u64,
    pub rsp: u64,
    pub r8: u64,
    pub r9: u64,
    pub r10: u64,
    pub r11: u64,
    pub r12: u64,
    pub r13: u64,
    pub r14: u64,
    pub r15: u64,
    pub rip: u64,
    pub rflags: u64,
}

/// Architectural x86 segment register descriptor (matches WHP & KVM `kvm_segment`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct X86SegmentReg {
    pub base: u64,
    pub limit: u32,
    pub selector: u16,
    /// Packed x86 access-rights / attributes bits (Type, S, DPL, P, AVL, L, D/B, G).
    pub attributes: u16,
}

/// Architectural x86 descriptor table register (`GDTR` / `IDTR`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct X86TableReg {
    pub base: u64,
    pub limit: u16,
}

/// Special/system x86-64 registers required for Linux direct boot, UEFI reset, AP init, and VMState.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct X86SpecialRegs {
    pub cs: X86SegmentReg,
    pub ds: X86SegmentReg,
    pub es: X86SegmentReg,
    pub fs: X86SegmentReg,
    pub gs: X86SegmentReg,
    pub ss: X86SegmentReg,
    pub ldtr: X86SegmentReg,
    pub tr: X86SegmentReg,
    pub gdtr: X86TableReg,
    pub idtr: X86TableReg,
    pub cr0: u64,
    pub cr2: u64,
    pub cr3: u64,
    pub cr4: u64,
    pub cr8: u64,
    pub efer: u64,
    pub xcr0: u64,
    pub apic_base: u64,
}

/// Single x86 Model-Specific Register index/value pair.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct MsrEntry {
    pub index: u32,
    pub value: u64,
}

/// Architectural x86 vCPU activity / MP state (required for AP wait-for-SIPI init and VMState).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum X86VcpuRunState {
    #[default]
    Runnable,
    Halted,
    WaitForSipi,
    WaitForInit,
}

/// Architectural pending interrupt/exception delivery state for live injection and VMState.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum X86PendingEvent {
    #[default]
    None,
    Interrupt {
        vector: u8,
    },
    Nmi,
    Exception {
        vector: u8,
        error_code: Option<u32>,
        payload: u64,
    },
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn win10_collision_key_ignores_gpa_per_p001() {
        let a = DoorbellMatch {
            gpa: Gpa(0x4000_0000),
            length: 4,
            match_value: Some(0),
        };
        let b = DoorbellMatch {
            gpa: Gpa(0x4000_4000),
            length: 4,
            match_value: Some(0),
        };
        assert_eq!(a.win10_collision_key(), b.win10_collision_key());
    }
}
