// SPDX-License-Identifier: GPL-3.0-only
// FyRun Rootstock Monitor host wiring (adapted from local lab commit
// be8b8eec21cbe3b808b4ed57fe3445874d5d7dcc; lab prototype referenced
// qemu-reims-vgpu accel/rootstock commit c1e550be190bddbf69fcaed5217f54ed2223f513,
// original SPDX: GPL-2.0-or-later; no QEMU source copied).

//! One-shot SPI level/pulse routing from FyRun's `GicV3` into `MonitorShared` and WHP interrupts.

use crate::abi::{self, shared};
use crate::vcpu::Host;
use fyrun_machine_arm64::gic::SpiSignal;
use fyrun_machine_arm64::platform::Arm64Machine;
use fyrun_types::VmmError;
use std::sync::Weak;
use std::sync::atomic::Ordering::*;

/// Installs the one-shot SPI sink forwarding level and v2m pulse signals to the monitor.
pub(crate) fn install_spi_sink(machine: &Arm64Machine, weak: Weak<Host>) -> Result<(), VmmError> {
    machine.gic().set_spi_sink(Box::new(move |spi, signal| {
        let Some(host) = weak.upgrade().filter(|_| u64::from(spi) < shared::LINES) else {
            return;
        };
        let (at, bit) = (u64::from(spi / 64) * 8, 1u64 << (spi % 64));
        let (level, raised) = (
            host.low.word(shared::LEVEL + at),
            host.low.word(shared::RAISED + at),
        );
        let changed = match signal {
            // Single pending bit per SPI: a pulse after consumption latches again even if active.
            SpiSignal::Pulse => raised.fetch_or(bit, AcqRel) & bit == 0,
            SpiSignal::Level(true) => {
                let rose = level.fetch_or(bit, AcqRel) & bit == 0;
                if rose {
                    raised.fetch_or(bit, AcqRel);
                }
                rose
            }
            SpiSignal::Level(false) => level.fetch_and(!bit, AcqRel) & bit != 0,
        };
        if !changed {
            return;
        }
        host.counts.lines.fetch_add(1, Relaxed);
        if host.mapper.is_stopped() {
            return;
        }
        // Before `call::READY` the monitor's local APIC is disabled; it scans all lines once ready.
        let ready = host.mapper.is_ready();
        if let Err(e) = host
            .mapper
            .partition
            .interrupt(host.low.irq_cpu(), abi::VECTOR)
            && ready
            && !host.mapper.is_stopped()
        {
            host.finish_err(e);
        }
    }))
}
