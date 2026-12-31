//! vCPU handle, sticky canceller, and the lock-free run loop.

use std::mem::size_of;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use fyrun_hypervisor::{HypervisorVcpu, VcpuCanceller};
use fyrun_types::{
    MsrEntry, VcpuExitHandler, VcpuExitReason, VcpuRunControl, VmmError, X86CoreRegs,
    X86PendingEvent, X86SpecialRegs, X86VcpuRunState,
};
use windows_sys::Win32::System::Hypervisor::*;

use crate::cpuid::CpuidPolicy;
use crate::emulation::Emulator;
use crate::ffi::{Partition, capability, hr_err, hv_err, report_teardown};
use crate::memory::GuestMap;
use crate::window::InterruptWindow;
use crate::{interrupt, msrs, regs};

/// Per-VM state every vCPU reads on its exit path. Nothing here is locked to serve an MMIO exit.
pub(crate) struct VmShared {
    pub(crate) part: Arc<Partition>,
    pub(crate) map: GuestMap,
    pub(crate) cpuid: CpuidPolicy,
    pub(crate) local_apic: bool,
    pub(crate) vcpu_count: u32,
}

/// State shared between a running vCPU and the threads that interrupt it.
pub(crate) struct VcpuShared {
    pub(crate) part: Arc<Partition>,
    pub(crate) vcpu_id: u32,
    cancel_requested: AtomicBool,
    deleted: AtomicBool,
    restore_gate: Mutex<()>,
}

impl VcpuShared {
    pub(crate) fn new(part: Arc<Partition>, vcpu_id: u32) -> Self {
        Self {
            part,
            vcpu_id,
            cancel_requested: AtomicBool::new(false),
            deleted: AtomicBool::new(false),
            restore_gate: Mutex::new(()),
        }
    }

    /// Forces the current or next `WHvRunVirtualProcessor` to return.
    ///
    /// WHP latches a cancel that arrives while the vCPU is not running, and merges several into
    /// one, so a kick between the flag check and the entry is not lost.
    pub(crate) fn kick(&self) -> i32 {
        // SAFETY: WHP allows cancelling from any thread; `part` keeps the partition alive, and a
        // deleted vCPU index is answered with an error.
        unsafe { WHvCancelRunVirtualProcessor(self.part.handle, self.vcpu_id, 0) }
    }
}

/// Exit record at the 16-byte alignment `WHV_UINT128` members give it in the C headers.
#[repr(C, align(16))]
#[derive(Default)]
pub(crate) struct ExitContext(pub(crate) WHV_RUN_VP_EXIT_CONTEXT);

/// Cross-thread canceller of one [`WhpVcpu`].
pub struct WhpCanceller {
    shared: Arc<VcpuShared>,
}

impl VcpuCanceller for WhpCanceller {
    fn vcpu_id(&self) -> u32 {
        self.shared.vcpu_id
    }

    /// Requests one `Canceled` exit. The flag is published before the kick, so whichever `run`
    /// observes the kick also observes the request.
    fn cancel(&self) -> Result<(), VmmError> {
        self.shared.cancel_requested.store(true, Ordering::Release);
        let _gate = self
            .shared
            .restore_gate
            .lock()
            .map_err(|_| hv_err("cancel", "poisoned restore gate"))?;
        let hr = self.shared.kick();
        if hr < 0 && self.shared.deleted.load(Ordering::Acquire) {
            return Ok(());
        }
        hr_err("WHvCancelRunVirtualProcessor", hr)
    }
}

/// One virtual processor, run by a single host thread at a time.
pub struct WhpVcpu {
    pub(crate) shared: Arc<VcpuShared>,
    pub(crate) vm: Arc<VmShared>,
    pub(crate) emulator: Emulator,
    pub(crate) window: InterruptWindow,
    wait_for_init: bool,
    lapic_written: bool,
    halt_requested: bool,
    pub(crate) sysenter: msrs::Sysenter,
}

impl WhpVcpu {
    pub(crate) fn create(
        vm: Arc<VmShared>,
        vcpu_id: u32,
    ) -> Result<(Self, WhpCanceller), VmmError> {
        let emulator = Emulator::new()?;
        // SAFETY: the partition is set up; WHP rejects an index that exists or is out of range.
        hr_err("WHvCreateVirtualProcessor", unsafe {
            WHvCreateVirtualProcessor(vm.part.handle, vcpu_id, 0)
        })?;
        let shared = Arc::new(VcpuShared::new(Arc::clone(&vm.part), vcpu_id));
        let canceller = WhpCanceller {
            shared: Arc::clone(&shared),
        };
        let vcpu = Self {
            shared,
            vm,
            emulator,
            window: InterruptWindow::default(),
            wait_for_init: false,
            lapic_written: false,
            halt_requested: false,
            sysenter: Default::default(),
        };
        Ok((vcpu, canceller))
    }

    fn part(&self) -> &Partition {
        &self.shared.part
    }

    fn enter(&mut self, exit: &mut ExitContext) -> Result<(), VmmError> {
        // SAFETY: `&mut self` makes this the only thread running the vCPU, and `exit` is aligned
        // and writable for its full size.
        hr_err("WHvRunVirtualProcessor", unsafe {
            WHvRunVirtualProcessor(
                self.shared.part.handle,
                self.shared.vcpu_id,
                (&raw mut exit.0).cast(),
                size_of::<WHV_RUN_VP_EXIT_CONTEXT>() as u32,
            )
        })?;
        if self.lapic_written && exit.0.ExitReason != WHvRunVpExitReasonCanceled {
            self.lapic_written = false;
        }
        Ok(())
    }

    /// Win10 19045 processes a LAPIC restore on entry and otherwise drops HaltSuspend.
    /// Intel VM entry requires RFLAGS bit 1. Verify the invalid value before entering so
    /// no guest code can run, even when the snapshot's RAM has not been loaded yet.
    fn restore_halt(&mut self) -> Result<(), VmmError> {
        const OP: &str = "restore halt after LAPIC";
        self.window.pause()?;
        let shared = Arc::clone(&self.shared);
        let _gate = shared
            .restore_gate
            .lock()
            .map_err(|_| hv_err(OP, "poisoned restore gate"))?;
        let id = self.shared.vcpu_id;
        let vendor = capability(OP, WHvCapabilityCodeProcessorVendor)?;
        // SAFETY: ProcessorVendor is the field returned by this capability query.
        let intel = unsafe { vendor.ProcessorVendor } == WHvProcessorVendorIntel;
        let saved = self
            .part()
            .get_regs(OP, id, &[WHvX64RegisterRflags, WHvX64RegisterRip])?;
        let flags = [WHvX64RegisterRflags];
        // Suppress interrupt wakeups while retrying the architectural write.
        // Only use an invalid RFLAGS guard on the measured Intel VM-entry path.
        let guard = if intel {
            0
        } else {
            saved.u64_at(0) & !(1 << 9)
        };
        self.part().set_u64s(OP, id, &flags, [guard])?;
        let result = (|| {
            if !intel {
                return match regs::set_run_state(self.part(), id, X86VcpuRunState::Halted, true)? {
                    regs::ActivityWrite::Applied => Ok(()),
                    regs::ActivityWrite::HaltDroppedAfterLapic => Err(VmmError::Unsupported(
                        "WHP discarded HaltSuspend after LAPIC replay with IF clear",
                    )),
                };
            }
            let mut exit = ExitContext::default();
            // WHP coalesces pre-entry kicks. Leave cancel_requested for the public run loop.
            // No new kicks can arrive. Bound retries even on a broken host.
            let deadline = std::time::Instant::now() + std::time::Duration::from_millis(100);
            loop {
                if self.part().get_regs(OP, id, &flags)?.u64_at(0) != 0 {
                    return Err(hv_err(OP, "WHP normalized the entry guard"));
                }
                self.enter(&mut exit)?;
                if exit.0.ExitReason != WHvRunVpExitReasonCanceled
                    || std::time::Instant::now() >= deadline
                {
                    break;
                }
            }
            if exit.0.ExitReason != WHvRunVpExitReasonInvalidVpRegisterValue
                || exit.0.VpContext.Rip != saved.u64_at(1)
            {
                return Err(hv_err(
                    OP,
                    format!(
                        "unexpected exit {:#x} at RIP {:#x}",
                        exit.0.ExitReason, exit.0.VpContext.Rip
                    ),
                ));
            }
            // Verify the actual halt before restoring IF, which can wake it for a real IRQ.
            regs::set_run_state(self.part(), id, X86VcpuRunState::Halted, false)?;
            Ok(())
        })();
        let restore = (|| {
            self.part().set_u64s(OP, id, &flags, [saved.u64_at(0)])?;
            if self.part().get_regs(OP, id, &flags)?.u64_at(0) != saved.u64_at(0) {
                return Err(hv_err(OP, "RFLAGS readback mismatch"));
            }
            Ok(())
        })();
        match (result, restore) {
            (Err(cause), Err(undo)) => Err(hv_err(
                OP,
                format!("{cause}, RFLAGS restore failed: {undo}"),
            )),
            (result, restore) => result.and(restore),
        }
    }

    #[allow(non_upper_case_globals)]
    fn run_loop(&mut self, handler: &dyn VcpuExitHandler) -> Result<VcpuRunControl, VmmError> {
        let mut exit = ExitContext::default();
        loop {
            self.window.check()?;
            // Consuming the request here and re-entering is safe: a `cancel` after this swap sets
            // the flag again and its kick makes the entry below return at once.
            let synthetic = if self.shared.cancel_requested.swap(false, Ordering::AcqRel) {
                Some(VcpuExitReason::Canceled)
            } else if self.window.is_armed()
                && self.vm.local_apic
                && interrupt::halted_and_interruptible(self.part(), self.shared.vcpu_id)?
            {
                self.request_interrupt_window(false)?;
                self.window.fired();
                Some(VcpuExitReason::InterruptWindow)
            } else {
                None
            };
            let control = if let Some(reason) = synthetic {
                self.deliver(handler, reason)?
            } else {
                self.enter(&mut exit)?;
                match exit.0.ExitReason {
                    // A cancel exit without a request is a window kick, or the latched kick of a
                    // request that was already delivered above.
                    WHvRunVpExitReasonCanceled => None,
                    WHvRunVpExitReasonX64InterruptWindow => {
                        self.window.fired();
                        self.deliver(handler, VcpuExitReason::InterruptWindow)?
                    }
                    _ => self.dispatch(handler, &exit.0)?,
                }
            };
            if let Some(control) = control {
                return Ok(control);
            }
        }
    }
}

impl Drop for WhpVcpu {
    fn drop(&mut self) {
        self.window.shut_down();
        self.shared.deleted.store(true, Ordering::Release);
        // SAFETY: the vCPU exists, is not running (`&mut self`), and is deleted once.
        report_teardown("WHvDeleteVirtualProcessor", unsafe {
            WHvDeleteVirtualProcessor(self.shared.part.handle, self.shared.vcpu_id)
        });
    }
}

impl HypervisorVcpu for WhpVcpu {
    fn vcpu_id(&self) -> u32 {
        self.shared.vcpu_id
    }

    fn run(&mut self, handler: &dyn VcpuExitHandler) -> Result<VcpuRunControl, VmmError> {
        self.wait_for_init = false;
        self.halt_requested = false;
        let _kicking = self.window.start();
        self.run_loop(handler)
    }

    fn get_x86_regs(&self) -> Result<X86CoreRegs, VmmError> {
        regs::get_core(self.part(), self.shared.vcpu_id)
    }

    fn set_x86_regs(&mut self, regs: &X86CoreRegs) -> Result<(), VmmError> {
        regs::set_core(self.part(), self.shared.vcpu_id, regs)
    }

    fn get_x86_sregs(&self) -> Result<X86SpecialRegs, VmmError> {
        regs::get_special(self.part(), self.shared.vcpu_id)
    }

    fn set_x86_sregs(&mut self, sregs: &X86SpecialRegs) -> Result<(), VmmError> {
        regs::set_special(self.part(), self.shared.vcpu_id, sregs)
    }

    fn get_msrs(&self, indices: &[u32]) -> Result<Vec<MsrEntry>, VmmError> {
        msrs::get(self.part(), self.shared.vcpu_id, indices, &self.sysenter)
    }

    fn set_msrs(&mut self, entries: &[MsrEntry]) -> Result<(), VmmError> {
        msrs::set(self.part(), self.shared.vcpu_id, entries, &self.sysenter)
    }

    fn get_run_state(&self) -> Result<X86VcpuRunState, VmmError> {
        let state = regs::get_run_state(self.part(), self.shared.vcpu_id)?;
        Ok(match state {
            X86VcpuRunState::WaitForSipi if self.wait_for_init => X86VcpuRunState::WaitForInit,
            other => other,
        })
    }

    fn set_run_state(&mut self, state: X86VcpuRunState) -> Result<(), VmmError> {
        if let regs::ActivityWrite::HaltDroppedAfterLapic =
            regs::set_run_state(self.part(), self.shared.vcpu_id, state, self.lapic_written)?
        {
            self.restore_halt()?;
        }
        self.halt_requested = state == X86VcpuRunState::Halted;
        self.wait_for_init = state == X86VcpuRunState::WaitForInit;
        Ok(())
    }

    fn get_xsave(&self) -> Result<Vec<u8>, VmmError> {
        regs::get_xsave(self.part(), self.shared.vcpu_id)
    }

    fn set_xsave(&mut self, blob: &[u8]) -> Result<(), VmmError> {
        regs::set_xsave(self.part(), self.shared.vcpu_id, blob)
    }

    fn get_lapic_state(&self) -> Result<Vec<u8>, VmmError> {
        regs::get_lapic(self.part(), self.shared.vcpu_id)
    }

    fn set_lapic_state(&mut self, blob: &[u8]) -> Result<(), VmmError> {
        regs::set_lapic(self.part(), self.shared.vcpu_id, blob)?;
        self.lapic_written = true;
        if self.halt_requested {
            self.set_run_state(X86VcpuRunState::Halted)?;
        }
        Ok(())
    }

    fn get_pending_event(&self) -> Result<X86PendingEvent, VmmError> {
        interrupt::pending_event(self.part(), self.shared.vcpu_id)
    }

    fn set_pending_event(&mut self, event: X86PendingEvent) -> Result<(), VmmError> {
        interrupt::replace(self.part(), self.shared.vcpu_id, event)
    }

    fn request_interrupt_window(&mut self, enable: bool) -> Result<(), VmmError> {
        self.window
            .request(&self.shared, self.vm.local_apic, enable)
    }
}
