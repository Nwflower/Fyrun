//! ARMv8 Exclusive Monitor (`LDXR`/`STXR`/`CLREX`) and ARMv8.1 LSE atomic operations.
use crate::coherence::TlbiBroadcast;
use fyrun_types::VmmError;
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering, fence};
use std::sync::{Arc, Mutex, MutexGuard, Once, OnceLock};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AtomicOp {
    Cas,
    Swp,
    LdAdd,
    LdClr,
    LdEor,
    LdSet,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AtomicInsn {
    pub op: AtomicOp,
    pub rs: u8,
    pub rn: u8,
    pub rt: u8,
    pub bytes: u8,
    pub acquire: bool,
    pub release: bool,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ExclusiveInsn {
    pub rt: u8,
    pub rn: u8,
    pub rs: u8,
    pub bytes: u8,
    pub load: bool,
    pub acquire: bool,
    pub release: bool,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Reservation {
    pa: u64,
    size: u64,
    expected: u64,
}
impl Reservation {
    fn overlaps(self, pa: u64, size: u64) -> bool {
        if self.pa <= pa {
            size != 0 && pa - self.pa < self.size
        } else {
            self.size != 0 && self.pa - pa < size
        }
    }
    fn covers(self, pa: u64, size: u64) -> bool {
        self.pa == pa && self.size == size
    }
}

// One padded counter per stripe. The generated store path reads only
// its own stripe, so even reservation publication avoids a shared bitmap RMW.
#[repr(C, align(64))]
#[derive(Default)]
struct Gate {
    reserved_lines: AtomicU64,
    lock: AtomicU32,
}
const _: () = assert!(size_of::<Gate>() == 64 && std::mem::offset_of!(Gate, lock) == 8);

struct LockedLines<'a> {
    gates: &'a [Gate; 64],
    mask: u64,
}
impl Drop for LockedLines<'_> {
    fn drop(&mut self) {
        for i in stripes(self.mask) {
            self.gates[i].lock.store(0, Ordering::Release);
        }
    }
}

fn stripes(mut mask: u64) -> impl Iterator<Item = usize> {
    std::iter::from_fn(move || {
        if mask == 0 {
            return None;
        }
        let i = mask.trailing_zeros();
        mask &= mask - 1;
        Some(i as usize)
    })
}

// A shared-mode gate for native locked RMWs. One line per CPU and
// physical stripe avoids a second bouncing line beside a guest counter.
#[repr(C, align(64))]
#[derive(Default)]
struct Resident(AtomicU32);

#[derive(Default)]
struct Slots {
    watched: bool,
    live: u32,
    local: Option<Reservation>,
    overflow: BTreeMap<usize, Option<Reservation>>,
}

impl Slots {
    fn removed(&mut self, n: u32, active: &AtomicU32) {
        self.live -= n;
        if self.watched && n != 0 {
            active.fetch_sub(n, Ordering::SeqCst);
        }
    }
    fn reset(&mut self, active: &AtomicU32) {
        self.removed(self.live, active);
        *self = Self {
            watched: self.watched,
            ..Self::default()
        };
    }
    fn get(&mut self, id: usize) -> &mut Option<Reservation> {
        if id == 0 {
            &mut self.local
        } else {
            self.overflow.entry(id).or_default()
        }
    }
    fn take(&mut self, id: usize) -> Option<Reservation> {
        if id == 0 {
            self.local.take()
        } else {
            self.overflow.remove(&id).flatten()
        }
    }
    fn entries(&mut self) -> impl Iterator<Item = &mut Option<Reservation>> {
        std::iter::once(&mut self.local).chain(self.overflow.values_mut())
    }
}
#[repr(align(64))]
struct Shard {
    slots: Mutex<Slots>,
    residents: [Resident; 64],
    in_fast_native: Resident,
}
impl Shard {
    fn lock(&self) -> Result<MutexGuard<'_, Slots>, VmmError> {
        self.slots
            .lock()
            .map_err(|_| VmmError::Device("exclusive monitor lock poisoned".into()))
    }
}
/// RAII token covering lock-free SMP stores. Pending barriers must wait for it
/// to drop before accessing RAM or publishing a reservation.
pub struct FastNativeGuard<'a> {
    flag: &'a AtomicU32,
}
impl Drop for FastNativeGuard<'_> {
    fn drop(&mut self) {
        self.flag.store(0, Ordering::Release);
    }
}
struct PendingReservation<'a>(&'a AtomicU32);
impl Drop for PendingReservation<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}
pub struct ExclusiveMonitor {
    gates: [Gate; 64],
    slots: Box<[Shard]>,
    active_count: Arc<AtomicU32>,
    observe: Once,
    excl_reservations: Resident,
    tlbi_wake: OnceLock<Arc<TlbiBroadcast>>,
}
impl Default for ExclusiveMonitor {
    fn default() -> Self {
        Self::new(1)
    }
}

impl ExclusiveMonitor {
    pub fn new(vcpu_count: usize) -> Self {
        Self {
            gates: std::array::from_fn(|_| Gate::default()),
            slots: (0..vcpu_count.max(1))
                .map(|_| Shard {
                    slots: Mutex::default(),
                    residents: std::array::from_fn(|_| Resident::default()),
                    in_fast_native: Resident::default(),
                })
                .collect(),
            active_count: Arc::new(AtomicU32::new(0)),
            observe: Once::new(),
            excl_reservations: Resident::default(),
            tlbi_wake: OnceLock::new(),
        }
    }

    pub fn shared(vcpu_count: usize) -> Arc<Self> {
        Arc::new(Self::new(vcpu_count))
    }
    /// Reattaching the same hub is harmless. Never redirect live waiters.
    pub fn try_attach_tlbi(&self, tlbi: Arc<TlbiBroadcast>) -> Result<(), VmmError> {
        if Arc::ptr_eq(self.tlbi_wake.get_or_init(|| tlbi.clone()), &tlbi) {
            Ok(())
        } else {
            Err(VmmError::InvalidConfig(
                "exclusive monitor already bound to another TLBI hub".into(),
            ))
        }
    }
    pub fn attach_tlbi(&self, tlbi: Arc<TlbiBroadcast>) {
        if let Err(e) = self.try_attach_tlbi(tlbi) {
            eprintln!("{e}");
        }
    }
    pub fn with_tlbi_wake(self, tlbi: Arc<TlbiBroadcast>) -> Self {
        self.attach_tlbi(tlbi);
        self
    }
    pub fn excl_reservations(&self) -> u32 {
        self.excl_reservations.0.load(Ordering::Acquire)
    }
    /// Dekker `SeqCst` handshake entering lock-free SMP store mode when no reservations exist.
    pub fn try_enter_fast_native(&self, vcpu: usize) -> Option<FastNativeGuard<'_>> {
        self.tlbi_wake.get()?;
        if vcpu >= self.slots.len() || self.excl_reservations.0.load(Ordering::Acquire) != 0 {
            return None;
        }
        let flag = &self.slots[vcpu].in_fast_native.0;
        if flag
            .compare_exchange(0, 1, Ordering::SeqCst, Ordering::Relaxed)
            .is_err()
        {
            return None;
        }
        if self.excl_reservations.0.load(Ordering::SeqCst) != 0 {
            flag.store(0, Ordering::Release);
            return None;
        }
        Some(FastNativeGuard { flag })
    }
    /// Diagnostic count independent of the stripe filter; call outside monitor callbacks.
    pub fn active_flag(&self) -> Arc<AtomicU32> {
        self.observe.call_once(|| {
            for shard in &self.slots {
                let mut slots = shard.slots.lock().unwrap_or_else(|p| p.into_inner());
                self.active_count.fetch_add(slots.live, Ordering::SeqCst);
                slots.watched = true;
            }
        });
        self.active_count.clone()
    }
    #[cfg(all(target_arch = "x86_64", any(windows, target_os = "linux")))]
    pub fn reserved_lines_ptr(&self) -> *const AtomicU64 {
        self.gates.as_ptr().cast()
    }
    #[cfg(all(target_arch = "x86_64", any(windows, target_os = "linux")))]
    pub fn resident_ptr(&self, id: usize) -> *const AtomicU32 {
        self.slot(id).0.residents.as_ptr().cast()
    }

    // Match lower_mem::store_guard. Rotate each physical page by eight
    // stripes, keeping adjacent 4 KiB-aligned per-CPU regions independent.
    fn line_mask(pa: u64, size: u64) -> u64 {
        let first = pa >> 6;
        let last = pa.saturating_add(size.saturating_sub(1)) >> 6;
        if last - first >= 127 {
            return u64::MAX;
        }
        (first..=last).fold(0, |mask, line| {
            mask | (1 << ((line + ((line >> 6) << 3)) & 63))
        })
    }

    fn lines(&self, pa: u64, size: u64) -> LockedLines<'_> {
        let mask = Self::line_mask(pa, size);
        // Acquire in ascending index order, including wraparound.
        for i in stripes(mask) {
            let gate = &self.gates[i].lock;
            while gate
                .compare_exchange_weak(0, 1, Ordering::SeqCst, Ordering::Relaxed)
                .is_err()
            {
                std::hint::spin_loop();
            }
            // LOCK CMPXCHG and JIT pin XCHG are totally ordered before each load.
            for shard in &self.slots {
                while shard.residents[i].0.load(Ordering::Acquire) != 0 {
                    std::hint::spin_loop();
                }
            }
        }
        LockedLines {
            gates: &self.gates,
            mask,
        }
    }

    fn unpublish_lines(&self, r: Reservation) {
        for i in stripes(Self::line_mask(r.pa, r.size)) {
            self.gates[i].reserved_lines.fetch_sub(1, Ordering::SeqCst);
        }
    }
    fn unpublish(&self, r: Reservation) {
        self.unpublish_lines(r);
        self.excl_reservations.0.fetch_sub(1, Ordering::SeqCst);
    }
    fn remove(&self, slots: &mut Slots, r: Reservation) {
        self.unpublish(r);
        slots.removed(1, &self.active_count);
    }
    fn slot(&self, id: usize) -> (&Shard, usize) {
        (&self.slots[id % self.slots.len()], id / self.slots.len())
    }
    fn enter_exclusive_barrier(&self) -> PendingReservation<'_> {
        let prev = self.excl_reservations.0.fetch_add(1, Ordering::SeqCst);
        let pending = PendingReservation(&self.excl_reservations.0);
        if let Some(tlbi) = self.tlbi_wake.get() {
            let mut bumped = prev == 0;
            if bumped {
                tlbi.bump_epoch();
            }
            for shard in &self.slots {
                while shard.in_fast_native.0.load(Ordering::SeqCst) != 0 {
                    if !bumped {
                        tlbi.bump_epoch();
                        bumped = true;
                    }
                    std::hint::spin_loop();
                }
            }
        }
        pending
    }
    /// Hold destination gates through publication and load; drain fast-native vCPUs first.
    pub fn record_with<E>(
        &self,
        vcpu: usize,
        pa: u64,
        size: u64,
        load: impl FnOnce() -> Result<u64, E>,
    ) -> Result<Result<u64, E>, VmmError> {
        let pending = self.enter_exclusive_barrier();
        let lines = self.lines(pa, size);
        let (shard, id) = self.slot(vcpu);
        let mut slots = shard.lock()?;
        for i in stripes(lines.mask) {
            self.gates[i].reserved_lines.fetch_add(1, Ordering::SeqCst);
        }
        let mut r = Reservation {
            pa,
            size,
            expected: 0,
        };
        match load() {
            Ok(value) => {
                r.expected = value;
                if let Some(old) = slots.get(id).replace(r) {
                    self.unpublish(old);
                } else {
                    slots.live += 1;
                    if slots.watched {
                        self.active_count.fetch_add(1, Ordering::SeqCst);
                    }
                }
                std::mem::forget(pending);
                Ok(Ok(value))
            }
            Err(e) => {
                self.unpublish_lines(r);
                Ok(Err(e))
            }
        }
    }
    pub fn clear_vcpu(&self, vcpu: usize) -> Result<(), VmmError> {
        let (shard, id) = self.slot(vcpu);
        let mut slots = shard.lock()?;
        if let Some(old) = slots.take(id) {
            self.remove(&mut slots, old);
        }
        Ok(())
    }
    pub fn clear_all(&self) -> Result<(), VmmError> {
        let _all = self.lines(0, u64::MAX);
        let mut cleared = 0u32;
        for shard in &self.slots {
            let mut slots = shard.lock()?;
            cleared += slots.live;
            slots.reset(&self.active_count);
        }
        self.reset_counts();
        if cleared != 0 {
            self.excl_reservations
                .0
                .fetch_sub(cleared, Ordering::SeqCst);
        }
        Ok(())
    }
    fn reset_counts(&self) {
        self.gates
            .iter()
            .for_each(|g| g.reserved_lines.store(0, Ordering::SeqCst));
    }
    /// Called on unwind after workers have joined, including a panicking load.
    pub fn clear_all_recover_poison(&self) {
        let _all = self.lines(0, u64::MAX);
        for shard in &self.slots {
            let mut slots = shard.slots.lock().unwrap_or_else(|p| p.into_inner());
            slots.reset(&self.active_count);
            shard.slots.clear_poison();
            shard.in_fast_native.0.store(0, Ordering::Release);
        }
        self.reset_counts();
        self.excl_reservations.0.store(0, Ordering::SeqCst);
    }

    /// For external writes, pair the barrier with publication before record_with's load.
    pub fn clear_overlapping(&self, pa: u64, size: u64) -> Result<(), VmmError> {
        fence(Ordering::SeqCst);
        let lines = self.lines(pa, size);
        self.invalidate(&lines, pa, size)
    }
    // Lock at most one shard at a time, always after gates.
    fn invalidate(&self, lines: &LockedLines<'_>, pa: u64, size: u64) -> Result<(), VmmError> {
        if stripes(lines.mask).all(|i| self.gates[i].reserved_lines.load(Ordering::SeqCst) == 0) {
            return Ok(());
        }
        for shard in &self.slots {
            let mut slots = shard.lock()?;
            let mut removed = 0;
            for slot in slots.entries() {
                if slot.is_some_and(|r| r.overlaps(pa, size))
                    && let Some(r) = slot.take()
                {
                    self.unpublish(r);
                    removed += 1;
                }
            }
            slots.removed(removed, &self.active_count);
        }
        Ok(())
    }
    pub fn with_store<E>(
        &self,
        pa: u64,
        size: u64,
        store: impl FnOnce() -> Result<(), E>,
    ) -> Result<Result<(), E>, VmmError> {
        let lines = self.lines(pa, size);
        let result = store();
        if result.is_ok() {
            self.invalidate(&lines, pa, size)?;
        }
        Ok(result)
    }
    pub fn try_store<E>(
        &self,
        vcpu: usize,
        pa: u64,
        size: u64,
        commit: impl FnOnce(u64) -> Result<bool, E>,
    ) -> Result<Result<bool, E>, VmmError> {
        let lines = self.lines(pa, size);
        let (shard, id) = self.slot(vcpu);
        let mut slots = shard.lock()?;
        let Some(r) = slots.take(id) else {
            return Ok(Ok(false));
        };
        let result = if r.covers(pa, size) {
            commit(r.expected)
        } else {
            Ok(false)
        };
        self.remove(&mut slots, r);
        drop(slots);
        if matches!(result, Ok(true)) {
            self.invalidate(&lines, pa, size)?;
        }
        Ok(result)
    }
    /// Run a hardware RMW under the same gates as reservation loads and stores.
    /// A callback returning `Ok(None)` must leave guest RAM unchanged. Its caller may
    /// then start a software RMW with `with_atomic` after these gates are released.
    pub(crate) fn with_atomic_ram<R, E>(
        &self,
        pa: u64,
        size: u64,
        op: impl FnOnce() -> Result<Option<R>, E>,
    ) -> Result<Result<Option<R>, E>, VmmError> {
        let lines = self.lines(pa, size);
        let result = op();
        // A completed CAS invalidates even if the comparison failed. Keep
        // conservative invalidation on errors, as with a software RMW.
        if !matches!(result, Ok(None)) {
            self.invalidate(&lines, pa, size)?;
        }
        Ok(result)
    }

    /// Run a software RMW after draining lock-free native stores and atomics.
    pub fn with_atomic<R, E>(
        &self,
        pa: u64,
        size: u64,
        op: impl FnOnce() -> Result<R, E>,
    ) -> Result<Result<R, E>, VmmError> {
        let _pending = self.enter_exclusive_barrier();
        let lines = self.lines(pa, size);
        let result = op();
        // Failed comparisons invalidate too, matching the reference model.
        self.invalidate(&lines, pa, size)?;
        Ok(result)
    }
}
pub(crate) fn extrema_update(
    operand: u64,
    bytes: u8,
    signed: bool,
    min: bool,
) -> impl Fn(u64) -> u64 {
    let operand = operand & crate::decode::ones(bytes * 8);
    // Flipping the sign bit maps signed order to unsigned order at this width.
    let bias = u64::from(signed) << (bytes * 8 - 1);
    move |current| {
        let smaller = (operand ^ bias) < (current ^ bias);
        if smaller == min { operand } else { current }
    }
}

/// Pure scalar LSE computation returning `(old_value, new_value)`.
pub fn compute_lse(op: AtomicOp, old: u64, operand: u64, bytes: u8) -> (u64, u64) {
    let mask = if bytes == 8 {
        u64::MAX
    } else {
        (1u64 << (u32::from(bytes) * 8)) - 1
    };
    let (old_m, op_m) = (old & mask, operand & mask);
    let next = match op {
        AtomicOp::Cas => old_m,
        AtomicOp::Swp => op_m,
        AtomicOp::LdAdd => old_m.wrapping_add(op_m) & mask,
        AtomicOp::LdClr => old_m & !op_m,
        AtomicOp::LdEor => old_m ^ op_m,
        AtomicOp::LdSet => old_m | op_m,
    };
    (old_m, next)
}

#[test]
fn monitor_rejects_rebinding_without_replacing_the_original_hub() -> Result<(), VmmError> {
    let monitor = ExclusiveMonitor::new(1);
    let first = TlbiBroadcast::shared();
    monitor.try_attach_tlbi(first.clone())?;
    monitor.try_attach_tlbi(first.clone())?;
    assert!(monitor.try_attach_tlbi(TlbiBroadcast::shared()).is_err());
    monitor.try_attach_tlbi(first)
}
