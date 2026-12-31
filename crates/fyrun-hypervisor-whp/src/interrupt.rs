//! MSI decoding for `WHvRequestInterrupt` and pending-event encoding for direct injection.

use fyrun_types::{MsiMessage, VmmError, X86PendingEvent};
use windows_sys::Win32::System::Hypervisor::*;

use crate::ffi::{Partition, RegValues, hr_err, hv_err, reg64};

const RFLAGS_IF: u64 = 1 << 9;
const INTERRUPT_SHADOW: u64 = 1 << 0;
const NMI_MASKED: u64 = 1 << 1;
const EVENT_PENDING: u64 = 1 << 0;
pub(crate) const STARTUP_SUSPEND: u64 = 1 << 0;
pub(crate) const HALT_SUSPEND: u64 = 1 << 1;
const VECTOR_PAGE_FAULT: u8 = 14;
const EXCEPTION_VECTORS: u8 = 32;

const DELIVERY_FIXED: u32 = 0;
const DELIVERY_LOWEST_PRIORITY: u32 = 1;
const DELIVERY_NMI: u32 = 4;
const DELIVERY_INIT: u32 = 5;

/// Decodes an x86 MSI (Intel SDM vol. 3, "Message Signalled Interrupts").
///
/// Returns `None` for a level-triggered de-assert, which has no effect on a local APIC. An x2APIC
/// partition takes 32-bit destinations, so the 8-bit physical broadcast ID has to be widened.
fn decode_msi(msg: MsiMessage, x2apic: bool) -> Result<Option<WHV_INTERRUPT_CONTROL>, VmmError> {
    let invalid = |why: &str| {
        VmmError::Device(format!(
            "MSI address {:#x} data {:#x}: {why}",
            msg.address, msg.data
        ))
    };
    if msg.address >> 20 != 0xFEE {
        return Err(invalid("address is outside 0xFEEx_xxxx"));
    }
    let redirection_hint = msg.address & (1 << 3) != 0;
    let logical = msg.address & (1 << 2) != 0;
    let destination = match (msg.address >> 12) as u32 & 0xFF {
        0xFF if x2apic && !logical => u32::MAX,
        id => id,
    };
    let vector = msg.data & 0xFF;
    let assert = msg.data & (1 << 14) != 0;
    let level = msg.data & (1 << 15) != 0;
    if level && !assert {
        return Ok(None);
    }
    let (kind, vector) = match (msg.data >> 8) & 0x7 {
        DELIVERY_FIXED | DELIVERY_LOWEST_PRIORITY if vector < 16 => {
            return Err(invalid("vectors 0-15 are reserved"));
        }
        // The redirection hint asks for the lowest-priority CPU of a logical destination set.
        DELIVERY_FIXED if redirection_hint && logical => {
            (WHvX64InterruptTypeLowestPriority, vector)
        }
        DELIVERY_FIXED => (WHvX64InterruptTypeFixed, vector),
        DELIVERY_LOWEST_PRIORITY => (WHvX64InterruptTypeLowestPriority, vector),
        // WHP refuses an NMI request that carries a vector; hardware ignores the field.
        DELIVERY_NMI => (WHvX64InterruptTypeNmi, 0),
        DELIVERY_INIT => (WHvX64InterruptTypeInit, 0),
        _ => return Err(invalid("WHP cannot deliver SMI, ExtINT, or reserved modes")),
    };
    Ok(Some(WHV_INTERRUPT_CONTROL {
        _bitfield: kind as u64 | u64::from(logical) << 8 | u64::from(level) << 12,
        Destination: destination,
        Vector: vector,
    }))
}

pub(crate) fn request_msi(part: &Partition, msg: MsiMessage, x2apic: bool) -> Result<(), VmmError> {
    let Some(control) = decode_msi(msg, x2apic)? else {
        return Ok(());
    };
    request(part, control)
}

fn request(part: &Partition, control: WHV_INTERRUPT_CONTROL) -> Result<(), VmmError> {
    // SAFETY: `control` outlives the call and its size is passed alongside.
    hr_err("WHvRequestInterrupt", unsafe {
        WHvRequestInterrupt(
            part.handle,
            &control,
            size_of::<WHV_INTERRUPT_CONTROL>() as u32,
        )
    })
}

pub(crate) fn startup(part: &Partition, sender: u32, count: u32, icr: u64) -> Result<(), VmmError> {
    route_startup(sender, count, icr, |control| request(part, control))
}

// Intel SDM vol. 3, Interrupt Command Register, xAPIC format.
#[allow(non_upper_case_globals)]
fn route_startup(
    sender: u32,
    count: u32,
    icr: u64,
    mut send: impl FnMut(WHV_INTERRUPT_CONTROL) -> Result<(), VmmError>,
) -> Result<(), VmmError> {
    let kind = (icr >> 8) & 7;
    let level = (icr >> 15) & 1;
    let vector = match kind as i32 {
        WHvX64InterruptTypeInit if level == 1 && icr & (1 << 14) == 0 => return Ok(()),
        WHvX64InterruptTypeInit => 0,
        WHvX64InterruptTypeSipi => icr as u8,
        _ => return Err(hv_err("startup IPI", "unexpected delivery mode")),
    };
    let shorthand = (icr >> 18) & 3;
    let logical = shorthand == 0 && icr & (1 << 11) != 0;
    let mut deliver = |id| {
        send(WHV_INTERRUPT_CONTROL {
            _bitfield: kind | (u64::from(logical) << 8) | (level << 12),
            Destination: id,
            Vector: vector.into(),
        })
    };
    match shorthand {
        0 => deliver((icr >> 56) as u32),
        1 => deliver(sender),
        _ => (0..count)
            .filter(|&id| shorthand == 2 || id != sender)
            .try_for_each(deliver),
    }
}

fn encode(kind: WHV_X64_PENDING_INTERRUPTION_TYPE, vector: u8, error_code: Option<u32>) -> u64 {
    EVENT_PENDING
        | (kind as u64) << 1
        | u64::from(error_code.is_some()) << 4
        | u64::from(vector) << 16
        | u64::from(error_code.unwrap_or(0)) << 32
}

/// One register write of an event change, with the value that undoes it.
struct Change {
    name: WHV_REGISTER_NAME,
    new: WHV_REGISTER_VALUE,
    old: WHV_REGISTER_VALUE,
}

/// Applies `changes` in order. If one fails, restores the earlier ones and says so if that fails.
fn commit(
    changes: &[Change],
    mut write: impl FnMut(WHV_REGISTER_NAME, WHV_REGISTER_VALUE) -> Result<(), VmmError>,
) -> Result<(), VmmError> {
    for (done, change) in changes.iter().enumerate() {
        let Err(cause) = write(change.name, change.new) else {
            continue;
        };
        let lost: Vec<String> = changes[..done]
            .iter()
            .rev()
            .filter_map(|undo| write(undo.name, undo.old).err())
            .map(|err| err.to_string())
            .collect();
        if lost.is_empty() {
            return Err(cause);
        }
        return Err(hv_err(
            "queue event",
            format!("{cause}; previous state not restored: {}", lost.join("; ")),
        ));
    }
    Ok(())
}

/// Checks that the vCPU can take `event` and returns its `WHvRegisterPendingInterruption` bits.
///
/// WHP drops an external interrupt written while `RFLAGS.IF = 0`, and fails the next entry when
/// one is written under an STI/MOV-SS shadow. Both are reported here instead of losing the event.
fn admit(event: X86PendingEvent, rflags: u64, shadow: u64, activity: u64) -> Result<u64, VmmError> {
    let refuse = |why: String| Err(hv_err("queue event", why));
    if event != X86PendingEvent::None && activity & STARTUP_SUSPEND != 0 {
        return refuse("vCPU is waiting for SIPI".into());
    }
    match event {
        X86PendingEvent::None => Ok(0),
        X86PendingEvent::Interrupt { vector } => {
            if rflags & RFLAGS_IF == 0 || shadow & INTERRUPT_SHADOW != 0 {
                return refuse(format!(
                    "vCPU cannot accept interrupt {vector:#x} (IF=0 or shadow)"
                ));
            }
            Ok(encode(WHvX64PendingInterrupt, vector, None))
        }
        X86PendingEvent::Nmi if shadow & NMI_MASKED != 0 => refuse("NMIs are masked".into()),
        X86PendingEvent::Nmi => Ok(encode(WHvX64PendingNmi, 2, None)),
        X86PendingEvent::Exception { vector, .. } if vector >= EXCEPTION_VECTORS => {
            refuse(format!("vector {vector:#x} is not an exception"))
        }
        X86PendingEvent::Exception {
            vector, error_code, ..
        } => Ok(encode(WHvX64PendingException, vector, error_code)),
    }
}

/// Replaces whatever event is queued with `event`, or leaves everything as it was.
///
/// The hypervisor latches an NMI as soon as it is written: clearing the register afterwards does
/// not withdraw it, and writing it again queues a second one.
pub(crate) fn replace(
    part: &Partition,
    vcpu_id: u32,
    event: X86PendingEvent,
) -> Result<(), VmmError> {
    queue(part, vcpu_id, event, true)
}

/// Queues `event` for the next entry, waking a vCPU that sits in `HLT` inside the hypervisor.
pub(crate) fn inject(
    part: &Partition,
    vcpu_id: u32,
    event: X86PendingEvent,
) -> Result<(), VmmError> {
    queue(part, vcpu_id, event, false)
}

fn queue(
    part: &Partition,
    vcpu_id: u32,
    event: X86PendingEvent,
    replace: bool,
) -> Result<(), VmmError> {
    const OP: &str = "queue event";
    let state = part.get_regs(
        OP,
        vcpu_id,
        &[
            WHvX64RegisterRflags,
            WHvRegisterInterruptState,
            WHvRegisterInternalActivityState,
            WHvX64RegisterCr2,
            WHvRegisterPendingEvent,
            WHvRegisterPendingInterruption,
        ],
    )?;
    let (activity, cr2) = (state.u64_at(2), state.u64_at(3));
    let current = decode(state.u64_at(5), dwords(&state.0[4]), cr2)?;
    if replace && current == event {
        return Ok(());
    }
    if !replace && current != X86PendingEvent::None {
        return Err(hv_err(OP, "another event is still pending"));
    }
    if current == X86PendingEvent::Nmi {
        return Err(hv_err(OP, "WHP cannot withdraw a queued NMI"));
    }
    let bits = admit(event, state.u64_at(0), state.u64_at(1), activity)?;

    // Everything that can be refused has been. The interruption goes last because a written NMI
    // could not be rolled back.
    let mut changes = Vec::with_capacity(4);
    let mut change = |name, new, index: usize| {
        changes.push(Change {
            name,
            new: reg64(new),
            old: state.0[index],
        });
    };
    if let X86PendingEvent::Exception {
        vector: VECTOR_PAGE_FAULT,
        payload,
        ..
    } = event
    {
        change(WHvX64RegisterCr2, payload, 3);
    }
    if event != X86PendingEvent::None && activity & HALT_SUSPEND != 0 {
        change(WHvRegisterInternalActivityState, 0, 2);
    }
    if state.u64_at(4) & EVENT_PENDING != 0 {
        change(WHvRegisterPendingEvent, 0, 4);
    }
    change(WHvRegisterPendingInterruption, bits, 5);
    commit(&changes, |name, value| {
        part.set_regs(OP, vcpu_id, &[name], &RegValues([value]))
    })
}

fn dwords(value: &WHV_REGISTER_VALUE) -> [u32; 4] {
    // SAFETY: every bit pattern is a valid `u32` array, and the union is fully initialized.
    unsafe { value.Reg128.Dword }
}

/// Reads the event WHP will deliver at the next entry.
pub(crate) fn pending_event(part: &Partition, vcpu_id: u32) -> Result<X86PendingEvent, VmmError> {
    let state = part.get_regs(
        "read pending event",
        vcpu_id,
        &[
            WHvRegisterPendingInterruption,
            WHvRegisterPendingEvent,
            WHvX64RegisterCr2,
        ],
    )?;
    decode(state.u64_at(0), dwords(&state.0[1]), state.u64_at(2))
}

fn decode(interruption: u64, event: [u32; 4], cr2: u64) -> Result<X86PendingEvent, VmmError> {
    if interruption & u64::from(event[0]) & EVENT_PENDING != 0 {
        return Err(hv_err(
            "read pending event",
            "both WHP event slots are pending",
        ));
    }
    let unknown = |what: &str, kind: i32| {
        Err(hv_err(
            "read pending event",
            format!("unknown {what} type {kind}"),
        ))
    };
    #[allow(non_upper_case_globals)]
    if interruption & EVENT_PENDING != 0 {
        let vector = (interruption >> 16) as u8;
        let error_code = (interruption & (1 << 4) != 0).then_some((interruption >> 32) as u32);
        return match (interruption >> 1) as i32 & 0x7 {
            WHvX64PendingInterrupt => Ok(X86PendingEvent::Interrupt { vector }),
            WHvX64PendingNmi => Ok(X86PendingEvent::Nmi),
            WHvX64PendingException => Ok(X86PendingEvent::Exception {
                vector,
                error_code,
                payload: if vector == VECTOR_PAGE_FAULT { cr2 } else { 0 },
            }),
            other => unknown("interruption", other),
        };
    }
    // The instruction emulator queues its own faults in `WHvRegisterPendingEvent`. The register
    // keeps its last contents after delivery, with only the pending bit cleared.
    if u64::from(event[0]) & EVENT_PENDING == 0 {
        return Ok(X86PendingEvent::None);
    }
    #[allow(non_upper_case_globals)]
    match (event[0] >> 1) as i32 & 0x7 {
        WHvX64PendingEventException => Ok(X86PendingEvent::Exception {
            vector: (event[0] >> 16) as u8,
            error_code: (event[0] & (1 << 8) != 0).then_some(event[1]),
            payload: u64::from(event[2]) | u64::from(event[3]) << 32,
        }),
        WHvX64PendingEventExtInt => Ok(X86PendingEvent::Interrupt {
            vector: (event[0] >> 8) as u8,
        }),
        other => unknown("pending event", other),
    }
}

/// Reports whether a vCPU halted inside the hypervisor would accept an external interrupt.
pub(crate) fn halted_and_interruptible(part: &Partition, vcpu_id: u32) -> Result<bool, VmmError> {
    let state = part.get_regs(
        "read interruptibility",
        vcpu_id,
        &[
            WHvX64RegisterRflags,
            WHvRegisterInterruptState,
            WHvRegisterInternalActivityState,
        ],
    )?;
    Ok(state.u64_at(0) & RFLAGS_IF != 0
        && state.u64_at(1) & INTERRUPT_SHADOW == 0
        && state.u64_at(2) & HALT_SUSPEND != 0)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn msi(address: u64, data: u32) -> MsiMessage {
        MsiMessage { address, data }
    }

    fn fields(msg: MsiMessage) -> (u64, u32, u32) {
        let c = decode_msi(msg, false)
            .expect("valid MSI")
            .expect("delivered MSI");
        (c._bitfield, c.Destination, c.Vector)
    }

    #[test]
    fn startup_routes_the_icr_without_resetting_on_level_deassert() {
        let route = |icr| {
            let mut sent = Vec::new();
            route_startup(1, 3, icr, |c| {
                sent.push((c._bitfield, c.Destination, c.Vector));
                Ok(())
            })
            .unwrap();
            sent
        };
        assert_eq!(route(0x0100_0000_0000_0602), [(6, 1, 2)]);
        assert_eq!(route(0x0200_0000_0000_0d00), [(0x105, 2, 0)]);
        assert_eq!(route(0x4_0602), [(6, 1, 2)]);
        assert_eq!(route(0x8_0602), [(6, 0, 2), (6, 1, 2), (6, 2, 2)]);
        assert_eq!(route(0xc_c500), [(0x1005, 0, 0), (0x1005, 2, 0)]);
        assert!(route(0xc_8500).is_empty());
        assert!(route_startup(0, 2, 0x40, |_| unreachable!()).is_err());
    }

    #[test]
    fn msi_fields_are_decoded() {
        assert_eq!(fields(msi(0xFEE0_3000, 0x0041)), (0, 3, 0x41));
        assert_eq!(fields(msi(0xFEE0_3004, 0x0041)), (1 << 8, 3, 0x41));
        assert_eq!(fields(msi(0xFEE0_300C, 0x0041)), (1 | 1 << 8, 3, 0x41));
        assert_eq!(fields(msi(0xFEE0_3008, 0x0041)), (0, 3, 0x41));
        assert_eq!(fields(msi(0xFEEF_F000, 0xC141)), (1 | 1 << 12, 0xFF, 0x41));
        assert_eq!(fields(msi(0xFEE0_1000, 0x0420)), (4, 1, 0));
        let x2apic_destination = |address| {
            let c = decode_msi(msi(address, 0x41), true).expect("valid MSI");
            c.map(|c| c.Destination)
        };
        assert_eq!(x2apic_destination(0xFEEF_F000), Some(u32::MAX));
        assert_eq!(x2apic_destination(0xFEEF_F004), Some(0xFF));
        assert_eq!(x2apic_destination(0xFEE0_3000), Some(3));
    }

    #[test]
    fn undeliverable_msis_are_errors_and_deassert_is_a_no_op() {
        assert!(decode_msi(msi(0xFEE0_0000, 0x8041), false).is_ok_and(|c| c.is_none()));
        for bad in [
            msi(0xFED0_0000, 0x41),
            msi(0x1_FEE0_0000, 0x41),
            msi(0xFEE0_0000, 0x0F),
            msi(0xFEE0_0000, 0x0200),
            msi(0xFEE0_0000, 0x0741),
        ] {
            assert!(decode_msi(bad, false).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn pending_event_bits_round_trip() {
        let none = [0u32; 4];
        assert!(decode(1, [1, 0, 0, 0], 0).is_err());
        assert_eq!(decode(0, none, 0), Ok(X86PendingEvent::None));
        assert_eq!(
            decode(encode(WHvX64PendingInterrupt, 0x41, None), none, 0),
            Ok(X86PendingEvent::Interrupt { vector: 0x41 })
        );
        let page_fault = X86PendingEvent::Exception {
            vector: 14,
            error_code: Some(2),
            payload: 0xDEAD_0000,
        };
        assert_eq!(
            decode(
                encode(WHvX64PendingException, 14, Some(2)),
                none,
                0xDEAD_0000
            ),
            Ok(page_fault)
        );
        // Measured `WHvRegisterPendingEvent` contents before and after delivery.
        assert_eq!(
            decode(0, [0x000E_0101, 2, 0xDEAD_0000, 0], 0),
            Ok(page_fault)
        );
        assert_eq!(
            decode(0, [0x000E_0100, 2, 0xDEAD_0000, 0], 0),
            Ok(X86PendingEvent::None)
        );
    }

    #[test]
    fn failed_event_change_is_rolled_back_or_reported() {
        let step = |name, new, old| Change {
            name,
            new: reg64(new),
            old: reg64(old),
        };
        let changes = [step(1, 10, 1), step(2, 20, 2), step(3, 30, 3)];
        // Fails every write of the listed `(register, value)` pairs.
        let commit_with = |failing: &[(i32, u32)]| {
            let mut regs = [0, 1, 2, 3u32];
            let result = commit(&changes, |name, value| {
                let value = dwords(&value)[0];
                if failing.contains(&(name, value)) {
                    return Err(hv_err("write", format!("{name}={value}")));
                }
                regs[name as usize] = value;
                Ok(())
            });
            (regs, result)
        };
        assert_eq!(commit_with(&[]), ([0, 10, 20, 30], Ok(())));
        assert_eq!(
            commit_with(&[(3, 30)]),
            ([0, 1, 2, 3], Err(hv_err("write", "3=30")))
        );
        let (regs, result) = commit_with(&[(3, 30), (2, 2)]);
        assert_eq!(regs, [0, 1, 20, 3], "the other register is still restored");
        let text = result.expect_err("write failed").to_string();
        assert!(text.contains("3=30") && text.contains("not restored"));
        assert!(text.contains("2=2"), "{text}");
    }
}
