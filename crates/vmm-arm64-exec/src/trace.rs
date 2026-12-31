//! Optional shared ARM64 boundary diagnostics. No guest state is changed.
use crate::{CpuState, Interpreter, Platform, RunOutcome, StepOutcome};
use std::collections::VecDeque;
use std::fmt;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::sync::{Arc, Mutex};
use vmm_contracts::VmmError;

pub const MAX_TRACE_CAPACITY: usize = 4096;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum El0TraceEvent {
    Svc {
        vcpu: u16,
        elr: u64,
        imm: u16,
        x16: u64,
        x0: u64,
        x1: u64,
        x2: u64,
        x3: u64,
    },
    EretToEl0 {
        vcpu: u16,
        elr: u64,
        x0: u64,
        carry: bool,
    },
    El0Sync {
        vcpu: u16,
        elr: u64,
        esr: u64,
        far: u64,
    },
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct El0TraceSummary {
    pub svc_total: u64,
    pub eret_el0_total: u64,
    pub el0_sync_total: u64,
    pub wfi_total: u64,
    pub irq_total: u64,
    pub fiq_total: u64,
}

pub const MAX_WATCH_PCS: usize = 32;

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct PcWatch {
    pub pc: u64,
    pub hits: u64,
    pub last_x0: u64,
    pub last_x8: u64,
}

pub struct El0Trace {
    watches: Vec<(u64, Mutex<PcWatch>)>,
    capacity: usize,
    events: Mutex<VecDeque<El0TraceEvent>>,
    svc: AtomicU64,
    eret: AtomicU64,
    sync: AtomicU64,
    wfi: AtomicU64,
    irq: AtomicU64,
    fiq: AtomicU64,
}

impl<P: Platform> Interpreter<P> {
    pub fn set_el0_trace(&mut self, trace: Option<Arc<El0Trace>>) {
        self.el0_trace = trace;
    }

    pub(crate) fn has_watch_pcs(&self) -> bool {
        self.el0_trace
            .as_deref()
            .is_some_and(El0Trace::has_watch_pcs)
    }

    /// A synchronous exception consumes a step even when the vector itself faults.
    pub fn run(&mut self, budget: u64) -> Result<RunOutcome, VmmError> {
        if self.has_watch_pcs() {
            self.run_loop::<true>(budget)
        } else {
            self.run_loop::<false>(budget)
        }
    }

    // Single-step callers may replace the trace between calls.
    pub fn step(&mut self) -> Result<StepOutcome, VmmError> {
        if self.has_watch_pcs() {
            self.step_inner::<true>()
        } else {
            self.step_inner::<false>()
        }
    }
}

impl El0Trace {
    pub fn new(capacity: usize) -> Result<Self, VmmError> {
        Self::with_watch_pcs(capacity, Vec::new())
    }

    pub fn with_watch_pcs(capacity: usize, mut pcs: Vec<u64>) -> Result<Self, VmmError> {
        if pcs.len() > MAX_WATCH_PCS || pcs.iter().any(|pc| pc & 3 != 0) {
            return Err(VmmError::InvalidConfig(format!(
                "--trace-pc requires at most {MAX_WATCH_PCS} four-byte aligned addresses"
            )));
        }
        pcs.sort_unstable();
        pcs.dedup();
        if !(1..=MAX_TRACE_CAPACITY).contains(&capacity) {
            return Err(VmmError::InvalidConfig(format!(
                "EL0 trace capacity must be 1..={MAX_TRACE_CAPACITY}"
            )));
        }
        Ok(Self {
            watches: pcs
                .into_iter()
                .map(|pc| {
                    (
                        pc,
                        Mutex::new(PcWatch {
                            pc,
                            ..Default::default()
                        }),
                    )
                })
                .collect(),
            capacity,
            events: Mutex::new(VecDeque::with_capacity(capacity)),
            svc: AtomicU64::new(0),
            eret: AtomicU64::new(0),
            sync: AtomicU64::new(0),
            wfi: AtomicU64::new(0),
            irq: AtomicU64::new(0),
            fiq: AtomicU64::new(0),
        })
    }

    pub fn has_watch_pcs(&self) -> bool {
        !self.watches.is_empty()
    }

    fn watch(&self, pc: u64) -> Option<&Mutex<PcWatch>> {
        let i = self.watches.binary_search_by_key(&pc, |w| w.0).ok()?;
        Some(&self.watches[i].1)
    }

    pub fn is_watched_pc(&self, pc: u64) -> bool {
        self.watch(pc).is_some()
    }

    pub(crate) fn record_pc(&self, cpu: &CpuState) {
        if let Some(slot) = self.watch(cpu.pc) {
            let mut w = slot.lock().unwrap_or_else(|e| e.into_inner());
            w.hits = w.hits.saturating_add(1);
            w.last_x0 = cpu.x[0];
            w.last_x8 = cpu.x[8];
        }
    }

    pub fn pc_snapshot(&self) -> Vec<PcWatch> {
        self.watches
            .iter()
            .map(|(_, w)| *w.lock().unwrap_or_else(|e| e.into_inner()))
            .collect()
    }

    fn push(&self, counter: &AtomicU64, event: El0TraceEvent) {
        let mut events = self.events.lock().unwrap_or_else(|e| e.into_inner());
        if events.len() == self.capacity {
            events.pop_front();
        }
        events.push_back(event);
        counter.fetch_add(1, Relaxed);
    }

    pub(crate) fn record_sync(&self, vcpu: u16, cpu: &CpuState, elr: u64, ec: u8, iss: u32) {
        if cpu.pstate.el != 0 {
            return;
        }
        if ec == 0x15 {
            self.push(
                &self.svc,
                El0TraceEvent::Svc {
                    vcpu,
                    elr,
                    imm: iss as u16,
                    x16: cpu.x[16],
                    x0: cpu.x[0],
                    x1: cpu.x[1],
                    x2: cpu.x[2],
                    x3: cpu.x[3],
                },
            );
        } else {
            self.push(
                &self.sync,
                El0TraceEvent::El0Sync {
                    vcpu,
                    elr,
                    esr: cpu.sys.esr_el1,
                    far: cpu.sys.far_el1,
                },
            );
        }
    }

    pub(crate) fn record_eret_el0(&self, vcpu: u16, cpu: &CpuState, elr: u64) {
        if cpu.pstate.el == 0 {
            self.push(
                &self.eret,
                El0TraceEvent::EretToEl0 {
                    vcpu,
                    elr,
                    x0: cpu.x[0],
                    carry: cpu.pstate.nzcv & 2 != 0,
                },
            );
        }
    }

    pub(crate) fn record_wfi(&self) {
        self.wfi.fetch_add(1, Relaxed);
    }
    pub(crate) fn record_interrupt(&self, fiq: bool) {
        let counter = if fiq { &self.fiq } else { &self.irq };
        counter.fetch_add(1, Relaxed);
    }

    pub fn snapshot(&self) -> (El0TraceSummary, Vec<El0TraceEvent>) {
        let events = self.events.lock().unwrap_or_else(|e| e.into_inner());
        let summary = El0TraceSummary {
            svc_total: self.svc.load(Relaxed),
            eret_el0_total: self.eret.load(Relaxed),
            el0_sync_total: self.sync.load(Relaxed),
            wfi_total: self.wfi.load(Relaxed),
            irq_total: self.irq.load(Relaxed),
            fiq_total: self.fiq.load(Relaxed),
        };
        (summary, events.iter().copied().collect())
    }
}

impl fmt::Display for El0TraceSummary {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "svc_total={} eret_el0_total={} el0_sync_total={} wfi_total={} irq_total={} fiq_total={}",
            self.svc_total,
            self.eret_el0_total,
            self.el0_sync_total,
            self.wfi_total,
            self.irq_total,
            self.fiq_total
        )
    }
}

impl fmt::Display for El0TraceEvent {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Svc {
                vcpu,
                elr,
                imm,
                x16,
                x0,
                x1,
                x2,
                x3,
            } => write!(
                f,
                "Svc vcpu={vcpu} elr={elr:#x} imm={imm:#x} x16={x16:#x} x0={x0:#x} x1={x1:#x} x2={x2:#x} x3={x3:#x}"
            ),
            Self::EretToEl0 {
                vcpu,
                elr,
                x0,
                carry,
            } => write!(
                f,
                "EretToEl0 vcpu={vcpu} elr={elr:#x} x0={x0:#x} carry={carry}"
            ),
            Self::El0Sync {
                vcpu,
                elr,
                esr,
                far,
            } => write!(
                f,
                "El0Sync vcpu={vcpu} elr={elr:#x} esr={esr:#x} far={far:#x}"
            ),
        }
    }
}

// The JIT constructs its private Interpreter synchronously on the worker thread.
// Hand off the handle once, and clear it even if construction fails before consumption.
thread_local! {
    pub(crate) static INITIAL_TRACE: std::cell::Cell<Option<Arc<El0Trace>>> = const { std::cell::Cell::new(None) };
}
