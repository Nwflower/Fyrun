use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use vmm_contracts::{
    ExitCompletion as Done, IoDirection, MsrEntry, VcpuExitHandler, VcpuExitReason as Exit,
    VcpuRunControl as Control, VmmError, X86CoreRegs, X86PendingEvent, X86SpecialRegs,
    X86VcpuRunState,
};

use crate::{HypervisorVcpu, VcpuCanceller, VcpuHandle};

struct MockCanceller {
    vcpu_id: u32,
    canceled: AtomicBool,
}

impl VcpuCanceller for MockCanceller {
    fn vcpu_id(&self) -> u32 {
        self.vcpu_id
    }

    fn cancel(&self) -> Result<(), VmmError> {
        self.canceled.store(true, Ordering::Release);
        Ok(())
    }
}

struct MockVcpu {
    vcpu_id: u32,
    regs: X86CoreRegs,
    sregs: X86SpecialRegs,
    msrs: HashMap<u32, u64>,
    run_state: X86VcpuRunState,
    xsave: Vec<u8>,
    lapic: Vec<u8>,
    pending_event: X86PendingEvent,
    irq_window_requested: bool,
    exits: Arc<[Exit]>,
    cursor: usize,
    exit_pending: bool,
    canceller: Arc<MockCanceller>,
}

pub(super) fn create(vcpu_id: u32, exits: Arc<[Exit]>) -> VcpuHandle {
    let canceller = Arc::new(MockCanceller {
        vcpu_id,
        canceled: AtomicBool::new(false),
    });
    let vcpu = MockVcpu {
        vcpu_id,
        regs: X86CoreRegs::default(),
        sregs: X86SpecialRegs::default(),
        msrs: HashMap::new(),
        run_state: X86VcpuRunState::Runnable,
        xsave: Vec::new(),
        lapic: Vec::new(),
        pending_event: X86PendingEvent::None,
        irq_window_requested: false,
        exits,
        cursor: 0,
        exit_pending: false,
        canceller: Arc::clone(&canceller),
    };
    VcpuHandle {
        vcpu: Box::new(vcpu),
        canceller,
    }
}

fn invalid(detail: &str) -> VmmError {
    VmmError::HypervisorOp {
        op: "mock vCPU",
        detail: detail.into(),
    }
}

fn is_read(exit: Exit) -> bool {
    match exit {
        Exit::IoPort(io) => io.direction == IoDirection::Read,
        Exit::Mmio(m) => m.direction == IoDirection::Read,
        Exit::Msr(m) => !m.is_write,
        Exit::Cpuid(_) => true,
        _ => false,
    }
}

impl MockVcpu {
    fn complete_exit(&mut self, exit: Exit, action: Done) -> Result<(), VmmError> {
        let len = match exit {
            Exit::IoPort(io) => io.instruction_len,
            Exit::Mmio(m) => m.instruction_len,
            Exit::Cpuid(c) => c.instruction_len,
            Exit::Msr(m) => m.instruction_len,
            _ => 0,
        };
        match (exit, action) {
            (_, Done::Continue | Done::Control(_)) if !is_read(exit) => {}
            // The machine delegates CPUID to backend policy via Continue.
            (Exit::Cpuid(_), Done::Continue) => {}
            (Exit::IoPort(io), Done::IoRead { value }) if io.direction == IoDirection::Read => {
                let value = u64::from(value);
                self.regs.rax = match io.size {
                    1 => (self.regs.rax & !0xff) | (value & 0xff),
                    2 => (self.regs.rax & !0xffff) | (value & 0xffff),
                    4 => value,
                    _ => return Err(invalid("invalid port read width")),
                };
            }
            (Exit::Mmio(m), Done::MmioRead { value }) if m.direction == IoDirection::Read => {
                if !(1..=8).contains(&m.size) {
                    return Err(invalid("invalid MMIO read width"));
                }
                // The mock uses RAX as the zero-extended MMIO result register.
                self.regs.rax = value & (u64::MAX >> ((8 - m.size) * 8));
            }
            (Exit::Cpuid(_), Done::CpuidResult { eax, ebx, ecx, edx }) => {
                self.regs.rax = u64::from(eax);
                self.regs.rbx = u64::from(ebx);
                self.regs.rcx = u64::from(ecx);
                self.regs.rdx = u64::from(edx);
            }
            (Exit::Msr(m), Done::MsrRead { value }) if !m.is_write => {
                self.regs.rax = value & 0xffff_ffff;
                self.regs.rdx = value >> 32;
            }
            (
                Exit::Msr(_) | Exit::Exception { .. },
                Done::InjectException {
                    vector,
                    error_code,
                    payload,
                },
            ) => {
                return self.set_pending_event(X86PendingEvent::Exception {
                    vector,
                    error_code,
                    payload,
                });
            }
            (Exit::InterruptWindow, Done::InjectInterrupt { vector }) => {
                return self.set_pending_event(X86PendingEvent::Interrupt { vector });
            }
            (Exit::Unknown(_), Done::AdvanceRip(n @ 1..=15)) => {
                self.regs.rip = self.regs.rip.wrapping_add(u64::from(n));
                return Ok(());
            }
            _ => return Err(invalid("incompatible exit completion")),
        }
        self.regs.rip = self.regs.rip.wrapping_add(u64::from(len));
        Ok(())
    }
}

impl HypervisorVcpu for MockVcpu {
    fn vcpu_id(&self) -> u32 {
        self.vcpu_id
    }

    fn run(&mut self, handler: &dyn VcpuExitHandler) -> Result<Control, VmmError> {
        loop {
            // A sticky kick takes priority without replacing an unanswered read.
            let kick = self.canceller.canceled.swap(false, Ordering::AcqRel);
            let exit = if kick {
                Exit::Canceled
            } else if let Some(&exit) = self.exits.get(self.cursor) {
                // Advance only after successful writeback. Errors leave this exit retryable.
                self.exit_pending = true;
                exit
            } else {
                return Ok(Control::Stop);
            };
            let action = handler.on_exit(self.vcpu_id, exit)?;
            let stop = match action {
                Done::Control(c) if c != Control::Continue => Some(c),
                _ => None,
            };
            if is_read(exit)
                && let Some(c) = stop
            {
                return Ok(c);
            }
            self.complete_exit(exit, action)?;
            if !kick {
                self.cursor += 1;
                self.exit_pending = false;
            }
            if let Some(c) = stop {
                return Ok(c);
            }
        }
    }

    fn quiesce_pending_exit(&mut self) -> Result<(), VmmError> {
        if self.exit_pending {
            return Err(invalid("cannot snapshot an incomplete exit"));
        }
        Ok(())
    }

    fn get_x86_regs(&self) -> Result<X86CoreRegs, VmmError> {
        Ok(self.regs)
    }

    fn set_x86_regs(&mut self, regs: &X86CoreRegs) -> Result<(), VmmError> {
        self.regs = *regs;
        Ok(())
    }

    fn get_x86_sregs(&self) -> Result<X86SpecialRegs, VmmError> {
        Ok(self.sregs)
    }

    fn set_x86_sregs(&mut self, sregs: &X86SpecialRegs) -> Result<(), VmmError> {
        self.sregs = *sregs;
        Ok(())
    }

    fn get_msrs(&self, indices: &[u32]) -> Result<Vec<MsrEntry>, VmmError> {
        Ok(indices
            .iter()
            .map(|&index| MsrEntry {
                index,
                value: self.msrs.get(&index).copied().unwrap_or(0),
            })
            .collect())
    }

    fn set_msrs(&mut self, entries: &[MsrEntry]) -> Result<(), VmmError> {
        for e in entries {
            self.msrs.insert(e.index, e.value);
        }
        Ok(())
    }

    fn get_run_state(&self) -> Result<X86VcpuRunState, VmmError> {
        Ok(self.run_state)
    }

    fn set_run_state(&mut self, state: X86VcpuRunState) -> Result<(), VmmError> {
        self.run_state = state;
        Ok(())
    }

    fn get_xsave(&self) -> Result<Vec<u8>, VmmError> {
        Ok(self.xsave.clone())
    }

    fn set_xsave(&mut self, blob: &[u8]) -> Result<(), VmmError> {
        self.xsave = blob.to_vec();
        Ok(())
    }

    fn get_lapic_state(&self) -> Result<Vec<u8>, VmmError> {
        Ok(self.lapic.clone())
    }

    fn set_lapic_state(&mut self, blob: &[u8]) -> Result<(), VmmError> {
        self.lapic = blob.to_vec();
        Ok(())
    }

    fn get_pending_event(&self) -> Result<X86PendingEvent, VmmError> {
        Ok(self.pending_event)
    }

    fn set_pending_event(&mut self, event: X86PendingEvent) -> Result<(), VmmError> {
        self.pending_event = event;
        Ok(())
    }

    fn request_interrupt_window(&mut self, enable: bool) -> Result<(), VmmError> {
        self.irq_window_requested = enable;
        Ok(())
    }
}
