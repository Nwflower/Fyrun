pub use crate::cancel::KvmCanceller;
use crate::{cancel::CancelState, cpuid, exits::Pending, ioctl as k, msrs, regs, vm::VmShared};
use fyrun_hypervisor::{HypervisorVcpu, VcpuHandle};
use fyrun_types::{
    MsrEntry, VcpuExitHandler, VcpuRunControl, VmConfig, VmmError, X86CoreRegs, X86PendingEvent,
    X86SpecialRegs, X86VcpuRunState,
};
use std::{fs::File, io, sync::Arc};

pub struct KvmVcpu {
    pub(crate) id: u32,
    pub(crate) fd: Arc<File>,
    pub(crate) state: Arc<CancelState>,
    pub(crate) pending: Option<Pending>,
    pub(crate) deferred: bool,
    // Drop after the vCPU fd and its run mapping.
    vm: Arc<VmShared>,
}

impl KvmVcpu {
    pub(crate) fn create(
        vm: Arc<VmShared>,
        cfg: &VmConfig,
        id: u32,
        fd: Arc<File>,
    ) -> Result<VcpuHandle, VmmError> {
        let h = &vm.host;
        cpuid::install(&h.system, &fd, id, cfg)?;
        let state = CancelState::new(&fd, h.run_size)?;
        let canceller = Arc::new(KvmCanceller {
            id,
            state: Arc::downgrade(&state),
        });
        let vcpu = Box::new(Self {
            id,
            fd,
            state,
            pending: None,
            deferred: false,
            vm,
        });
        Ok(VcpuHandle { vcpu, canceller })
    }

    fn enter(&mut self) -> Result<(), VmmError> {
        loop {
            match self.state.enter(&self.fd) {
                Ok(true) => {
                    if let Err(e) = self.quiesce_pending_exit() {
                        self.state.request();
                        return Err(e);
                    }
                    self.pending = Some(Pending::Canceled);
                }
                Ok(false) => {
                    self.deferred = false;
                    self.decode()?;
                    if self.pending.is_none() {
                        continue;
                    }
                }
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {
                    self.deferred = false;
                    continue;
                }
                Err(e) => return Err(k::error("KVM_RUN", e)),
            }
            return Ok(());
        }
    }
}

impl HypervisorVcpu for KvmVcpu {
    fn vcpu_id(&self) -> u32 {
        self.id
    }
    fn run(&mut self, handler: &dyn VcpuExitHandler) -> Result<VcpuRunControl, VmmError> {
        let _runner = self.state.begin_run()?;
        // A stopped read or partially delivered string operation remains in
        // kvm_run across calls. Honor a pre-entry cancel without losing it.
        if self.pending.is_some() && self.state.take_request() {
            use fyrun_types::{ExitCompletion, VcpuExitReason};
            match handler.on_exit(self.id, VcpuExitReason::Canceled)? {
                ExitCompletion::Control(c) if c != VcpuRunControl::Continue => return Ok(c),
                ExitCompletion::Continue | ExitCompletion::Control(VcpuRunControl::Continue) => {}
                _ => {
                    return Err(k::error(
                        "KVM_RUN",
                        "cannot modify state during pending I/O",
                    ));
                }
            }
        }
        loop {
            if self.pending.is_none() {
                self.enter()?;
            }
            if let Some(control) = self.dispatch(handler)? {
                return Ok(control);
            }
        }
    }
    fn get_x86_regs(&self) -> Result<X86CoreRegs, VmmError> {
        regs::get(&self.fd)
    }
    fn set_x86_regs(&mut self, r: &X86CoreRegs) -> Result<(), VmmError> {
        regs::set(&self.fd, r)
    }
    fn get_x86_sregs(&self) -> Result<X86SpecialRegs, VmmError> {
        regs::special(&self.fd)
    }
    fn set_x86_sregs(&mut self, r: &X86SpecialRegs) -> Result<(), VmmError> {
        regs::set_special(&self.fd, r)
    }
    fn get_msrs(&self, indices: &[u32]) -> Result<Vec<MsrEntry>, VmmError> {
        msrs::get(&self.fd, indices)
    }
    fn set_msrs(&mut self, entries: &[MsrEntry]) -> Result<(), VmmError> {
        msrs::set(&self.fd, entries)
    }
    fn get_run_state(&self) -> Result<X86VcpuRunState, VmmError> {
        regs::state(&self.fd)
    }
    fn set_run_state(&mut self, state: X86VcpuRunState) -> Result<(), VmmError> {
        regs::set_state(&self.fd, state)
    }
    fn get_xsave(&self) -> Result<Vec<u8>, VmmError> {
        k::xsave(&self.fd, self.vm.host.xsave2, None)
    }
    fn set_xsave(&mut self, blob: &[u8]) -> Result<(), VmmError> {
        k::xsave(&self.fd, self.vm.host.xsave2, Some(blob))?;
        Ok(())
    }
    fn get_lapic_state(&self) -> Result<Vec<u8>, VmmError> {
        regs::lapic(&self.fd)
    }
    fn set_lapic_state(&mut self, blob: &[u8]) -> Result<(), VmmError> {
        regs::set_lapic(&self.fd, blob)
    }
    fn get_pending_event(&self) -> Result<X86PendingEvent, VmmError> {
        regs::pending(&self.fd)
    }
    fn set_pending_event(&mut self, event: X86PendingEvent) -> Result<(), VmmError> {
        regs::set_pending(&self.fd, event)
    }
    fn request_interrupt_window(&mut self, enable: bool) -> Result<(), VmmError> {
        // SAFETY: Only the runner writes byte zero, outside KVM_RUN.
        unsafe {
            (*self.state.run_ptr()).request_interrupt_window = u8::from(enable);
        }
        Ok(())
    }
    fn quiesce_pending_exit(&mut self) -> Result<(), VmmError> {
        if self.pending.is_some() {
            return Err(k::error("quiesce", "exit still needs a handler completion"));
        }
        if self.deferred {
            match self.state.flush(&self.fd) {
                Err(e) if e.kind() == io::ErrorKind::Interrupted => self.deferred = false,
                Err(e) => return Err(k::error("KVM_RUN flush", e)),
                Ok(()) => {
                    self.deferred = false;
                    self.decode()?;
                    if self.pending.is_some() {
                        return Err(k::error("quiesce", "instruction generated another exit"));
                    }
                }
            }
        }
        Ok(())
    }
}
