//! Interrupt-window requests that survive a guest halting inside the hypervisor.
//!
//! With WHP's local APIC, `HLT` never exits. Measured on Win10 19045: a window armed before
//! `sti; hlt`, or while the vCPU already sits in `HLT`, never fires, because the STI shadow covers
//! the `HLT` and the hypervisor does not re-check afterwards. While a window is armed, a
//! threadpool timer therefore kicks the vCPU out so its loop can test for that state.

use std::sync::Arc;
use std::sync::atomic::{AtomicI32, Ordering};

use fyrun_types::VmmError;
use windows_sys::Win32::Foundation::FILETIME;
use windows_sys::Win32::System::Hypervisor::WHvX64RegisterDeliverabilityNotifications;
use windows_sys::Win32::System::Threading::*;

use crate::ffi::{hr_err, hv_err, report_teardown};
use crate::vcpu::VcpuShared;

const INTERRUPT_NOTIFICATION: u64 = 1 << 1;
const KICK_PERIOD_MS: u32 = 1;
const KICK_OP: &str = "WHvCancelRunVirtualProcessor(interrupt window)";

/// Context of the timer callback.
struct KickTarget {
    vcpu: Arc<VcpuShared>,
    /// HRESULT of the latest failed kick, or 0. A threadpool thread has nobody to return it to.
    failure: AtomicI32,
}

/// Periodic kick of one vCPU, stopped and drained before its context is freed.
struct Kicker {
    timer: PTP_TIMER,
    target: Arc<KickTarget>,
}

unsafe extern "system" fn kick(
    _instance: PTP_CALLBACK_INSTANCE,
    context: *mut core::ffi::c_void,
    _timer: PTP_TIMER,
) {
    // SAFETY: `context` is the `KickTarget` that `Kicker` keeps alive until callbacks are drained.
    let target = unsafe { &*context.cast::<KickTarget>() };
    let hr = target.vcpu.kick();
    if hr < 0 {
        target.failure.store(hr, Ordering::Release);
    }
}

impl Kicker {
    fn new(vcpu: Arc<VcpuShared>) -> Result<Self, VmmError> {
        let target = Arc::new(KickTarget {
            vcpu,
            failure: AtomicI32::new(0),
        });
        let context = Arc::as_ptr(&target).cast_mut().cast();
        // SAFETY: `context` outlives the timer because `Self` owns `target` and drains callbacks.
        let timer = unsafe { CreateThreadpoolTimer(Some(kick), context, std::ptr::null()) };
        if timer == 0 {
            return Err(hv_err("CreateThreadpoolTimer", "timer creation failed"));
        }
        Ok(Self { timer, target })
    }

    fn start(&self) {
        let ticks = -(i64::from(KICK_PERIOD_MS) * 10_000);
        let due = FILETIME {
            dwLowDateTime: ticks as u32,
            dwHighDateTime: (ticks >> 32) as u32,
        };
        // SAFETY: `timer` is live and `due` outlives the call.
        unsafe { SetThreadpoolTimer(self.timer, &due, KICK_PERIOD_MS, 0) };
    }

    /// Stops the timer and waits for a callback that is already running.
    fn stop(&self) {
        // SAFETY: `timer` is live, and a null due time stops it. The callback takes no lock and
        // waits for nothing, so draining it cannot deadlock.
        unsafe {
            SetThreadpoolTimer(self.timer, std::ptr::null(), 0, 0);
            WaitForThreadpoolTimerCallbacks(self.timer, 1);
        }
    }

    fn take_failure(&self) -> i32 {
        self.target.failure.swap(0, Ordering::AcqRel)
    }
}

impl Drop for Kicker {
    fn drop(&mut self) {
        self.stop();
        // SAFETY: the timer is stopped, its callbacks are drained, and it is closed once.
        unsafe { CloseThreadpoolTimer(self.timer) };
        report_teardown(KICK_OP, self.take_failure());
    }
}

/// Keeps the timer running for one `run` call and stops it however that call ends.
pub(crate) struct Kicking(Option<Arc<Kicker>>);

impl Drop for Kicking {
    fn drop(&mut self) {
        if let Some(kicker) = &self.0 {
            kicker.stop();
        }
    }
}

/// Interrupt-window state of one vCPU.
#[derive(Default)]
pub(crate) struct InterruptWindow {
    armed: bool,
    kicker: Option<Arc<Kicker>>,
}

impl InterruptWindow {
    /// Arms or disarms the hardware notification.
    pub(crate) fn request(
        &mut self,
        shared: &Arc<VcpuShared>,
        local_apic: bool,
        enable: bool,
    ) -> Result<(), VmmError> {
        if enable && local_apic && self.kicker.is_none() {
            self.kicker = Some(Arc::new(Kicker::new(Arc::clone(shared))?));
        }
        shared.part.set_u64s(
            "WHvX64RegisterDeliverabilityNotifications",
            shared.vcpu_id,
            &[WHvX64RegisterDeliverabilityNotifications],
            [if enable { INTERRUPT_NOTIFICATION } else { 0 }],
        )?;
        self.armed = enable;
        Ok(())
    }

    pub(crate) fn is_armed(&self) -> bool {
        self.armed
    }

    /// Records that the window was delivered, which ends the need to kick.
    pub(crate) fn fired(&mut self) {
        self.armed = false;
        if let Some(kicker) = &self.kicker {
            kicker.stop();
        }
    }

    /// Starts kicking when a window is armed, until the returned guard drops.
    #[must_use]
    pub(crate) fn start(&self) -> Kicking {
        let kicker = self.kicker.clone().filter(|_| self.armed);
        if let Some(kicker) = &kicker {
            kicker.start();
        }
        Kicking(kicker)
    }

    /// Returns a kick failure recorded since the last call. One recorded after the loop's last
    /// check stays for the next `run`, or for teardown.
    pub(crate) fn check(&self) -> Result<(), VmmError> {
        self.kicker
            .as_ref()
            .map_or(Ok(()), |kicker| hr_err(KICK_OP, kicker.take_failure()))
    }

    /// Drain callbacks without consuming the armed window. The next run restarts it.
    pub(crate) fn pause(&self) -> Result<(), VmmError> {
        if let Some(kicker) = &self.kicker {
            kicker.stop();
        }
        self.check()
    }

    /// Stops and drains the timer for good. Must precede the deletion of the vCPU it kicks.
    pub(crate) fn shut_down(&mut self) {
        if let Some(kicker) = self.kicker.take() {
            kicker.stop();
        }
    }
}

#[cfg(test)]
mod tests {
    use std::panic::{AssertUnwindSafe, catch_unwind};
    use std::time::{Duration, Instant};

    use fyrun_hypervisor::{HypervisorVcpu, VcpuCanceller};
    use fyrun_types::{
        ExitCompletion, GuestArch, VcpuExitHandler, VcpuExitReason, VcpuRunControl, VmConfig,
    };

    use super::*;
    use crate::partition::WhpVm;
    use crate::vcpu::{WhpCanceller, WhpVcpu};

    struct OnExit<F>(F);

    impl<F> VcpuExitHandler for OnExit<F>
    where
        F: Fn(VcpuExitReason) -> ExitCompletion + Send + Sync,
    {
        fn on_exit(&self, _: u32, exit: VcpuExitReason) -> Result<ExitCompletion, VmmError> {
            Ok(self.0(exit))
        }
    }

    impl Kicker {
        fn is_set(&self) -> bool {
            // SAFETY: `timer` is live for as long as `self`.
            unsafe { IsThreadpoolTimerSet(self.timer) != 0 }
        }

        fn wait_for_failure(&self) {
            let deadline = Instant::now() + Duration::from_secs(10);
            while self.target.failure.load(Ordering::Acquire) == 0 {
                assert!(Instant::now() < deadline, "no kick failed");
                std::thread::yield_now();
            }
        }
    }

    /// A vCPU without guest memory. A pending cancel is the exit that reaches its handler.
    fn vcpu() -> (WhpVm, WhpVcpu, WhpCanceller) {
        let vm = WhpVm::create(VmConfig {
            arch: GuestArch::X86_64,
            vcpu_count: 1,
            enable_x2apic: false,
            intercept_msr_gp: false,
            cpuid_policy: Vec::new(),
        })
        .expect("create VM");
        let (vcpu, canceller) = WhpVcpu::create(Arc::clone(&vm.shared), 0).expect("create vCPU");
        (vm, vcpu, canceller)
    }

    #[test]
    fn timer_stops_when_run_returns_or_unwinds() {
        let (_vm, mut vcpu, canceller) = vcpu();
        vcpu.request_interrupt_window(true).expect("arm");
        let kicker = vcpu.window.kicker.clone().expect("kicker");
        assert!(!kicker.is_set(), "armed, but not running yet");

        canceller.cancel().expect("cancel");
        let unwound = catch_unwind(AssertUnwindSafe(|| {
            vcpu.run(&OnExit(|_| -> ExitCompletion {
                std::panic::panic_any(kicker.is_set())
            }))
        }));
        let was_set = unwound.expect_err("handler panic must resurface");
        assert_eq!(was_set.downcast_ref::<bool>(), Some(&true), "set in run");
        assert!(!kicker.is_set(), "stopped by the unwind");

        // The retained vCPU still has its window armed and starts the timer again.
        canceller.cancel().expect("cancel");
        let stopped = vcpu.run(&OnExit(|_| {
            assert!(kicker.is_set());
            ExitCompletion::Control(VcpuRunControl::Stop)
        }));
        assert_eq!(stopped, Ok(VcpuRunControl::Stop));
        assert!(!kicker.is_set(), "stopped by the return");

        // Teardown drains the timer before the vCPU goes, even while something still refers to it.
        kicker.start();
        drop(vcpu);
        assert!(!kicker.is_set(), "stopped by the drop");
        assert_eq!(kicker.take_failure(), 0, "no kick hit a deleted vCPU");
    }

    #[test]
    fn failed_kick_ends_the_run_with_its_error() {
        let (vm, mut vcpu, canceller) = vcpu();
        // Point the timer at a vCPU index that does not exist, so WHP refuses every kick.
        let missing = VcpuShared::new(Arc::clone(&vm.shared.part), 7);
        let kicker = Arc::new(Kicker::new(Arc::new(missing)).expect("kicker"));
        vcpu.window = InterruptWindow {
            armed: true,
            kicker: Some(Arc::clone(&kicker)),
        };
        canceller.cancel().expect("cancel");
        let failed = vcpu.run(&OnExit(|exit| {
            assert_eq!(exit, VcpuExitReason::Canceled);
            kicker.wait_for_failure();
            ExitCompletion::Continue
        }));
        let text = failed.expect_err("kick failure").to_string();
        assert!(
            text.contains(KICK_OP) && text.contains("0x80370307"),
            "{text}"
        );

        // A failure recorded after the last check is not lost: the next run reports it.
        kicker.start();
        kicker.wait_for_failure();
        kicker.stop();
        let next = vcpu.run(&OnExit(|_| ExitCompletion::Control(VcpuRunControl::Stop)));
        assert!(next.is_err_and(|e| e.to_string().contains(KICK_OP)));
    }
}
