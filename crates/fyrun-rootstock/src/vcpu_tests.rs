// SPDX-License-Identifier: GPL-3.0-only
// Unit tests for vCPU teardown reclamation, stop-source classification, and I/O port validation.
#![cfg(test)]

use super::*;
use std::sync::atomic::AtomicBool;

#[test]
fn errors_override_success_and_preserve_first_failure() {
    let mut slot = None;
    record_end(&mut slot, EndState::Ok(Outcome::PowerOff));
    record_end(&mut slot, EndState::Ok(Outcome::Stopped));
    assert!(matches!(slot, Some(EndState::Ok(Outcome::PowerOff))));
    record_end(&mut slot, EndState::Err(VmmError::Device("first".into())));
    record_end(&mut slot, EndState::Err(VmmError::Device("second".into())));
    record_end(&mut slot, EndState::Ok(Outcome::Reset));
    assert!(matches!(slot, Some(EndState::Err(VmmError::Device(ref s))) if s == "first"));
}

#[test]
fn io_port_validation_checks_port_access_form_and_length() {
    // Valid: write (bit 0 = 1), AccessSize = 4 ((4 << 1) = 8), no StringOp, no RepPrefix -> info = 9.
    let valid_info = 1 | (4 << 1);
    assert_eq!(
        validate_io_port_call(abi::PORT, valid_info, 1, 0x1000).unwrap(),
        0x1001
    );
    assert_eq!(
        validate_io_port_call(abi::PORT, valid_info, 2, 0x1000).unwrap(),
        0x1002
    );

    // Wrong port.
    assert!(validate_io_port_call(abi::PORT + 1, valid_info, 1, 0x1000).is_err());
    // Read instead of write (IN).
    assert!(validate_io_port_call(abi::PORT, 4 << 1, 1, 0x1000).is_err());
    // Wrong access size (1 or 2 bytes instead of 4).
    assert!(validate_io_port_call(abi::PORT, 1 | (1 << 1), 1, 0x1000).is_err());
    assert!(validate_io_port_call(abi::PORT, 1 | (2 << 1), 1, 0x1000).is_err());
    // StringOp set.
    assert!(validate_io_port_call(abi::PORT, valid_info | (1 << 4), 1, 0x1000).is_err());
    // RepPrefix set.
    assert!(validate_io_port_call(abi::PORT, valid_info | (1 << 5), 1, 0x1000).is_err());
    // Zero or out-of-range instruction length.
    assert!(validate_io_port_call(abi::PORT, valid_info, 0, 0x1000).is_err());
    assert!(validate_io_port_call(abi::PORT, valid_info, 16, 0x1000).is_err());
    // Next RIP overflow.
    assert!(validate_io_port_call(abi::PORT, valid_info, 1, u64::MAX).is_err());
}

#[test]
fn classify_worker_exit_rechecks_all_stop_sources() {
    assert_eq!(
        classify_worker_exit(true, false, false, false, false),
        WorkerExitKind::InternalStop
    );
    assert_eq!(
        classify_worker_exit(false, true, false, false, false),
        WorkerExitKind::ExternalStop
    );
    assert_eq!(
        classify_worker_exit(false, false, true, false, false),
        WorkerExitKind::ExternalStop
    );
    assert_eq!(
        classify_worker_exit(false, false, false, true, false),
        WorkerExitKind::ExternalStop
    );
    assert_eq!(
        classify_worker_exit(false, false, false, false, true),
        WorkerExitKind::MapperFailure
    );
    assert_eq!(
        classify_worker_exit(false, false, false, false, false),
        WorkerExitKind::Unexpected
    );
}

#[test]
fn reclaim_continues_canceling_other_vcpus_after_per_cpu_cancel_failure() {
    let release = [
        Arc::new(AtomicBool::new(false)),
        Arc::new(AtomicBool::new(false)),
        Arc::new(AtomicBool::new(false)),
    ];
    let threads: Vec<_> = (0..3u32)
        .map(|cpu| {
            let flag = Arc::clone(&release[cpu as usize]);
            let h = std::thread::spawn(move || {
                while !flag.load(Acquire) {
                    std::thread::sleep(Duration::from_millis(1));
                }
            });
            (cpu, h)
        })
        .collect();

    let mut failed_cpus = Vec::new();
    let mut cancel_attempts = [0u32; 3];
    let outcome = reclaim_workers(
        threads,
        Duration::from_secs(2),
        |cpu| {
            cancel_attempts[cpu as usize] += 1;
            if cpu == 0 {
                // Simulate vCPU 0 failing to cancel, yet eventually exiting on its own.
                release[0].store(true, Release);
                Err(VmmError::HypervisorOp {
                    op: "WHvCancelRunVirtualProcessor",
                    detail: "injected cpu 0 cancel failure".into(),
                })
            } else {
                release[cpu as usize].store(true, Release);
                Ok(())
            }
        },
        |cpu, _| failed_cpus.push(cpu),
    );

    match outcome {
        ReclaimOutcome::Joined(errs) => {
            assert_eq!(failed_cpus, vec![0]);
            assert_eq!(
                cancel_attempts[0], 1,
                "failed vCPU must not be retried forever"
            );
            assert!(cancel_attempts[1] >= 1, "vCPU 1 must still be cancelled");
            assert!(cancel_attempts[2] >= 1, "vCPU 2 must still be cancelled");
            assert_eq!(errs.len(), 1);
            assert!(
                errs[0]
                    .to_string()
                    .contains("injected cpu 0 cancel failure")
            );
        }
        ReclaimOutcome::TimedOut { stuck, .. } => panic!("unexpected timeout: {stuck:?}"),
    }
}

#[test]
fn reclaim_converts_worker_panic_into_error() {
    let threads = vec![(
        1u32,
        std::thread::spawn(|| {
            panic!("boom on vcpu 1");
        }),
    )];
    let outcome = reclaim_workers(threads, Duration::from_secs(2), |_| Ok(()), |_, _| {});
    match outcome {
        ReclaimOutcome::Joined(errs) => {
            assert_eq!(errs.len(), 1);
            let msg = errs[0].to_string();
            assert!(msg.contains("monitor vCPU 1 panicked"), "{msg}");
            assert!(msg.contains("boom on vcpu 1"), "{msg}");
        }
        ReclaimOutcome::TimedOut { stuck, .. } => panic!("unexpected timeout: {stuck:?}"),
    }
}

#[test]
fn reclaim_times_out_when_worker_cannot_be_reclaimed() {
    let unblock = Arc::new(AtomicBool::new(false));
    let bg = Arc::clone(&unblock);
    let threads = vec![(
        0u32,
        std::thread::spawn(move || {
            while !bg.load(Acquire) {
                std::thread::sleep(Duration::from_millis(2));
            }
        }),
    )];
    let outcome = reclaim_workers(threads, Duration::from_millis(30), |_| Ok(()), |_, _| {});
    match outcome {
        ReclaimOutcome::TimedOut {
            stuck, remaining, ..
        } => {
            assert_eq!(stuck, vec![0]);
            // Cleanly unwind the test thread after asserting timeout behavior.
            unblock.store(true, Release);
            for (_, t) in remaining {
                t.join().unwrap();
            }
        }
        ReclaimOutcome::Joined(_) => panic!("expected reclaim timeout"),
    }
}

#[test]
fn bounded_stderr_write_returns_on_timeout_when_sink_blocks() {
    let gate = Arc::new((std::sync::Mutex::new(false), std::sync::Condvar::new()));
    let bg = Arc::clone(&gate);
    let start = Instant::now();
    let completed = write_bounded_with(Duration::from_millis(60), move || {
        let guard = bg.0.lock().unwrap();
        drop(bg.1.wait_while(guard, |done| !*done).unwrap());
    });
    assert!(!completed);
    assert!(start.elapsed() < Duration::from_secs(1));
    *gate.0.lock().unwrap() = true;
    gate.1.notify_all();
}
