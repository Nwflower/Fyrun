use super::dispatch;
use crate::{
    platform::{
        Arm64Machine,
        gpu::hid_keymap::hid_usage_to_evdev,
        gpu_abi::{Handle, RvgWindowScroll},
    },
    smp::VcpuWake,
};
use fyrun_devices::virtio::{TABLET_ABS_MAX, VirtioInputInjector};
use fyrun_types::VmmError;
use std::sync::{Arc, Weak};

pub(super) struct WindowInput {
    keyboard: VirtioInputInjector,
    tablet: VirtioInputInjector,
    pub(super) wake: Arc<VcpuWake>,
    // The machine owns the GPU registration, which in turn owns this window.
    machine: Weak<Arm64Machine>,
}

impl WindowInput {
    pub(super) fn new(machine: &Arc<Arm64Machine>) -> Self {
        Self {
            keyboard: machine.keyboard(),
            tablet: machine.tablet(),
            wake: machine.wake().clone(),
            machine: Arc::downgrade(machine),
        }
    }
}

fn with_input(ctx: Handle, f: impl FnOnce(&WindowInput)) {
    dispatch(ctx, 0, |_, state| {
        let input = state.input.clone();
        drop(state);
        if let Some(input) = input
            && !input.wake.is_stopped()
        {
            f(&input);
        }
    });
}

fn inject(ctx: Handle, send: impl FnOnce(&WindowInput) -> Result<(), VmmError>) {
    with_input(ctx, |input| {
        // The device can be suspended or detached during teardown.
        if send(input).is_ok() {
            input.wake.notify_all();
        }
    });
}

fn scale(pixel: u16, size: u16) -> u32 {
    if size <= 1 {
        return 0;
    }
    let last = size - 1;
    (u64::from(pixel.min(last)) * u64::from(TABLET_ABS_MAX) / u64::from(last)) as u32
}

pub(super) extern "C" fn pointer(
    ctx: Handle,
    x: u16,
    y: u16,
    width: u16,
    height: u16,
    buttons: u32,
) {
    inject(ctx, |input| {
        input
            .tablet
            .send_pointer(scale(x, width), scale(y, height), buttons as u8 & 7)
    });
}

pub(super) extern "C" fn key(ctx: Handle, usage: u16, down: bool) {
    if let Some(code) = hid_usage_to_evdev(usage) {
        inject(ctx, |input| {
            input.keyboard.send_key(code, down)?;
            if let Some(machine) = input.machine.upgrade()
                && machine.vmapple().is_some()
                && let Ok(hid) = u8::try_from(usage)
                && matches!(hid, 4..=231)
            {
                let _ = machine
                    .devices()
                    .xhci
                    .key(crate::platform::UsbPorts::KEYBOARD, hid, down);
            }
            Ok(())
        });
    }
}

pub(super) unsafe extern "C" fn scroll(ctx: Handle, event: *const RvgWindowScroll) {
    // SAFETY: A non-null ABI event lends at least the size prefix. Do not
    // form a reference to the whole record before checking that prefix.
    if event.is_null()
        || unsafe { event.cast::<u32>().read() } < size_of::<RvgWindowScroll>() as u32
    {
        return;
    }
    // SAFETY: The advertised record covers notches_dy for this callback.
    let delta = unsafe { (*event).notches_dy };
    if delta != 0 {
        inject(ctx, |input| input.tablet.send_scroll(delta));
    }
}

pub(super) extern "C" fn resume(ctx: Handle) {
    with_input(ctx, |input| {
        if let Some(machine) = input.machine.upgrade()
            && machine.gate.frozen()
            // Never wait on the UI thread for a snapshot or thaw CPUs during one.
            && let Ok(_guard) = machine.gate.management.try_lock()
            && machine.gate.frozen()
            && let Err(e) = machine.gate.resume(&machine)
        {
            eprintln!("ARM64 window resume: {e}");
        }
    });
}
