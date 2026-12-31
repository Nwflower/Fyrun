//! Cross-platform hypervisor trait facade and deterministic mock backend.
//!
//! Shared hypervisor facade implemented by `fyrun-hypervisor-whp` and `fyrun-hypervisor-kvm`.

mod mock;

use std::sync::Arc;

use fyrun_types::{
    DoorbellMatch, DoorbellToken, Gpa, GsiRoute, HostMapping, HypervisorCaps, IrqFdToken,
    MappingToken, MsiMessage, MsrEntry, NotifierHandle, VcpuExitHandler, VcpuRunControl, VmConfig,
    VmmError, X86CoreRegs, X86PendingEvent, X86SpecialRegs, X86VcpuRunState,
};

pub use mock::MockHypervisorVm;

/// Cross-thread handle allowing any thread to interrupt a live [`HypervisorVcpu::run`] call.
///
/// Cancellation is sticky when issued immediately before `run()` enters the hypervisor so a
/// concurrent cancel/entry race cannot lose a wakeup; the next `run()` delivers
/// `VcpuExitReason::Canceled` to the handler.
pub trait VcpuCanceller: Send + Sync {
    fn vcpu_id(&self) -> u32;
    fn cancel(&self) -> Result<(), VmmError>;
}

/// Pair of exclusive vCPU runner and thread-safe cross-thread canceller returned by `create_vcpu`.
pub struct VcpuHandle {
    pub vcpu: Box<dyn HypervisorVcpu>,
    pub canceller: Arc<dyn VcpuCanceller>,
}

/// Per-vCPU execution interface owned exclusively by one host vCPU thread.
pub trait HypervisorVcpu: Send {
    fn vcpu_id(&self) -> u32;

    /// Executes the vCPU loop, invoking `handler` synchronously on each VM-Exit until
    /// `handler` returns `ExitCompletion::Control(Stop|Reboot|Shutdown)` or an error occurs.
    fn run(&mut self, handler: &dyn VcpuExitHandler) -> Result<VcpuRunControl, VmmError>;

    fn get_x86_regs(&self) -> Result<X86CoreRegs, VmmError>;
    fn set_x86_regs(&mut self, regs: &X86CoreRegs) -> Result<(), VmmError>;

    fn get_x86_sregs(&self) -> Result<X86SpecialRegs, VmmError>;
    fn set_x86_sregs(&mut self, sregs: &X86SpecialRegs) -> Result<(), VmmError>;

    fn get_msrs(&self, indices: &[u32]) -> Result<Vec<MsrEntry>, VmmError>;
    fn set_msrs(&mut self, entries: &[MsrEntry]) -> Result<(), VmmError>;

    fn get_run_state(&self) -> Result<X86VcpuRunState, VmmError>;
    fn set_run_state(&mut self, state: X86VcpuRunState) -> Result<(), VmmError>;

    fn get_xsave(&self) -> Result<Vec<u8>, VmmError>;
    fn set_xsave(&mut self, blob: &[u8]) -> Result<(), VmmError>;

    fn get_lapic_state(&self) -> Result<Vec<u8>, VmmError>;
    fn set_lapic_state(&mut self, blob: &[u8]) -> Result<(), VmmError>;

    fn get_pending_event(&self) -> Result<X86PendingEvent, VmmError>;
    fn set_pending_event(&mut self, event: X86PendingEvent) -> Result<(), VmmError>;

    /// Requests an `InterruptWindow` exit as soon as the guest can accept an external interrupt.
    fn request_interrupt_window(&mut self, enable: bool) -> Result<(), VmmError>;

    /// Flushes any backend-buffered exit completion (e.g. KVM `KVM_RUN` read commit) prior to snapshot.
    fn quiesce_pending_exit(&mut self) -> Result<(), VmmError> {
        Ok(())
    }
}

/// Cross-platform partition/VM control interface implemented by WHP (Windows) and KVM (Linux).
pub trait HypervisorVm: Send + Sync {
    /// Returns probed host hypervisor capabilities and host-specific quirks.
    fn caps(&self) -> HypervisorCaps;

    /// Creates one vCPU plus its thread-safe cross-thread [`VcpuCanceller`].
    fn create_vcpu(&self, vcpu_id: u32) -> Result<VcpuHandle, VmmError>;

    /// Maps a host virtual memory range at `gpa`, returning an explicit [`MappingToken`].
    ///
    /// # Safety
    /// Caller must guarantee `[mapping.host_ptr .. mapping.host_ptr + mapping.byte_len)` points
    /// to valid, mapped host virtual memory that remains alive and unfreed until `unmap_region`
    /// returns `Ok(())` for the returned [`MappingToken`] (or the VM partition is dropped).
    unsafe fn map_region(&self, gpa: Gpa, mapping: HostMapping) -> Result<MappingToken, VmmError>;

    /// Unmaps a previously mapped GPA region identified by `token`.
    fn unmap_region(&self, token: MappingToken) -> Result<(), VmmError>;

    /// Injects an MSI/MSI-X interrupt directly into the in-kernel APIC/irqchip.
    fn signal_msi(&self, msg: MsiMessage) -> Result<(), VmmError>;

    /// Installs or replaces the GSI routing table (required by KVM split irqchip EOI & `irqfd`).
    fn set_gsi_routes(&self, routes: &[GsiRoute]) -> Result<(), VmmError>;

    /// Registers an `irqfd` / event-driven interrupt route for `gsi`.
    /// Returns `Ok(None)` when the backend delivers interrupts via userspace `signal_msi`.
    fn register_irqfd(
        &self,
        gsi: u32,
        notifier: NotifierHandle,
    ) -> Result<Option<IrqFdToken>, VmmError>;

    /// Unregisters a previously registered `irqfd` route.
    fn unregister_irqfd(&self, token: IrqFdToken) -> Result<(), VmmError>;

    /// Registers a hardware-accelerated doorbell waking `notifier`.
    /// Returns `Ok(None)` when the host must fall back to inline MMIO dispatch.
    fn register_doorbell(
        &self,
        match_desc: DoorbellMatch,
        notifier: NotifierHandle,
    ) -> Result<Option<DoorbellToken>, VmmError>;

    /// Unregisters a previously registered hardware doorbell.
    fn unregister_doorbell(&self, token: DoorbellToken) -> Result<(), VmmError>;

    /// Reads and clears the hardware dirty-page bitmap (1 bit per 4 KiB page) for the sub-range
    /// `[offset .. offset + byte_len)` inside `token` (both 4 KiB aligned).
    fn query_dirty_bitmap(
        &self,
        token: MappingToken,
        offset: u64,
        byte_len: u64,
        bitmap: &mut [u64],
    ) -> Result<(), VmmError>;

    /// Hints the hypervisor to asynchronously prefault GPA pages (`WHvAdviseGpaRange` / `KVM_PRE_FAULT_MEMORY`).
    fn prefault_region(
        &self,
        token: MappingToken,
        offset: u64,
        byte_len: u64,
    ) -> Result<(), VmmError>;

    /// Resets partition/vCPU architectural state when supported (`WHvResetPartition` or explicit reset).
    fn reset(&self) -> Result<(), VmmError>;
}

/// Factory interface for constructing a hypervisor VM partition.
pub trait HypervisorFactory: Send + Sync {
    fn create_vm(&self, config: VmConfig) -> Result<Arc<dyn HypervisorVm>, VmmError>;
}
