//! Private Win32 completion port. Even synchronous success on this handle
//! queues a packet (FILE_SKIP_COMPLETION_PORT_ON_SUCCESS is never enabled).
use super::native::{BATCH, Transfer};
use crate::{AsyncIoDriverKind, VmmError, raw::io_error};
use std::{
    cell::UnsafeCell,
    fs::File,
    io,
    os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle, RawHandle},
    pin::Pin,
    ptr,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

pub(crate) const KIND: AsyncIoDriverKind = AsyncIoDriverKind::WindowsIocp;
const ERROR_OPERATION_ABORTED: i32 = 995;
const ERROR_IO_INCOMPLETE: i32 = 996;
const ERROR_NOT_FOUND: i32 = 1168;

#[repr(C)]
#[derive(Default)]
struct Overlapped {
    internal: usize,
    high: usize,
    offset: u32,
    offset_high: u32,
    event: usize,
}

#[repr(C)]
#[derive(Default, Clone, Copy)]
struct Entry {
    key: usize,
    overlapped: *mut Overlapped,
    internal: usize,
    transferred: u32,
}

#[link(name = "kernel32")]
unsafe extern "system" {
    fn CreateIoCompletionPort(
        file: RawHandle,
        existing: RawHandle,
        key: usize,
        threads: u32,
    ) -> RawHandle;
    fn GetQueuedCompletionStatusEx(
        port: RawHandle,
        entries: *mut Entry,
        count: u32,
        removed: *mut u32,
        timeout: u32,
        alertable: i32,
    ) -> i32;
    fn GetOverlappedResult(file: RawHandle, op: *mut Overlapped, bytes: *mut u32, wait: i32)
    -> i32;
    fn ReadFile(
        file: RawHandle,
        buffer: *mut u8,
        size: u32,
        bytes: *mut u32,
        op: *mut Overlapped,
    ) -> i32;
    fn WriteFile(
        file: RawHandle,
        buffer: *const u8,
        size: u32,
        bytes: *mut u32,
        op: *mut Overlapped,
    ) -> i32;
    fn FlushFileBuffers(file: RawHandle) -> i32;
    fn CancelIoEx(file: RawHandle, op: *mut Overlapped) -> i32;
    fn PostQueuedCompletionStatus(
        port: RawHandle,
        bytes: u32,
        key: usize,
        op: *mut Overlapped,
    ) -> i32;
}

pub(crate) struct Port {
    file: File,
    handle: OwnedHandle,
    cancelled: AtomicBool,
}

impl Port {
    pub fn cancel(&self) -> Result<(), VmmError> {
        self.cancelled.store(true, Ordering::Release);
        // SAFETY: this is the engine's private overlapped file. The issuer
        // still owns every operation and waits for its terminal packet.
        let ok = unsafe { CancelIoEx(self.file.as_raw_handle(), ptr::null_mut()) };
        let result = if ok == 0 {
            let e = io::Error::last_os_error();
            if e.raw_os_error() == Some(ERROR_NOT_FOUND) {
                Ok(())
            } else {
                Err(io_error(e))
            }
        } else {
            Ok(())
        };
        // SAFETY: null is reserved for wakeups and carries no borrowed memory.
        if unsafe { PostQueuedCompletionStatus(self.handle.as_raw_handle(), 0, 0, ptr::null_mut()) }
            == 0
        {
            return Err(VmmError::Storage(format!(
                "IOCP wake: {}, cancel: {result:?}",
                io::Error::last_os_error()
            )));
        }
        result
    }
}

pub(crate) struct Driver {
    pub port: Arc<Port>,
    read_only: bool,
    failed: bool,
}

// A last-resort wait also covers unwinding and failure to dequeue. A failed
// port is never reused, so any unread packets cannot match a later allocation.
struct Operation<'a> {
    file: &'a File,
    block: Pin<Box<UnsafeCell<Overlapped>>>,
    pending: bool,
}

impl Operation<'_> {
    fn result(&self, wait: bool) -> io::Result<()> {
        let mut bytes = 0;
        // SAFETY: the handle, pinned block and transfer buffer remain live
        // throughout the call. Only Win32 accesses the block while pending.
        if unsafe {
            GetOverlappedResult(
                self.file.as_raw_handle(),
                self.block.get(),
                &mut bytes,
                i32::from(wait),
            )
        } != 0
        {
            Ok(())
        } else {
            Err(io::Error::last_os_error())
        }
    }

    fn wait_step(&self) -> bool {
        match self.result(false) {
            Ok(()) => return true,
            Err(e) if e.raw_os_error() == Some(ERROR_IO_INCOMPLETE) => {}
            Err(e) => {
                if e.raw_os_error() != Some(ERROR_OPERATION_ABORTED) {
                    eprintln!("fyrun-storage: IOCP emergency completion: {e}");
                }
                return true;
            }
        }
        // With hEvent == NULL the wait can succeed because *another* I/O
        // signalled the file. Only the next nonblocking probe can retire us.
        if let Err(e) = self.result(true)
            && !matches!(
                e.raw_os_error(),
                Some(ERROR_IO_INCOMPLETE | ERROR_OPERATION_ABORTED)
            )
        {
            eprintln!("fyrun-storage: IOCP emergency wait: {e}");
        }
        false
    }
}

impl Drop for Operation<'_> {
    fn drop(&mut self) {
        if !self.pending {
            return;
        }
        // SAFETY: cancel only this pinned operation. Neither a successful
        // cancellation request nor ERROR_NOT_FOUND releases its storage.
        if unsafe { CancelIoEx(self.file.as_raw_handle(), self.block.get()) } == 0 {
            let error = io::Error::last_os_error();
            if error.raw_os_error() != Some(ERROR_NOT_FOUND) {
                eprintln!("fyrun-storage: IOCP emergency cancellation: {error}");
            }
        }
        while !self.wait_step() {
            std::thread::yield_now();
        }
    }
}

impl Driver {
    pub fn open(file: File, read_only: bool) -> Result<Option<Self>, VmmError> {
        // SAFETY: ReOpenFile supplied a new overlapped handle with no association.
        let h = unsafe { CreateIoCompletionPort(file.as_raw_handle(), ptr::null_mut(), 1, 1) };
        if h.is_null() {
            return Err(io_error(io::Error::last_os_error()));
        }
        // SAFETY: the new port is owned exactly once and lives through reaping.
        let handle = unsafe { OwnedHandle::from_raw_handle(h) };
        Ok(Some(Self {
            port: Arc::new(Port {
                file,
                handle,
                cancelled: AtomicBool::new(false),
            }),
            read_only,
            failed: false,
        }))
    }

    pub fn flush(&mut self) -> Result<(), VmmError> {
        // SAFETY: live writable handle, after retiring earlier operations.
        if !self.read_only && unsafe { FlushFileBuffers(self.port.file.as_raw_handle()) } == 0 {
            return Err(io_error(io::Error::last_os_error()));
        }
        Ok(())
    }

    pub fn execute(&mut self, batch: &mut [Transfer]) {
        let file = &self.port.file;
        let mut ops = Vec::with_capacity(batch.len());
        let mut pending = 0;
        for transfer in batch.iter_mut() {
            let at = transfer.offset();
            let mut op = Operation {
                file,
                pending: false,
                block: Box::pin(UnsafeCell::new(Overlapped {
                    offset: at as u32,
                    offset_high: (at >> 32) as u32,
                    ..Overlapped::default()
                })),
            };
            if self.failed || self.port.cancelled.load(Ordering::Acquire) {
                transfer.result = Err(VmmError::Storage("IOCP stopped".into()));
            } else {
                let h = file.as_raw_handle();
                let len = transfer.len() as u32;
                let buf = transfer.buffer();
                // SAFETY: distinct owned allocations and pinned control blocks
                // remain live without buffer access until their packet or guard wait.
                let ok = unsafe {
                    if transfer.read() {
                        ReadFile(h, buf, len, ptr::null_mut(), op.block.get())
                    } else {
                        WriteFile(h, buf, len, ptr::null_mut(), op.block.get())
                    }
                };
                let error = (ok == 0).then(io::Error::last_os_error);
                if let Some(e) = error
                    && e.raw_os_error() != Some(997)
                {
                    transfer.result = Err(io_error(e));
                } else {
                    op.pending = true;
                    pending += 1;
                }
            }
            ops.push(op);
        }
        // A cancellation racing the last issue may precede ReadFile/WriteFile.
        if self.port.cancelled.load(Ordering::Acquire)
            && let Err(e) = self.port.cancel()
        {
            eprintln!("fyrun-storage: IOCP cancellation retry: {e:?}");
        }
        let mut entries = [Entry::default(); BATCH];
        while pending > 0 {
            let mut removed = 0;
            // SAFETY: exclusive reaper with BATCH writable entry slots and live port.
            if unsafe {
                GetQueuedCompletionStatusEx(
                    self.port.handle.as_raw_handle(),
                    entries.as_mut_ptr(),
                    BATCH as u32,
                    &mut removed,
                    u32::MAX,
                    0,
                )
            } == 0
            {
                let e = io_error(io::Error::last_os_error());
                self.failed = true;
                for (op, transfer) in ops.iter().zip(batch.iter_mut()) {
                    if op.pending {
                        transfer.result = Err(e.clone());
                    }
                }
                return;
            }
            for entry in &entries[..removed as usize] {
                if entry.overlapped.is_null() {
                    continue;
                }
                let Some(i) = ops
                    .iter()
                    .position(|op| op.pending && op.block.get() == entry.overlapped)
                else {
                    eprintln!("fyrun-storage: unexpected IOCP packet");
                    continue;
                };
                ops[i].pending = false;
                pending -= 1;
                let transfer = &mut batch[i];
                // SAFETY: packet identifies this operation, now complete.
                let status = unsafe { (*ops[i].block.get()).internal as u32 };
                if status != 0 || entry.transferred as usize != transfer.len() {
                    transfer.result = Err(VmmError::Storage(format!(
                        "IOCP status {status:#x}, transferred {} of {}",
                        entry.transferred,
                        transfer.len()
                    )));
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Read;

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn WaitForSingleObject(handle: RawHandle, milliseconds: u32) -> u32;
    }

    #[test]
    fn signalled_file_cannot_retire_a_pending_operation() {
        let mut file =
            File::open(concat!(env!("CARGO_MANIFEST_DIR"), "/src/async_io/iocp.rs")).unwrap();
        file.read_exact(&mut [0; 1]).unwrap();
        // SAFETY: zero-time probe of the live file after an unrelated read.
        assert_eq!(unsafe { WaitForSingleObject(file.as_raw_handle(), 0) }, 0);
        let mut op = Operation {
            file: &file,
            block: Box::pin(UnsafeCell::new(Overlapped {
                internal: 0x103, // STATUS_PENDING, no per-operation event
                ..Overlapped::default()
            })),
            // Synthetic block, never submitted. Do not cancel it on test failure.
            pending: false,
        };
        assert!(!op.wait_step());
        assert!(!op.wait_step());
        op.block.as_mut().get_mut().get_mut().internal = 0;
        assert!(op.wait_step());
    }
}
