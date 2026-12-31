//! The immutable RGBA snapshot outlives the machine lock during encoding.
use crate::control::snapshot as control_snapshot;
use crate::{Machine, device};
use fyrun_control::protocol::{ControlError, DisplayInfoSnapshot};
use fyrun_devices::virtio::GpuDisplay;
use std::io::Write;

pub fn info(machine: &Machine) -> Option<DisplayInfoSnapshot> {
    let frame = machine.gpu_display(0).ok()?;
    Some(DisplayInfoSnapshot {
        width: frame.width,
        height: frame.height,
        active: frame.active,
        frame_count: frame.frame_count,
    })
}
pub fn frame(machine: &Machine) -> Result<GpuDisplay, ControlError> {
    if machine.endpoints.gpu.is_none() && machine.native_device().is_none() {
        return Err(ControlError::no_display("no GPU display"));
    }
    let frame = machine
        .gpu_display(0)
        .map_err(|e| ControlError::vm_state(e.to_string()))?;
    if !frame.active {
        return Err(ControlError::no_display("scanout 0 inactive"));
    }
    Ok(frame)
}
pub fn save(frame: GpuDisplay, path: &str) -> Result<usize, ControlError> {
    let png = frame
        .encode_png()
        .map_err(|e| ControlError::vm_state(e.to_string()))?;
    control_snapshot::publish(path, png.len() as u64, |w| {
        w.write_all(&png).map_err(device)
    })
    .map_err(|e| ControlError::vm_state(e.to_string()))?;
    Ok(png.len())
}

pub(crate) fn native_frame(
    dev: &crate::gpu::dylib::Device,
    index: u32,
) -> crate::Result<GpuDisplay> {
    use crate::gpu_abi::{Handle, Release};
    use std::ptr::null_mut;
    struct Frame(Handle, Release);
    impl Drop for Frame {
        fn drop(&mut self) {
            // SAFETY: Sole owned frame. NULL is permitted. Pixel use ended before drop.
            unsafe { (self.1)(self.0) }
        }
    }
    let (Some(read), Some(release)) = (dev.ext.display_frame_at, dev.ext.display_frame_release)
    else {
        return Err(device("native display readback unavailable"));
    };
    let (mut count, mut width, mut height) = (0, 0, 0);
    let (mut handle, mut pixels) = (null_mut(), null_mut());
    // SAFETY: The device is pinned. Outputs are distinct writable locals. A zero
    // count requests a fresh frame, held below until all bytes have been copied.
    let status = unsafe {
        read(
            dev.h.as_ptr(),
            index,
            &mut count,
            &mut handle,
            &mut pixels,
            &mut width,
            &mut height,
        )
    };
    let _frame = Frame(handle, release);
    crate::gpu_stream::status(status, &[])?;
    let len = (width as usize)
        .checked_mul(height as usize)
        .and_then(|n| n.checked_mul(4))
        .filter(|&n| n > 0 && n <= isize::MAX as usize)
        .ok_or_else(|| device("invalid native frame dimensions"))?;
    if pixels.is_null() || handle.is_null() {
        return Err(device("empty native GPU frame"));
    }
    // SAFETY: A successful frame owns width*height immutable BGRX/BGRA pixels until release.
    let mut rgba = unsafe { std::slice::from_raw_parts(pixels, len) }.to_vec();
    for pixel in rgba.as_chunks_mut::<4>().0 {
        pixel.swap(0, 2);
        // Native scanout surfaces are opaque BGRX8888 (macOS Metal leaves byte 3 = 0).
        pixel[3] = 0xFF;
    }
    Ok(GpuDisplay {
        width,
        height,
        active: true,
        frame_count: count,
        rgba: rgba.into(),
        cursor: Default::default(),
    })
}
