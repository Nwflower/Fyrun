use super::{BAR2_REGION_SIZE, BAR5_SIZE, Host, MAX_DISPLAYS, ReimsGpu, ScanoutBar, ScanoutSpan};
use std::sync::Mutex;
use std::sync::atomic::{AtomicU32, Ordering};
use vmm_contracts::{MappingToken, VmmError};

impl ReimsGpu {
    /// Identity remains stable when the renderer temporarily closes BAR5.
    pub fn scanout_edid(&self, display: u32) -> Result<Vec<u8>, VmmError> {
        self.access(|live| {
            let mode = self
                .host
                .config
                .displays
                .get(display as usize)
                .ok_or_else(|| super::error("unknown GPU display"))?;
            super::generate_edid(display, live.scanouts.map(|_| *mode))
        })
    }
}

const PAGE: u64 = 4096;
#[derive(Clone, Copy)]
struct Watch {
    span: ScanoutSpan,
    token: MappingToken,
    pending: bool,
}

#[derive(Default)]
struct Log {
    slots: [Option<Watch>; MAX_DISPLAYS as usize],
    bitmap: Vec<u64>,
}

#[derive(Default)]
pub(super) struct Watches {
    stopped: AtomicU32,
    log: Mutex<Log>,
}

// Test the intersection in bitmap words. A full-screen repaint should cost at
// most one bitmap scan per display, even when every page in the scanout changed.
fn overlaps_dirty(span: ScanoutSpan, start: u64, end: u64, bitmap: &[u64], failed: bool) -> bool {
    let left = start.max(span.offset);
    let right = end.min(span.offset + span.length);
    if left >= right {
        return false;
    }
    if failed {
        return true;
    }
    let first = (left - start) / PAGE;
    let last = (right - start - 1) / PAGE;
    (first / 64..=last / 64).any(|word| {
        let from = first.saturating_sub(word * 64);
        let to = (last - word * 64).min(63);
        bitmap[word as usize] & (u64::MAX << from) & (u64::MAX >> (63 - to)) != 0
    })
}

impl Watches {
    pub fn invalidate(&self) {
        self.stopped.store(u32::MAX, Ordering::Release);
    }
    pub fn invalidate_bar(&self, index: usize) {
        let bar = if index == 2 {
            ScanoutBar::Region
        } else {
            ScanoutBar::Scanouts
        };
        let mut log = self.log.lock().unwrap_or_else(|p| p.into_inner());
        for slot in &mut log.slots {
            if slot.is_some_and(|w| w.span.bar == bar) {
                *slot = None;
            }
        }
    }

    pub fn poll(&self, host: &Host, display: u32, span: Option<ScanoutSpan>) -> bool {
        let i = display as usize;
        if host.closed() || i >= host.config.displays.len() {
            return true;
        }
        let Some(span) = span else {
            // A stop must survive contention, even when the next span is identical.
            self.stopped.fetch_or(1 << i, Ordering::Release);
            return false;
        };
        let limit = match span.bar {
            ScanoutBar::Region => BAR2_REGION_SIZE,
            ScanoutBar::Scanouts => BAR5_SIZE,
        };
        let uncertain = || {
            // A missed A -> B -> A transition must restart A even if its
            // dirty bitmap is empty. Never block a display callback.
            self.stopped.fetch_or(1 << i, Ordering::Release);
            true
        };
        if !host.tracking()
            || host.paused()
            || span.length == 0
            || span.offset >= limit
            || span.length > limit - span.offset
        {
            return uncertain();
        }
        let Ok(bars) = host.bars.try_lock() else {
            return uncertain();
        };
        if host.closed() || host.paused() || bars.suspended() {
            return uncertain();
        }
        let Some(token) = bars.token(span.bar) else {
            return uncertain();
        };
        let Ok(mut log) = self.log.try_lock() else {
            return uncertain();
        };
        let Log { slots, bitmap } = &mut *log;
        let stopped = self.stopped.swap(0, Ordering::AcqRel);
        for (j, slot) in slots.iter_mut().enumerate() {
            if stopped & (1 << j) != 0 {
                *slot = None;
            }
        }
        let first = slots[i].is_none_or(|w| w.token != token || w.span != span);
        let pending = slots[i].is_some_and(|w| w.pending);
        slots[i] = Some(Watch {
            span,
            token,
            pending: false,
        });
        let start = span.offset / PAGE * PAGE;
        let end = (span.offset + span.length).next_multiple_of(PAGE);
        let pages = (end - start) / PAGE;
        bitmap.clear();
        bitmap.resize(pages.div_ceil(64) as usize, 0);
        let failed = host
            .hv
            .query_dirty_bitmap(token, start, end - start, bitmap)
            .is_err();
        // A failed query might already have consumed a subset of pages.
        for (j, slot) in slots.iter_mut().enumerate() {
            if j != i
                && let Some(w) = slot
                && w.token == token
                && w.span.bar == span.bar
            {
                w.pending |= overlaps_dirty(w.span, start, end, bitmap, failed);
            }
        }
        failed || first || pending || bitmap.iter().any(|&bits| bits != 0)
    }
}
