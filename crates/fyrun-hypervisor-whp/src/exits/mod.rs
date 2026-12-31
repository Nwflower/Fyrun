//! VM-Exit decoding and `ExitCompletion` semantics.
//!
//! Every function returns `Some(control)` when the handler ends the run loop. RIP moves only when
//! an exit is completed: writes, answered reads, CPUID, and MSR accesses advance it once here or
//! in the emulator; `Control` on a read, injected events, and event exits leave it alone.

use std::fmt::Debug;

use fyrun_types::{
    CpuidExit, ExitCompletion, MsrExit, VcpuExitHandler, VcpuExitReason, VcpuRunControl, VmmError,
    X86PendingEvent,
};
use windows_sys::Win32::System::Hypervisor::*;

use crate::cpuid::CpuidRegs;
use crate::emulation::{Outcome, Target};
use crate::ffi::hv_err;
use crate::vcpu::WhpVcpu;
use crate::{interrupt, msrs};

type Flow = Result<Option<VcpuRunControl>, VmmError>;

const VECTOR_GENERAL_PROTECTION: u8 = 13;
const EXEC_CPL_MASK: u16 = 0x3;

/// Register state of an intercepted `RDMSR`/`WRMSR`.
struct MsrAccess {
    index: u32,
    is_write: bool,
    value: u64,
    instruction_len: u8,
}

fn instruction_len(vp: &WHV_VP_EXIT_CONTEXT) -> u8 {
    vp._bitfield & 0x0F
}

fn join(high: u64, low: u64) -> u64 {
    high << 32 | (low & 0xFFFF_FFFF)
}

fn mismatch(completion: ExitCompletion, reason: impl Debug) -> VmmError {
    hv_err(
        "complete exit",
        format!("{completion:?} does not answer {reason:?}"),
    )
}

/// Decodes `RDMSR`/`WRMSR` at the start of `bytes` as `(is_write, instruction length)`.
fn decode_msr_instruction(bytes: &[u8]) -> Option<(bool, u8)> {
    let prefixes = bytes
        .iter()
        .take_while(|b| {
            matches!(
                b,
                0x26 | 0x2E | 0x36 | 0x3E | 0x40..=0x4F | 0x64..=0x67 | 0xF2 | 0xF3
            )
        })
        .count();
    match bytes.get(prefixes..prefixes + 2)? {
        [0x0F, 0x30] => Some((true, prefixes as u8 + 2)),
        [0x0F, 0x32] => Some((false, prefixes as u8 + 2)),
        _ => None,
    }
}

impl WhpVcpu {
    fn target<'a>(&'a self, handler: &'a dyn VcpuExitHandler) -> Target<'a> {
        Target {
            part: &self.shared.part,
            map: &self.vm.map,
            vcpu_id: self.shared.vcpu_id,
            handler,
        }
    }

    // WHP retains the previous STI/MOV SS shadow across a userspace RIP write.
    // Only a retired instruction consumes it. Preserve NmiMasked, including in an NMI handler.
    fn finish_shadow(&self, vp: &WHV_VP_EXIT_CONTEXT) -> Result<(), VmmError> {
        // SAFETY: AsUINT16 is the raw bit view of the initialized WHP execution state.
        if unsafe { vp.ExecutionState.AsUINT16 } & (1 << 12) == 0 {
            return Ok(());
        }
        self.clear_shadow()
    }

    fn clear_shadow(&self) -> Result<(), VmmError> {
        let id = self.shared.vcpu_id;
        let regs = [WHvRegisterInterruptState];
        let part = &self.shared.part;
        let bits = part.get_regs("read interrupt shadow", id, &regs)?.u64_at(0);
        if bits & 1 != 0 {
            part.set_u64s("retire interrupt shadow", id, &regs, [bits & !1])?;
        }
        Ok(())
    }

    fn set_rip(&self, rip: u64) -> Result<(), VmmError> {
        self.shared.part.set_u64s(
            "advance RIP",
            self.shared.vcpu_id,
            &[WHvX64RegisterRip],
            [rip],
        )
    }

    /// Delivers an exit that has no operand to complete.
    pub(crate) fn deliver(&self, handler: &dyn VcpuExitHandler, reason: VcpuExitReason) -> Flow {
        match handler.on_exit(self.shared.vcpu_id, reason)? {
            ExitCompletion::Continue => Ok(None),
            other => self.apply(other, reason),
        }
    }

    /// Applies a completion that is not specific to the exit's operand.
    fn apply(&self, completion: ExitCompletion, reason: impl Debug) -> Flow {
        let event = match completion {
            ExitCompletion::Control(control) => return Ok(Some(control)),
            ExitCompletion::AdvanceRip(len) => {
                let rip = self
                    .shared
                    .part
                    .get_regs("read RIP", self.shared.vcpu_id, &[WHvX64RegisterRip])?
                    .u64_at(0);
                self.set_rip(rip.wrapping_add(u64::from(len)))?;
                if len != 0 {
                    self.clear_shadow()?;
                }
                return Ok(None);
            }
            ExitCompletion::InjectException {
                vector,
                error_code,
                payload,
            } => X86PendingEvent::Exception {
                vector,
                error_code,
                payload,
            },
            ExitCompletion::InjectInterrupt { vector } => X86PendingEvent::Interrupt { vector },
            other => return Err(mismatch(other, reason)),
        };
        interrupt::inject(&self.shared.part, self.shared.vcpu_id, event)?;
        Ok(None)
    }

    #[allow(non_upper_case_globals)]
    pub(crate) fn dispatch(
        &self,
        handler: &dyn VcpuExitHandler,
        exit: &WHV_RUN_VP_EXIT_CONTEXT,
    ) -> Flow {
        let vp = &exit.VpContext;
        match exit.ExitReason {
            WHvRunVpExitReasonX64ApicInitSipiTrap => {
                // SAFETY: the trap selects ApicInitSipi. The write already retired.
                let icr = unsafe { exit.Anonymous.ApicInitSipi.ApicIcr };
                interrupt::startup(&self.vm.part, self.shared.vcpu_id, self.vm.vcpu_count, icr)?;
                Ok(None)
            }
            WHvRunVpExitReasonMemoryAccess => {
                // SAFETY: this exit reason fills the `MemoryAccess` union arm.
                let access = unsafe { exit.Anonymous.MemoryAccess };
                let outcome = self.emulator.mmio(self.target(handler), vp, &access)?;
                self.retire(vp, outcome)
            }
            WHvRunVpExitReasonX64IoPortAccess => {
                // SAFETY: this exit reason fills the `IoPortAccess` union arm.
                let access = unsafe { exit.Anonymous.IoPortAccess };
                let outcome = self.emulator.io(self.target(handler), vp, &access)?;
                self.retire(vp, outcome)
            }
            WHvRunVpExitReasonX64Cpuid => {
                // SAFETY: this exit reason fills the `CpuidAccess` union arm.
                let access = unsafe { exit.Anonymous.CpuidAccess };
                self.cpuid(handler, vp, &access)
            }
            WHvRunVpExitReasonX64MsrAccess => {
                // SAFETY: this exit reason fills the `MsrAccess` union arm.
                let (msr, info) = unsafe {
                    let msr = exit.Anonymous.MsrAccess;
                    (msr, msr.AccessInfo.AsUINT32)
                };
                let is_write = info & 1 != 0;
                let access = MsrAccess {
                    index: msr.MsrNumber,
                    is_write,
                    value: if is_write { join(msr.Rdx, msr.Rax) } else { 0 },
                    instruction_len: instruction_len(vp),
                };
                self.msr(handler, vp, &access)
            }
            WHvRunVpExitReasonException => {
                // SAFETY: this exit reason fills the `VpException` union arm.
                let exception = unsafe { exit.Anonymous.VpException };
                self.exception(handler, vp, &exception)
            }
            WHvRunVpExitReasonX64Halt => self.deliver(handler, VcpuExitReason::Halt),
            WHvRunVpExitReasonX64ApicEoi => {
                // SAFETY: this exit reason fills the `ApicEoi` union arm.
                let vector = unsafe { exit.Anonymous.ApicEoi.InterruptVector } as u8;
                self.deliver(handler, VcpuExitReason::IoapicEoi { vector })
            }
            WHvRunVpExitReasonUnsupportedFeature => {
                // SAFETY: this reason selects the initialized unsupported feature context.
                let f = unsafe { exit.Anonymous.UnsupportedFeature };
                Err(hv_err(
                    "WHvRunVirtualProcessor",
                    format!(
                        "unsupported feature {} parameter {:#x} at rip {:#x}",
                        f.FeatureCode, f.FeatureParameter, vp.Rip
                    ),
                ))
            }
            WHvRunVpExitReasonUnrecoverableException => Err(hv_err(
                "WHvRunVirtualProcessor",
                format!("guest triple fault at rip {:#x}", vp.Rip),
            )),
            WHvRunVpExitReasonInvalidVpRegisterValue => Err(hv_err(
                "WHvRunVirtualProcessor",
                format!("invalid vCPU register state at rip {:#x}", vp.Rip),
            )),
            other => self.deliver(handler, VcpuExitReason::Unknown(other as u32)),
        }
    }

    fn retire(&self, vp: &WHV_VP_EXIT_CONTEXT, outcome: Outcome) -> Flow {
        match outcome {
            Outcome::Retired(control) => {
                self.finish_shadow(vp)?;
                Ok(control)
            }
            Outcome::Aborted {
                completion,
                control,
            } => {
                let applied = self.apply(completion, "an abandoned emulated access")?;
                Ok(control.or(applied))
            }
        }
    }

    fn cpuid(
        &self,
        handler: &dyn VcpuExitHandler,
        vp: &WHV_VP_EXIT_CONTEXT,
        access: &WHV_X64_CPUID_ACCESS_CONTEXT,
    ) -> Flow {
        let (leaf, subleaf) = (access.Rax as u32, access.Rcx as u32);
        let reason = VcpuExitReason::Cpuid(CpuidExit {
            leaf,
            subleaf,
            instruction_len: instruction_len(vp),
        });
        let regs = match handler.on_exit(self.shared.vcpu_id, reason)? {
            ExitCompletion::CpuidResult { eax, ebx, ecx, edx } => self
                .vm
                .cpuid
                .enforce_partition_caps(leaf, CpuidRegs { eax, ebx, ecx, edx }),
            ExitCompletion::Continue => self.vm.cpuid.answer(
                self.shared.vcpu_id,
                leaf,
                subleaf,
                CpuidRegs {
                    eax: access.DefaultResultRax as u32,
                    ebx: access.DefaultResultRbx as u32,
                    ecx: access.DefaultResultRcx as u32,
                    edx: access.DefaultResultRdx as u32,
                },
            ),
            other => return self.apply(other, reason),
        };
        self.shared.part.set_u64s(
            "complete CPUID",
            self.shared.vcpu_id,
            &[
                WHvX64RegisterRax,
                WHvX64RegisterRbx,
                WHvX64RegisterRcx,
                WHvX64RegisterRdx,
                WHvX64RegisterRip,
            ],
            [
                u64::from(regs.eax),
                u64::from(regs.ebx),
                u64::from(regs.ecx),
                u64::from(regs.edx),
                vp.Rip.wrapping_add(u64::from(instruction_len(vp))),
            ],
        )?;
        self.finish_shadow(vp)?;
        Ok(None)
    }

    fn msr(
        &self,
        handler: &dyn VcpuExitHandler,
        vp: &WHV_VP_EXIT_CONTEXT,
        access: &MsrAccess,
    ) -> Flow {
        let reason = VcpuExitReason::Msr(MsrExit {
            index: access.index,
            is_write: access.is_write,
            value: access.value,
            instruction_len: access.instruction_len,
        });
        let next_rip = vp.Rip.wrapping_add(u64::from(access.instruction_len));
        let completion = if !access.is_write && msrs::is_pointer(access.index) {
            let value = msrs::get(
                &self.shared.part,
                self.shared.vcpu_id,
                &[access.index],
                &self.sysenter,
            )?[0]
                .value;
            ExitCompletion::MsrRead { value }
        } else {
            handler.on_exit(self.shared.vcpu_id, reason)?
        };
        let control = match completion {
            ExitCompletion::MsrRead { value } if !access.is_write => {
                self.shared.part.set_u64s(
                    "complete RDMSR",
                    self.shared.vcpu_id,
                    &[WHvX64RegisterRax, WHvX64RegisterRdx, WHvX64RegisterRip],
                    [value & 0xFFFF_FFFF, value >> 32, next_rip],
                )?;
                self.finish_shadow(vp)?;
                return Ok(None);
            }
            ExitCompletion::Continue if access.is_write => None,
            ExitCompletion::Control(control) if access.is_write => Some(control),
            other => return self.apply(other, reason),
        };
        if msrs::is_pointer(access.index) {
            let entry = fyrun_types::MsrEntry {
                index: access.index,
                value: access.value,
            };
            msrs::set(
                &self.shared.part,
                self.shared.vcpu_id,
                &[entry],
                &self.sysenter,
            )?;
        }
        self.set_rip(next_rip)?;
        self.finish_shadow(vp)?;
        Ok(control)
    }

    /// Handles an intercepted `#GP` (`VmConfig::intercept_msr_gp`).
    ///
    /// A kernel-mode `RDMSR`/`WRMSR` becomes an ordinary MSR exit. Every other `#GP` is the
    /// guest's own and is reflected unchanged.
    fn exception(
        &self,
        handler: &dyn VcpuExitHandler,
        vp: &WHV_VP_EXIT_CONTEXT,
        exception: &WHV_VP_EXCEPTION_CONTEXT,
    ) -> Flow {
        // SAFETY: both are raw views of initialized bitfield unions.
        let (info, exec) =
            unsafe { (exception.ExceptionInfo.AsUINT32, vp.ExecutionState.AsUINT16) };
        // Software traps carry different return-RIP semantics and cannot
        // be represented by the contract's hardware exception event.
        if info & 2 != 0 {
            return Err(hv_err(
                "reflect exception",
                format!(
                    "software exception {} at rip {:#x}",
                    exception.ExceptionType, vp.Rip
                ),
            ));
        }
        let count = usize::from(exception.InstructionByteCount).min(15);
        let msr = decode_msr_instruction(&exception.InstructionBytes[..count])
            .filter(|_| exception.ExceptionType == VECTOR_GENERAL_PROTECTION)
            .filter(|_| exec & EXEC_CPL_MASK == 0 && (info & 1 == 0 || exception.ErrorCode == 0));
        if let Some((is_write, instruction_len)) = msr {
            let gprs = self.shared.part.get_regs(
                "read MSR operands",
                self.shared.vcpu_id,
                &[WHvX64RegisterRcx, WHvX64RegisterRax, WHvX64RegisterRdx],
            )?;
            let access = MsrAccess {
                index: gprs.u64_at(0) as u32,
                is_write,
                value: if is_write {
                    join(gprs.u64_at(2), gprs.u64_at(1))
                } else {
                    0
                },
                instruction_len,
            };
            return self.msr(handler, vp, &access);
        }
        let event = X86PendingEvent::Exception {
            vector: exception.ExceptionType,
            error_code: (info & 1 != 0).then_some(exception.ErrorCode),
            payload: exception.ExceptionParameter,
        };
        interrupt::inject(&self.shared.part, self.shared.vcpu_id, event)?;
        Ok(None)
    }
}

#[cfg(test)]
mod exit_state_tests;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn msr_instructions_are_recognized_behind_prefixes() {
        assert_eq!(decode_msr_instruction(&[0x0F, 0x30, 0x90]), Some((true, 2)));
        assert_eq!(decode_msr_instruction(&[0x0F, 0x32]), Some((false, 2)));
        assert_eq!(decode_msr_instruction(&[0x48, 0x0F, 0x30]), Some((true, 3)));
        for other in [&[0x0F, 0x01][..], &[0x0F], &[], &[0x48], &[0xCD, 0x0D]] {
            assert_eq!(decode_msr_instruction(other), None, "{other:02x?}");
        }
    }

    #[test]
    fn msr_value_joins_edx_eax() {
        assert_eq!(
            join(0xFFFF_FFFF_0000_0001, 0xFFFF_FFFF_0000_0002),
            1 << 32 | 2
        );
    }
}
