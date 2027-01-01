//! X0..2 are scratch. X3..15 hold whole architectural vectors, never partial lanes.
use super::abi::{CTX, vslot};
use super::emit::sse::Xmm::{self, *};
use super::emit::x64::Encoder;

pub(super) const HOST: [Xmm; 13] = [X3, X4, X5, X6, X7, X8, X9, X10, X11, X12, X13, X14, X15];
pub(super) const FP_BATCH_SLOTS: usize = X14 as usize - X3 as usize;

#[derive(Clone, Copy)]
struct Slot {
    guest: u8,
    dirty: bool,
    last: i8,
}

#[derive(Default, Clone, Copy)]
pub(super) struct Vectors([Option<Slot>; HOST.len()]);

impl Vectors {
    fn find(&self, r: u8) -> Option<usize> {
        self.0.iter().position(|s| s.is_some_and(|s| s.guest == r))
    }
}

impl Encoder {
    pub(super) fn pin_vector(&mut self, r: u8, dirty: bool) {
        let i = self.vectors.0.iter().position(Option::is_none);
        if let Some(i) = i {
            self.movdqu_load(HOST[i], CTX, vslot(r));
            self.vectors.0[i] = Some(Slot {
                guest: r,
                dirty,
                last: 0,
            });
        }
    }

    pub(super) fn vector_pair(&mut self, rd: u8, rm: u8) -> Option<(Xmm, Xmm)> {
        let i = self.vectors.find(rd)?;
        let k = self.vectors.find(rm)?;
        self.vectors.0[i].as_mut()?.dirty = true;
        Some((HOST[i], HOST[k]))
    }

    pub(super) fn read_vector(&mut self, dst: Xmm, r: u8) {
        self.read_vector_in::<{ HOST.len() }>(dst, r);
    }

    pub(super) fn read_vector_in<const N: usize>(&mut self, dst: Xmm, r: u8) {
        if let Some(i) = self.vectors.find(r) {
            if let Some(s) = &mut self.vectors.0[i] {
                s.last = self.prefix;
            }
            self.movdqa(dst, HOST[i]);
        } else if let Some(i) = self.vectors.0[..N].iter().position(Option::is_none) {
            self.movdqu_load(HOST[i], CTX, vslot(r));
            self.movdqa(dst, HOST[i]);
            self.vectors.0[i] = Some(Slot {
                guest: r,
                dirty: false,
                last: self.prefix,
            });
        } else {
            // A speculative read cannot evict an uncommitted destination.
            self.movdqu_load(dst, CTX, vslot(r));
        }
    }

    pub(super) fn borrow_scratch(&mut self, host: Xmm) {
        let i = host as usize - X3 as usize;
        if let Some(slot) = self.vectors.0[i].take()
            && slot.dirty
        {
            self.movdqu_store(CTX, vslot(slot.guest), host);
        }
    }

    /// Commit X0 only after all exception checks for this instruction.
    pub(super) fn write_vector(&mut self, r: u8) {
        self.cache_vector::<{ HOST.len() }>(r, 0, true);
    }

    pub(super) fn cache_batch_result(&mut self, r: u8, speculative: u32) {
        self.cache_vector::<FP_BATCH_SLOTS>(r, speculative, false);
    }

    fn cache_vector<const N: usize>(&mut self, r: u8, protected: u32, dirty: bool) {
        let i = self.vectors.find(r).unwrap_or_else(|| {
            let rank = |i: usize| {
                let slot = self.vectors.0[i];
                let pinned =
                    N != HOST.len() && slot.is_some_and(|s| protected & (1 << s.guest) != 0);
                (pinned, slot.map(|s| s.last))
            };
            let mut victim = 0;
            for j in 1..N {
                if rank(j) < rank(victim) {
                    victim = j;
                }
            }
            debug_assert!(!rank(victim).0);
            self.borrow_scratch(HOST[victim]);
            victim
        });
        self.movdqa(HOST[i], X0);
        self.vectors.0[i] = Some(Slot {
            guest: r,
            dirty,
            last: self.prefix,
        });
    }

    // Keep the pre-run architectural values available to a retry even if
    // the speculative outputs reuse exactly the same host registers.
    pub(super) fn checkpoint_batch_dests(&mut self, dests: u32) {
        for (i, host) in HOST.into_iter().enumerate() {
            if let Some(mut s) = self.vectors.0[i]
                && s.dirty
                && dests & (1 << s.guest) != 0
            {
                self.movdqu_store(CTX, vslot(s.guest), host);
                s.dirty = false;
                self.vectors.0[i] = Some(s);
            }
        }
    }

    pub(super) fn commit_batch_dests(&mut self, dests: u32) {
        for slot in self.vectors.0.iter_mut().flatten() {
            slot.dirty |= dests & (1 << slot.guest) != 0;
        }
    }

    // On a conditional side exit the fall-through still owns the original mapping.
    pub(super) fn spill_vectors(&mut self, vectors: Vectors) {
        for (host, slot) in HOST.into_iter().zip(vectors.0) {
            if let Some(s) = slot
                && s.dirty
            {
                self.movdqu_store(CTX, vslot(s.guest), host);
            }
        }
    }

    pub(super) fn flush_vectors(&mut self) {
        // NEON helpers consume both register files. In particular SysV
        // argument setup may overwrite live RSI/RDI before the call.
        self.commit_staged_flags();
        self.flush_registers();
    }

    pub(super) fn flush_registers(&mut self) {
        std::mem::take(&mut self.regs).spill(self);
        let vectors = std::mem::take(&mut self.vectors);
        self.spill_vectors(vectors);
    }
}
