//! Per-vCPU `WHvEmulator`: decodes port I/O and MMIO instructions and calls the exit handler.
//!
//! The emulator commits registers and RIP only after its last callback succeeds. Failing a
//! callback therefore leaves the vCPU on the instruction, which is how a read that ends in
//! `Control`, an injected exception, or a handler error keeps RIP unchanged. Elements a `REP`
//! string finished before that are retired here, whichever way the instruction was abandoned.

use std::any::Any;
use std::ffi::c_void;
use std::mem::size_of;
use std::panic::{AssertUnwindSafe, catch_unwind, resume_unwind};
use std::ptr::null_mut;

use fyrun_types::{
    ExitCompletion, Gpa, IoAccess, IoDirection, MmioAccess, VcpuExitHandler, VcpuExitReason,
    VcpuRunControl, VmmError,
};
use windows_sys::Win32::System::Hypervisor::*;

use crate::ffi::{Partition, hr_err, hv_err, report_teardown};
use crate::memory::{GuestMap, RamAccess};
use crate::string_io::{RepString, STRING_REGS};

const S_OK: i32 = 0;
const E_FAIL: i32 = 0x8000_4005_u32 as i32;
const STATUS_SUCCESSFUL: u32 = 1 << 0;
const PAGE_MASK: u64 = !0xFFF;

/// How an emulated instruction ended.
pub(crate) enum Outcome {
    /// Registers and RIP are committed. A `Control` from a write is carried here.
    Retired(Option<VcpuRunControl>),
    /// Only finished `REP` elements are committed; `completion` is still to apply. `control` is
    /// what an earlier write of the same instruction asked for.
    Aborted {
        completion: ExitCompletion,
        control: Option<VcpuRunControl>,
    },
}

/// What the emulator callbacks need from the vCPU.
#[derive(Clone, Copy)]
pub(crate) struct Target<'a> {
    pub(crate) part: &'a Partition,
    pub(crate) map: &'a GuestMap,
    pub(crate) vcpu_id: u32,
    pub(crate) handler: &'a dyn VcpuExitHandler,
}

enum Abort {
    Completion(ExitCompletion),
    Error(VmmError),
    Panic(Box<dyn Any + Send>),
}

struct CallContext<'a> {
    target: Target<'a>,
    instruction_len: u8,
    /// Page and direction of the faulting access, which is known to be a device access.
    fault: Option<(u64, IoDirection)>,
    /// Bytes of every write that succeeded, to a port, a device, or RAM.
    written: u64,
    control: Option<VcpuRunControl>,
    abort: Option<Abort>,
}

/// `WHvEmulator` handle used only by the thread that runs the owning vCPU.
pub(crate) struct Emulator {
    handle: *mut c_void,
}

// SAFETY: the handle has no thread affinity, and `&mut WhpVcpu` keeps its use exclusive.
unsafe impl Send for Emulator {}

impl Emulator {
    pub(crate) fn new() -> Result<Self, VmmError> {
        let callbacks = WHV_EMULATOR_CALLBACKS {
            Size: size_of::<WHV_EMULATOR_CALLBACKS>() as u32,
            Reserved: 0,
            WHvEmulatorIoPortCallback: Some(on_io_port),
            WHvEmulatorMemoryCallback: Some(on_memory),
            WHvEmulatorGetVirtualProcessorRegisters: Some(on_get_registers),
            WHvEmulatorSetVirtualProcessorRegisters: Some(on_set_registers),
            WHvEmulatorTranslateGvaPage: Some(on_translate),
        };
        let mut handle = null_mut();
        // SAFETY: `callbacks` is fully initialized and copied by the call.
        hr_err("WHvEmulatorCreateEmulator", unsafe {
            WHvEmulatorCreateEmulator(&callbacks, &mut handle)
        })?;
        Ok(Self { handle })
    }

    pub(crate) fn io(
        &self,
        target: Target<'_>,
        vp: &WHV_VP_EXIT_CONTEXT,
        io: &WHV_X64_IO_PORT_ACCESS_CONTEXT,
    ) -> Result<Outcome, VmmError> {
        const OP: &str = "WHvEmulatorTryIoEmulation";
        let mut ctx = CallContext::new(target, vp, None);
        let mut status = WHV_EMULATOR_STATUS::default();
        // SAFETY: every pointer outlives the call, and the callbacks cast the context back to the
        // `CallContext` that nothing else touches meanwhile.
        let hr = unsafe {
            WHvEmulatorTryIoEmulation(self.handle, (&raw mut ctx).cast(), vp, io, &mut status)
        };
        let describe = || format!("port {:#x} rip {:#x}", io.PortNumber, vp.Rip);
        ctx.finish(OP, hr, status, || RepString::from_io(vp, io), describe)
    }

    #[allow(non_upper_case_globals)]
    pub(crate) fn mmio(
        &self,
        target: Target<'_>,
        vp: &WHV_VP_EXIT_CONTEXT,
        access: &WHV_MEMORY_ACCESS_CONTEXT,
    ) -> Result<Outcome, VmmError> {
        const OP: &str = "WHvEmulatorTryMmioEmulation";
        // SAFETY: `AsUINT32` is the raw view of an initialized bitfield union.
        let kind = (unsafe { access.AccessInfo.AsUINT32 } & 0x3) as WHV_MEMORY_ACCESS_TYPE;
        let direction = match kind {
            WHvMemoryAccessRead => IoDirection::Read,
            WHvMemoryAccessWrite => IoDirection::Write,
            // Emulating a fetch would read device registers as instruction bytes.
            _ => {
                return Err(hv_err(
                    OP,
                    format!(
                        "instruction fetch from unmapped GPA {:#x} (rip {:#x})",
                        access.Gpa, vp.Rip
                    ),
                ));
            }
        };
        let fault = Some((access.Gpa & PAGE_MASK, direction));
        let mut ctx = CallContext::new(target, vp, fault);
        let mut status = WHV_EMULATOR_STATUS::default();
        // SAFETY: as in `io`.
        let hr = unsafe {
            WHvEmulatorTryMmioEmulation(self.handle, (&raw mut ctx).cast(), vp, access, &mut status)
        };
        let describe = || {
            let count = usize::from(access.InstructionByteCount).min(16);
            format!(
                "gpa {:#x} gva {:#x} rip {:#x} bytes {:02x?}",
                access.Gpa,
                access.Gva,
                vp.Rip,
                &access.InstructionBytes[..count]
            )
        };
        ctx.finish(
            OP,
            hr,
            status,
            || RepString::from_memory(vp, access),
            describe,
        )
    }
}

impl Drop for Emulator {
    fn drop(&mut self) {
        // SAFETY: `handle` came from `WHvEmulatorCreateEmulator` and is destroyed once.
        report_teardown("WHvEmulatorDestroyEmulator", unsafe {
            WHvEmulatorDestroyEmulator(self.handle)
        });
    }
}

impl<'a> CallContext<'a> {
    fn new(
        target: Target<'a>,
        vp: &WHV_VP_EXIT_CONTEXT,
        fault: Option<(u64, IoDirection)>,
    ) -> Self {
        Self {
            target,
            instruction_len: vp._bitfield & 0x0F,
            fault,
            written: 0,
            control: None,
            abort: None,
        }
    }

    /// Turns the emulator's result into an outcome.
    ///
    /// Unless the instruction retired, finished `REP` elements are committed first, so an error or
    /// a panic leaves a vCPU that resumes without repeating a device access.
    fn finish(
        mut self,
        op: &'static str,
        hr: i32,
        status: WHV_EMULATOR_STATUS,
        rep: impl Fn() -> Option<RepString>,
        describe: impl Fn() -> String,
    ) -> Result<Outcome, VmmError> {
        // SAFETY: `AsUINT32` is the raw view of an initialized bitfield union.
        let bits = unsafe { status.AsUINT32 };
        let abort = match (self.abort.take(), hr_err(op, hr)) {
            (Some(abort), _) => abort,
            (None, Err(err)) => Abort::Error(err),
            (None, Ok(())) if bits & STATUS_SUCCESSFUL != 0 => {
                return Ok(Outcome::Retired(self.control));
            }
            (None, Ok(())) => {
                Abort::Error(hv_err(op, format!("status {bits:#x} at {}", describe())))
            }
        };
        let retired = rep().map_or(Ok(()), |rep| self.retire_elements(rep));
        match (abort, retired) {
            (Abort::Completion(completion), Ok(())) => Ok(Outcome::Aborted {
                completion,
                control: self.control,
            }),
            (Abort::Error(err), Ok(())) => Err(err),
            (Abort::Completion(_), Err(lost)) => Err(lost),
            (Abort::Error(err), Err(lost)) => Err(hv_err(op, format!("{err}; then {lost}"))),
            (Abort::Panic(payload), retired) => {
                if let Err(lost) = retired {
                    eprintln!("[fyrun-hypervisor-whp] {lost} while a handler panic unwinds");
                }
                resume_unwind(payload)
            }
        }
    }

    fn retire_elements(&self, rep: RepString) -> Result<(), VmmError> {
        const OP: &str = "retire REP elements";
        let Target { part, vcpu_id, .. } = self.target;
        let now = part.get_regs(OP, vcpu_id, &STRING_REGS)?;
        let now = [now.u64_at(0), now.u64_at(1), now.u64_at(2)];
        match rep.advance(self.written, now) {
            Some(next) => part.set_u64s(OP, vcpu_id, &STRING_REGS, next),
            None => Ok(()),
        }
    }

    /// Runs one device access. `None` means the instruction must be abandoned.
    fn device(&mut self, reason: VcpuExitReason, direction: IoDirection) -> Option<u64> {
        use ExitCompletion as C;
        let completion = match self.target.handler.on_exit(self.target.vcpu_id, reason) {
            Ok(completion) => completion,
            Err(err) => {
                self.abort = Some(Abort::Error(err));
                return None;
            }
        };
        let is_io = matches!(reason, VcpuExitReason::IoPort(_));
        let value = match (direction, completion) {
            (IoDirection::Write, C::Continue) => 0,
            (IoDirection::Write, C::Control(control)) => {
                // The device consumed the write, so finish the instruction before returning.
                self.control.get_or_insert(control);
                0
            }
            (IoDirection::Read, C::IoRead { value }) if is_io => u64::from(value),
            (IoDirection::Read, C::MmioRead { value }) if !is_io => value,
            (
                _,
                C::Control(_)
                | C::InjectException { .. }
                | C::InjectInterrupt { .. }
                | C::AdvanceRip(_),
            ) => {
                self.abort = Some(Abort::Completion(completion));
                return None;
            }
            _ => {
                self.abort = Some(Abort::Error(hv_err(
                    "complete exit",
                    format!("{completion:?} does not answer {reason:?}"),
                )));
                return None;
            }
        };
        Some(value)
    }

    fn io_port(&mut self, access: &mut WHV_EMULATOR_IO_ACCESS_INFO) -> i32 {
        let direction = direction(access.Direction);
        let mask = width_mask(access.AccessSize) as u32;
        let reason = VcpuExitReason::IoPort(IoAccess {
            port: access.Port,
            size: access.AccessSize as u8,
            direction,
            data: access.Data & mask,
            instruction_len: self.instruction_len,
        });
        let Some(value) = self.device(reason, direction) else {
            return E_FAIL;
        };
        match direction {
            IoDirection::Read => access.Data = value as u32 & mask,
            IoDirection::Write => self.written += u64::from(access.AccessSize),
        }
        S_OK
    }

    fn memory(&mut self, access: &mut WHV_EMULATOR_MEMORY_ACCESS_INFO) -> i32 {
        let direction = direction(access.Direction);
        let len = usize::from(access.AccessSize).min(access.Data.len());
        let gpa = access.GpaAddress;
        // The faulting page is a device page; anything else may be RAM (string operands, stack
        // pushes, instruction bytes, or a read-only page that only faulted on write).
        if self.fault != Some((gpa & PAGE_MASK, direction)) {
            let bytes = &mut access.Data[..len];
            let served = match direction {
                IoDirection::Read => self.target.map.read_ram(gpa, bytes),
                IoDirection::Write => self.target.map.write_ram(gpa, bytes),
            };
            match served {
                Ok(RamAccess::Done) => {
                    if direction == IoDirection::Write {
                        self.written += len as u64;
                    }
                    return S_OK;
                }
                Ok(RamAccess::NotRam) => {}
                Err(err) => {
                    self.abort = Some(Abort::Error(err));
                    return E_FAIL;
                }
            }
        }
        let mut data = [0u8; 8];
        if direction == IoDirection::Write {
            data[..len].copy_from_slice(&access.Data[..len]);
        }
        let reason = VcpuExitReason::Mmio(MmioAccess {
            gpa: Gpa(gpa),
            size: len as u8,
            direction,
            data: u64::from_le_bytes(data),
            instruction_len: self.instruction_len,
        });
        let Some(value) = self.device(reason, direction) else {
            return E_FAIL;
        };
        match direction {
            IoDirection::Read => {
                access.Data[..len].copy_from_slice(&value.to_le_bytes()[..len]);
            }
            IoDirection::Write => self.written += len as u64,
        }
        S_OK
    }
}

fn direction(raw: u8) -> IoDirection {
    if raw == 0 {
        IoDirection::Read
    } else {
        IoDirection::Write
    }
}

fn width_mask(bytes: u16) -> u64 {
    u64::MAX >> (64 - u32::from(bytes.clamp(1, 8)) * 8)
}

/// Runs a callback body, holding a handler panic back from unwinding through the emulator DLL.
fn guarded(ctx: &mut CallContext<'_>, body: impl FnOnce(&mut CallContext<'_>) -> i32) -> i32 {
    match catch_unwind(AssertUnwindSafe(|| body(ctx))) {
        Ok(hr) => hr,
        Err(payload) => {
            ctx.abort = Some(Abort::Panic(payload));
            E_FAIL
        }
    }
}

unsafe extern "system" fn on_io_port(
    context: *const c_void,
    access: *mut WHV_EMULATOR_IO_ACCESS_INFO,
) -> i32 {
    // SAFETY: the emulator passes back the exclusive `CallContext` of the running call and a
    // valid access record.
    let (ctx, access) = unsafe { (&mut *context.cast_mut().cast::<CallContext>(), &mut *access) };
    guarded(ctx, |ctx| ctx.io_port(access))
}

unsafe extern "system" fn on_memory(
    context: *const c_void,
    access: *mut WHV_EMULATOR_MEMORY_ACCESS_INFO,
) -> i32 {
    // SAFETY: as in `on_io_port`.
    let (ctx, access) = unsafe { (&mut *context.cast_mut().cast::<CallContext>(), &mut *access) };
    guarded(ctx, |ctx| ctx.memory(access))
}

unsafe extern "system" fn on_get_registers(
    context: *const c_void,
    names: *const WHV_REGISTER_NAME,
    count: u32,
    values: *mut WHV_REGISTER_VALUE,
) -> i32 {
    // SAFETY: the context is the live `CallContext`; the emulator owns arrays of `count` elements.
    unsafe {
        let target = &(*context.cast::<CallContext>()).target;
        WHvGetVirtualProcessorRegisters(target.part.handle, target.vcpu_id, names, count, values)
    }
}

unsafe extern "system" fn on_set_registers(
    context: *const c_void,
    names: *const WHV_REGISTER_NAME,
    count: u32,
    values: *const WHV_REGISTER_VALUE,
) -> i32 {
    // SAFETY: as in `on_get_registers`.
    unsafe {
        let target = &(*context.cast::<CallContext>()).target;
        WHvSetVirtualProcessorRegisters(target.part.handle, target.vcpu_id, names, count, values)
    }
}

unsafe extern "system" fn on_translate(
    context: *const c_void,
    gva: u64,
    flags: WHV_TRANSLATE_GVA_FLAGS,
    result: *mut WHV_TRANSLATE_GVA_RESULT_CODE,
    gpa: *mut u64,
) -> i32 {
    let mut translation = WHV_TRANSLATE_GVA_RESULT::default();
    // SAFETY: the context is the live `CallContext`; `result` and `gpa` are valid out-pointers.
    unsafe {
        let target = &(*context.cast::<CallContext>()).target;
        let hr = WHvTranslateGva(
            target.part.handle,
            target.vcpu_id,
            gva,
            flags,
            &mut translation,
            gpa,
        );
        *result = translation.ResultCode;
        hr
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn width_masks_cover_every_operand_size() {
        assert_eq!(width_mask(1), 0xFF);
        assert_eq!(width_mask(2), 0xFFFF);
        assert_eq!(width_mask(4), 0xFFFF_FFFF);
        assert_eq!(width_mask(8), u64::MAX);
    }
}
