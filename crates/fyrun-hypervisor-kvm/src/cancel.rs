//! Sticky cancellation. Only byte 1 of kvm_run is shared with the kicking thread.
use crate::{
    ffi::{self, Run, SigAction, SigSet},
    ioctl as k,
};
use fyrun_hypervisor::VcpuCanceller;
use fyrun_types::VmmError;
use std::{
    fs::File,
    io,
    os::fd::AsRawFd,
    ptr,
    sync::{
        Arc, Mutex, OnceLock, Weak,
        atomic::{AtomicBool, AtomicU8, Ordering::SeqCst},
    },
};

const SYS_TGKILL: i64 = 234;
extern "C" fn kick(_: i32) {}

fn install() -> Result<i32, VmmError> {
    static INSTALLED: OnceLock<Result<i32, VmmError>> = OnceLock::new();
    INSTALLED
        .get_or_init(|| {
            // SAFETY: libc reports the RT range excluding its own reserved signals.
            let (min, max) = unsafe {
                (
                    ffi::__libc_current_sigrtmin(),
                    ffi::__libc_current_sigrtmax(),
                )
            };
            reserve(min + 2..=max)
        })
        .clone()
}

fn reserve(range: std::ops::RangeInclusive<i32>) -> Result<i32, VmmError> {
    if *range.start() < 1 || *range.end() > 64 {
        return Err(k::error("sigaction", "signal outside the first mask word"));
    }
    let action = SigAction {
        handler: kick as *const () as usize,
        ..Default::default()
    };
    for signal in range {
        let mut old = SigAction::default();
        // SAFETY: Query the disposition into a writable x86-64 libc record.
        if unsafe { ffi::sigaction(signal, ptr::null(), &mut old) } != 0 {
            return Err(k::error("sigaction query", io::Error::last_os_error()));
        }
        if old.handler != 0 {
            continue;
        }
        // SAFETY: Atomically install the static handler and capture the displaced
        // disposition. OnceLock serializes all backend reservations.
        if unsafe { ffi::sigaction(signal, &action, &mut old) } != 0 {
            return Err(k::error("sigaction", io::Error::last_os_error()));
        }
        if old.handler == 0 {
            return Ok(signal);
        }
        // SAFETY: Another library won the race. Restore the returned disposition.
        if unsafe { ffi::sigaction(signal, &old, ptr::null_mut()) } != 0 {
            return Err(k::error("restore sigaction", io::Error::last_os_error()));
        }
    }
    Err(k::error("sigaction", "no unused real-time signal"))
}

struct SignalMask(SigSet);
impl SignalMask {
    pub fn enter() -> Result<Self, VmmError> {
        let mut set = SigSet::default();
        set.words[0] = 1 << (install()? - 1);
        let mut old = SigSet::default();
        // SAFETY: Both masks are live and non-overlapping. SIG_UNBLOCK only affects this thread.
        let rc = unsafe { ffi::pthread_sigmask(1, &set, &mut old) };
        if rc != 0 {
            return Err(k::error(
                "unblock KVM kick",
                io::Error::from_raw_os_error(rc),
            ));
        }
        Ok(Self(old))
    }
}
impl Drop for SignalMask {
    fn drop(&mut self) {
        // SAFETY: Restore the previously read thread mask on the synchronous runner.
        let rc = unsafe { ffi::pthread_sigmask(2, &self.0, ptr::null_mut()) };
        if rc != 0 {
            eprintln!(
                "restore KVM signal mask: {}",
                io::Error::from_raw_os_error(rc)
            );
        }
    }
}

/// The signal mask is restored only after the TID is unpublished, including on unwind.
pub(crate) struct RunGuard {
    state: Arc<CancelState>,
    _mask: SignalMask,
    // The publishing thread must clear its own TID and restore its own mask.
    _thread_bound: std::marker::PhantomData<*mut ()>,
    #[cfg(test)]
    blocked: Option<std::sync::mpsc::Sender<()>>,
}

impl Drop for RunGuard {
    fn drop(&mut self) {
        #[cfg(test)]
        if let Some(observer) = self.blocked.take()
            && matches!(
                self.state.tid_gate.try_lock(),
                Err(std::sync::TryLockError::WouldBlock)
            )
            && observer.send(()).is_err()
        {
            eprintln!("KVM teardown observer disconnected");
        }
        // Never leave the TID published, even if the signaling thread unwound.
        *self
            .state
            .tid_gate
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = None;
    }
}

pub(crate) struct CancelState {
    requested: AtomicBool,
    tid_gate: Mutex<Option<i32>>,
    base: *mut Run,
    pub len: usize,
}
// SAFETY: The mapping follows its Arc, with one exclusive vCPU runner across moves.
unsafe impl Send for CancelState {}
// SAFETY: cancel() shares only atomic flags, the atomic kick byte and a mutex-protected TID.
unsafe impl Sync for CancelState {}

impl CancelState {
    pub fn new(fd: &File, len: usize) -> Result<Arc<Self>, VmmError> {
        install()?;
        if len < size_of::<Run>() || len > isize::MAX as usize {
            return Err(k::error("mmap", "invalid run size"));
        }
        // SAFETY: KVM_GET_VCPU_MMAP_SIZE bytes shared read/write at vCPU offset zero.
        let base = unsafe { ffi::mmap(ptr::null_mut(), len, 3, 1, fd.as_raw_fd(), 0) };
        if base as isize == -1 {
            return Err(k::error("mmap kvm_run", io::Error::last_os_error()));
        }
        if base.is_null() {
            // SAFETY: Release the successful but unusable zero-address mapping.
            if unsafe { ffi::munmap(base, len) } != 0 {
                return Err(k::error("munmap", io::Error::last_os_error()));
            }
            return Err(k::error("mmap", "null kvm_run address"));
        }
        Ok(Arc::new(Self {
            base: base.cast(),
            len,
            requested: AtomicBool::new(false),
            tid_gate: Mutex::new(None),
        }))
    }
    pub fn run_ptr(&self) -> *mut Run {
        self.base
    }
    pub fn take_request(&self) -> bool {
        self.requested.swap(false, SeqCst)
    }
    pub fn request(&self) {
        self.requested.store(true, SeqCst);
    }
    fn immediate(&self) -> &AtomicU8 {
        // SAFETY: Live aligned mapped byte, exclusively accessed via atomics in userspace.
        unsafe { AtomicU8::from_ptr(&raw mut (*self.base).immediate_exit) }
    }

    pub fn begin_run(self: &Arc<Self>) -> Result<RunGuard, VmmError> {
        let mask = SignalMask::enter()?;
        let mut gate = self
            .tid_gate
            .lock()
            .map_err(|_| k::error("KVM_RUN", "poisoned TID gate"))?;
        if gate.is_some() {
            return Err(k::error("KVM_RUN", "vCPU already running"));
        }
        // SAFETY: gettid takes no arguments and identifies this live runner thread.
        *gate = Some(unsafe { ffi::gettid() });
        drop(gate);
        Ok(RunGuard {
            state: self.clone(),
            _mask: mask,
            _thread_bound: std::marker::PhantomData,
            #[cfg(test)]
            blocked: None,
        })
    }

    // Only atomics on the exit path. A later cancel sets immediate_exit before
    // signaling, covering the gap between checking the latch and entering KVM.
    pub fn enter(&self, fd: &File) -> io::Result<bool> {
        self.immediate().store(0, SeqCst);
        if self.take_request() {
            Ok(true)
        } else {
            k::run(fd).map(|()| false)
        }
    }
    pub fn flush(&self, fd: &File) -> io::Result<()> {
        self.immediate().store(1, SeqCst);
        let result = k::run(fd);
        self.immediate().store(0, SeqCst);
        result
    }
}
impl Drop for CancelState {
    fn drop(&mut self) {
        // SAFETY: Last strong reference. No KVM_RUN or canceller can still use this mapping.
        if unsafe { ffi::munmap(self.base.cast(), self.len) } != 0 {
            eprintln!("munmap kvm_run: {}", io::Error::last_os_error());
        }
    }
}

pub struct KvmCanceller {
    pub(crate) id: u32,
    pub(crate) state: Weak<CancelState>,
}
impl VcpuCanceller for KvmCanceller {
    fn vcpu_id(&self) -> u32 {
        self.id
    }
    fn cancel(&self) -> Result<(), VmmError> {
        self.cancel_with(send_kick)
    }
}

impl KvmCanceller {
    fn cancel_with(&self, send: impl FnOnce(i32) -> Result<(), VmmError>) -> Result<(), VmmError> {
        let Some(s) = self.state.upgrade() else {
            return Ok(());
        };
        s.request();
        s.immediate().store(1, SeqCst);
        let gate = s
            .tid_gate
            .lock()
            .map_err(|_| k::error("cancel", "poisoned TID gate"))?;
        if let Some(tid) = *gate {
            // Keep the gate through tgkill. RunGuard cannot retire this TID until it returns.
            send(tid)?;
        }
        Ok(())
    }
}

fn send_kick(tid: i32) -> Result<(), VmmError> {
    let signal = install()?;
    // SAFETY: tgkill uses integer arguments and the gate pins this process's live runner TID.
    if unsafe { ffi::syscall(SYS_TGKILL, ffi::getpid(), tid, signal) } < 0 {
        return Err(k::error("tgkill", io::Error::last_os_error()));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{sync::mpsc, thread, time::Duration};

    #[test]
    fn reservation_rejects_signals_outside_the_mask_word() {
        for range in [0..=0, 65..=65] {
            let error = reserve(range).unwrap_err();
            assert!(error.to_string().contains("outside the first mask word"));
        }
    }

    #[test]
    fn occupied_signal_is_skipped_and_installation_is_shared() {
        let first = install().unwrap();
        assert_eq!(thread::spawn(install).join().unwrap().unwrap(), first);
        assert!(reserve(first..=first).is_err());
        // SAFETY: libc returns the last RT signal, without arguments.
        let next = reserve(first..=unsafe { ffi::__libc_current_sigrtmax() }).unwrap();
        assert!(next > first);
        // SAFETY: reserve claimed a default disposition for this test only.
        assert_eq!(
            unsafe { ffi::sigaction(next, &SigAction::default(), ptr::null_mut()) },
            0
        );
    }

    #[test]
    fn teardown_waits_for_tgkill_and_late_cancel_sends_nothing() -> Result<(), VmmError> {
        const ROUNDS: usize = 64;
        const TIMEOUT: Duration = Duration::from_secs(5);
        let host = crate::caps::Host::open()?;
        let fd = k::create_vcpu(&host.vm, 0)?;
        let state = CancelState::new(&fd, host.run_size)?;
        let cancel = KvmCanceller {
            id: 0,
            state: Arc::downgrade(&state),
        };
        let mut sent = 0;
        let mut late = 0;
        for _ in 0..ROUNDS {
            let (ready, published) = mpsc::channel();
            let (finish, stop) = mpsc::channel();
            let (observer, blocked) = mpsc::channel();
            let owner = state.clone();
            let runner = thread::spawn(move || -> Result<(), VmmError> {
                let mut guard = owner.begin_run()?;
                guard.blocked = Some(observer);
                // SAFETY: gettid has no arguments and identifies this test thread.
                ready
                    .send(unsafe { ffi::gettid() })
                    .map_err(|e| k::error("publish", e))?;
                stop.recv_timeout(TIMEOUT)
                    .map_err(|e| k::error("stop", e))?;
                drop(guard);
                Ok(())
            });
            let expected = published
                .recv_timeout(TIMEOUT)
                .map_err(|e| k::error("ready", e))?;
            cancel.cancel_with(|tid| {
                assert_eq!(tid, expected);
                // Start teardown only after the sender owns the gate. The guard
                // reports actual lock contention, not a scheduling delay.
                finish.send(()).map_err(|e| k::error("finish", e))?;
                blocked
                    .recv_timeout(TIMEOUT)
                    .map_err(|e| k::error("gate", e))?;
                assert!(!runner.is_finished());
                send_kick(tid)?;
                sent += 1;
                assert!(!runner.is_finished());
                Ok(())
            })?;
            runner
                .join()
                .map_err(|_| k::error("join", "runner panicked"))??;
            assert!(state.take_request());
            // Keep the mapping alive, so only the cleared TID prevents a second send.
            cancel.cancel_with(|_| {
                late += 1;
                Ok(())
            })?;
            assert!(state.take_request());
        }
        assert_eq!((sent, late), (ROUNDS, 0));
        println!("{sent} synchronized teardown kicks, {late} late sends");
        Ok(())
    }
}
