//! 8254 PIT counters and Channel 0 -> IO-APIC GSI 2 timer IRQ polling.

use super::Isa;
use crate::{Result, lock};
use vmm_devices::pc::VirtualClock;

const PIT_HZ: u128 = 1_193_182;
const NS_PER_SEC: u128 = 1_000_000_000;

#[derive(Default, Clone, Copy)]
pub(super) struct Counter {
    pub start: u64,
    pub reload: u16,
    pub latch: u16,
    pub mode: u8,
    pub low: Option<u8>,
    pub upper: bool,
    pub latched: bool,
    armed: bool,
    last_tick: u64,
}

impl Counter {
    pub fn reset(mode: u8, start: u64) -> Self {
        Self {
            mode,
            start,
            ..Self::default()
        }
    }

    fn period(self) -> u64 {
        if self.reload == 0 {
            65536
        } else {
            u64::from(self.reload)
        }
    }

    fn elapsed_ticks(self, now: u64) -> u64 {
        (u128::from(now.saturating_sub(self.start)) * PIT_HZ / NS_PER_SEC) as u64
    }

    pub fn sample(self, now: u64) -> (u16, bool) {
        let ticks = self.elapsed_ticks(now);
        let count = self.period();
        let phase = ticks % count;
        match (self.mode >> 1) & 7 {
            2 | 6 => ((count - phase) as u16, phase + 1 != count),
            3 | 7 => ((count - (phase * 2) % count) as u16, phase * 2 < count),
            _ => (count.wrapping_sub(ticks) as u16, ticks >= count),
        }
    }

    pub fn read(&mut self, now: u64) -> u8 {
        if !self.latched {
            self.latch = self.sample(now).0;
        }
        let high = self.upper || self.mode >> 4 == 2;
        self.upper = self.mode >> 4 == 3 && !high;
        self.latched = self.upper;
        self.latch.to_le_bytes()[usize::from(high)]
    }

    pub fn write(&mut self, now: u64, v: u8) {
        self.reload = match self.mode >> 4 {
            2 => u16::from(v) << 8,
            3 => match self.low.take() {
                Some(l) => u16::from_le_bytes([l, v]),
                None => {
                    self.low = Some(v);
                    return;
                }
            },
            _ => u16::from(v),
        };
        self.start = now;
        self.last_tick = 0;
        self.armed = true;
    }

    fn deadline(self, now: u64) -> Option<u64> {
        if !self.armed {
            return None;
        }
        let cycle = match (self.mode >> 1) & 7 {
            0 => 1,
            2 | 3 | 6 | 7 => self.last_tick + 1,
            _ => return None,
        };
        // Round upwards once from the original epoch, never from a late wake.
        let ns = (u128::from(cycle) * u128::from(self.period()) * NS_PER_SEC).div_ceil(PIT_HZ);
        self.start
            .checked_add(u64::try_from(ns).ok()?)
            .map(|t| t.max(now))
    }
    /// Returns `true` when Channel 0 should emit a single rising+falling pulse on GSI 2.
    pub fn poll(&mut self, now: u64) -> bool {
        if !self.armed {
            return false;
        }
        let ticks = self.elapsed_ticks(now);
        let count = self.period();
        match (self.mode >> 1) & 7 {
            0 => {
                if ticks >= count {
                    self.armed = false;
                    true
                } else {
                    false
                }
            }
            2 | 3 | 6 | 7 => {
                let cycle = ticks / count;
                if cycle > self.last_tick {
                    self.last_tick = cycle;
                    true
                } else {
                    false
                }
            }
            _ => false,
        }
    }

    /// Reconstructs runtime IRQ tracking without changing the v1 ISA VMState wire format.
    pub fn restore_runtime(&mut self, ns: u64) {
        if self.mode == 0 || self.low.is_some() || self.reload == 0 {
            self.armed = false;
            self.last_tick = 0;
            return;
        }
        let ticks = self.elapsed_ticks(ns);
        let count = self.period();
        match (self.mode >> 1) & 7 {
            0 => {
                self.armed = ticks < count;
                self.last_tick = 0;
            }
            2 | 3 | 6 | 7 => {
                self.armed = true;
                self.last_tick = ticks / count;
            }
            _ => {
                self.armed = false;
                self.last_tick = 0;
            }
        }
    }
}

impl Isa {
    pub(crate) fn next_pit_deadline_ns(&self, now: u64) -> Result<Option<u64>> {
        if let Some(control) = self.control.get().and_then(std::sync::Weak::upgrade) {
            let routes = control
                .routes
                .get()
                .and_then(std::sync::Weak::upgrade)
                .ok_or_else(|| crate::device("missing PIT interrupt route"))?;
            if routes.pit_masked()? {
                return Ok(None);
            }
        }
        Ok(lock(&self.regs)?.pit[0].deadline(now))
    }
    /// Polls PIT Channel 0 against the platform clock and pulses GSI 2 when a tick fires.
    pub(crate) fn poll_pit(&self) -> Result<()> {
        let now = self.clock.now_ns();
        let fire = lock(&self.regs)?.pit[0].poll(now);
        if fire {
            self.irq.set_gsi_level(2, true)?;
            self.irq.set_gsi_level(2, false)?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn program(mode_ctrl: u8, reload: u16, start_ns: u64) -> Counter {
        let mut c = Counter {
            mode: mode_ctrl & 63,
            start: start_ns,
            ..Counter::default()
        };
        let [lo, hi] = reload.to_le_bytes();
        c.write(start_ns, lo);
        c.write(start_ns, hi);
        c
    }

    #[test]
    fn deadlines_round_up_and_preserve_phase_across_late_wakes() {
        for mode in [0x30, 0x34, 0x36] {
            for reload in [0, 1, 1193, 11932, u16::MAX] {
                let mut c = program(mode, reload, 1234);
                let at = |cycle: u128| {
                    1234 + (cycle
                        * u128::from(if reload == 0 {
                            65536
                        } else {
                            u32::from(reload)
                        })
                        * NS_PER_SEC)
                        .div_ceil(PIT_HZ) as u64
                };
                assert_eq!(c.deadline(1234), Some(at(1)));
                assert!(!c.poll(at(1) - 1));
                assert!(c.poll(at(1)));
                if mode == 0x30 {
                    assert_eq!(c.deadline(at(1)), None);
                } else {
                    assert_eq!(c.deadline(at(1)), Some(at(2)));
                    assert!(c.poll(at(7)));
                    assert_eq!(c.deadline(at(7)), Some(at(8)));
                }
            }
        }
    }

    #[test]
    fn unprogrammed_channel_never_fires() {
        let mut c = Counter::default();
        assert!(!c.poll(0));
        assert!(!c.poll(100_000_000));
    }

    #[test]
    fn mode0_fires_once_then_disarms() {
        // Channel 0, lo/hi (0x30), Mode 0 (0x00). ~1 ms = 1193 ticks.
        let mut c = program(0x30, 1193, 0);
        assert!(!c.poll(500_000));
        assert!(c.poll(1_100_000));
        assert!(!c.poll(5_000_000));
    }

    #[test]
    fn mode2_and_mode3_fire_periodically_without_bursts() {
        for ctrl in [0x34, 0x36] {
            let mut c = program(ctrl, 1193, 0);
            assert!(!c.poll(500_000));
            assert!(c.poll(1_050_000));
            assert!(!c.poll(1_500_000));
            // Skipping multiple periods emits one coalesced pulse, not a burst.
            assert!(c.poll(4_200_000));
            assert!(!c.poll(4_500_000));
            assert!(c.poll(5_100_000));
        }
    }

    #[test]
    fn restore_runtime_preserves_periodic_and_pending_oneshot() {
        let mut periodic = program(0x34, 1193, 0);
        periodic.armed = false;
        periodic.last_tick = 0;
        periodic.restore_runtime(3_500_000);
        assert!(!periodic.poll(3_800_000));
        assert!(periodic.poll(4_100_000));

        let mut fired_oneshot = program(0x30, 1193, 0);
        fired_oneshot.restore_runtime(2_000_000);
        assert!(!fired_oneshot.poll(3_000_000));

        let mut pending_oneshot = program(0x30, 1193, 0);
        pending_oneshot.restore_runtime(500_000);
        assert!(!pending_oneshot.poll(800_000));
        assert!(pending_oneshot.poll(1_100_000));
        assert!(!pending_oneshot.poll(2_000_000));
    }

    #[test]
    fn isa_poll_pit_pulses_gsi2_only_when_armed() {
        use std::sync::{
            Arc, Mutex,
            atomic::{AtomicU64, Ordering},
        };
        use vmm_contracts::{IrqSink, MsiMessage};
        use vmm_core::bus::DeviceBus;
        use vmm_devices::pc::PlatformConfig;

        struct StepClock(AtomicU64);
        impl VirtualClock for StepClock {
            fn now_ns(&self) -> u64 {
                self.0.load(Ordering::Acquire)
            }
        }
        #[derive(Default)]
        struct CaptureIrq(Mutex<Vec<(u32, bool)>>);
        impl IrqSink for CaptureIrq {
            fn set_gsi_level(&self, gsi: u32, high: bool) -> Result<()> {
                self.0.lock().unwrap().push((gsi, high));
                Ok(())
            }
            fn signal_msi(&self, _: MsiMessage) -> Result<()> {
                Ok(())
            }
        }

        let source = Arc::new(StepClock(AtomicU64::new(0)));
        let clock = Arc::new(crate::platform_wire::Timeline {
            source: source.clone(),
            offset: AtomicU64::new(0),
        });
        let irq = Arc::new(CaptureIrq::default());
        let bus = DeviceBus::new();
        let (isa, _rx) =
            Isa::install(&bus, clock, &PlatformConfig::default(), irq.clone()).unwrap();

        // Unprogrammed Ch0 emits zero IRQs.
        source.0.store(10_000_000, Ordering::Release);
        isa.poll_pit().unwrap();
        assert!(irq.0.lock().unwrap().is_empty());

        // Mode 0 one-shot: single pulse (GSI 2 high then low).
        source.0.store(0, Ordering::Release);
        assert_eq!(
            bus.io_write(0x43, &[0x30]),
            vmm_contracts::BusAccessResult::Handled
        );
        let [lo, hi] = 1193u16.to_le_bytes();
        assert_eq!(
            bus.io_write(0x40, &[lo]),
            vmm_contracts::BusAccessResult::Handled
        );
        assert_eq!(
            bus.io_write(0x40, &[hi]),
            vmm_contracts::BusAccessResult::Handled
        );
        source.0.store(1_200_000, Ordering::Release);
        isa.poll_pit().unwrap();
        isa.poll_pit().unwrap();
        source.0.store(5_000_000, Ordering::Release);
        isa.poll_pit().unwrap();
        assert_eq!(*irq.0.lock().unwrap(), vec![(2, true), (2, false)]);

        // Mode 2 periodic: one pulse per elapsed period.
        irq.0.lock().unwrap().clear();
        source.0.store(0, Ordering::Release);
        assert_eq!(
            bus.io_write(0x43, &[0x34]),
            vmm_contracts::BusAccessResult::Handled
        );
        assert_eq!(
            bus.io_write(0x40, &[lo]),
            vmm_contracts::BusAccessResult::Handled
        );
        assert_eq!(
            bus.io_write(0x40, &[hi]),
            vmm_contracts::BusAccessResult::Handled
        );
        source.0.store(500_000, Ordering::Release);
        isa.poll_pit().unwrap();
        assert!(irq.0.lock().unwrap().is_empty());
        source.0.store(1_100_000, Ordering::Release);
        isa.poll_pit().unwrap();
        source.0.store(2_100_000, Ordering::Release);
        isa.poll_pit().unwrap();
        assert_eq!(
            *irq.0.lock().unwrap(),
            vec![(2, true), (2, false), (2, true), (2, false)]
        );
    }
}
