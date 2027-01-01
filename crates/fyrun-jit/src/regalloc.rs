//! Compile-time guest register cache. Reserve scratch before allocating inputs
//! or emitting guards so every exit sees the mapping at its branch site.
use super::abi::{BUDGET, BUDGET_REG, CTX, SP_REG, X0_REG, slot};
use super::emit::x64::{Encoder, Reg, Reg::*};

// Only dynamic mappings and CSE host addresses compete for these slots.
pub(super) const HOST: [Reg; 8] = [R13, R12, Si, Di, Bx, R11, R9, R8];
// Only these slots may hold an address spanning multiple instructions.
// SysV helpers either flush all mappings or preserve SI and DI explicitly.
pub(super) const STABLE: usize = 5;
pub(super) const VOLATILE: u16 = (1 << R8 as u8) | (1 << R9 as u8) | (1 << R11 as u8);
const SAVED: [Reg; 8] = [R13, R14, R15, R12, Si, Di, Bx, Bp];

#[derive(Clone, Copy, PartialEq, Eq)]
struct Slot {
    guest: u8,
    dirty: bool,
    last: u16,
}

#[derive(Default, Clone, Copy, PartialEq, Eq)]
pub(super) struct Registers {
    slots: [Option<Slot>; HOST.len()],
    // At most four touches per instruction in a 64-word translation.
    clock: u16,
    pub next_use: Option<super::ir::Horizon>,
    pinned: [Option<u8>; HOST.len()],
    stacked: u32,
    reserved: u16,
}

impl Registers {
    fn find(&self, r: u8) -> Option<usize> {
        self.slots
            .iter()
            .position(|s| s.is_some_and(|s| s.guest == r))
    }

    pub fn cached(&self, r: u8) -> Option<Reg> {
        if r == 0 {
            Some(X0_REG)
        } else {
            self.find(r).map(|i| HOST[i])
        }
    }

    fn available(&self, i: usize) -> bool {
        self.pinned[i].is_none() && self.reserved & (1 << HOST[i] as u8) == 0
    }

    fn victim(&self) -> usize {
        use std::cmp::Reverse;
        if let Some(i) = (0..HOST.len()).find(|&i| self.slots[i].is_none() && self.available(i)) {
            return i;
        }
        // Empty slots sort first. Larger instruction indices include the
        // no-use sentinel. Without a horizon retain the original pure LRU.
        let rank = |i: usize| {
            let value = self.slots[i].map(|slot| {
                let next = self.next_use.as_ref().map_or(0, |h| h[slot.guest as usize]);
                (
                    Reverse(next),
                    self.next_use.is_some() && slot.dirty,
                    slot.last,
                )
            });
            (!self.available(i), value)
        };
        let mut best = 0;
        for i in 1..HOST.len() {
            if rank(i) < rank(best) {
                best = i;
            }
        }
        debug_assert!(self.available(best));
        best
    }

    pub fn spill(self, code: &mut Encoder) {
        if self.stacked != 0 {
            code.lea(Sp, Sp, STACK_BYTES);
        }
        for (host, slot_info) in HOST.into_iter().zip(self.slots) {
            if let Some(s) = slot_info
                && s.dirty
            {
                code.store(CTX, slot(s.guest), host, 8);
            }
        }
    }
}

// Only scalar, helper-free spans can own stack scratch. One slot per Rn
// allows overlapping lifetimes in any order. Exit snapshots unwind it too.
const STACK_BYTES: i32 = 32 * 8;

impl Encoder {
    pub(super) fn transfer_scratch(
        t: fyrun_arm64::Transfer,
        layout: super::tlb::Layout,
        guard: super::lower::mem::StoreGuard,
    ) -> u16 {
        // R8 is the TLB entry, R11 holds optional writeback, R9 holds
        // a mixed-granule mask, vector/XZR data or the SMP store stripe.
        let mut mask = 1 << R8 as u8;
        if t.index != fyrun_arm64::Index::Offset {
            mask |= 1 << R11 as u8;
        }
        if layout.lower != layout.upper
            || (t.vector && t.bytes < 8)
            || (!t.vector && (t.rt == 31 || t.second == Some(31)))
            || (!t.load && guard == super::lower::mem::StoreGuard::Smp)
        {
            mask |= 1 << R9 as u8;
        }
        mask
    }

    // Non-scalar lowerers may call helpers or use R8/R9/R11 implicitly
    // (including SysV timer reads and Win64 PAuth argument setup). Opt in
    // only for classes with a known, smaller scratch set. IBTC probes run
    // after writeback. Division, multiplication and shifts use AX/CX/DX.
    pub(super) fn prepare_gprs(
        &mut self,
        node: &super::ir::IrNode,
        layout: super::tlb::Layout,
        guard: super::lower::mem::StoreGuard,
    ) {
        use fyrun_arm64::Instruction as I;
        let mask = if let Some(a) = node.access {
            Self::transfer_scratch(a.transfer, layout, guard)
        } else {
            match node.insn {
                Ok(I::Integer { .. } | I::IntExt(_) | I::Nop | I::Branch { .. }) => 0,
                Ok(I::Float(_)) => VOLATILE & !(1 << R11 as u8),
                _ => VOLATILE,
            }
        };
        self.reserve_gprs(mask);
    }

    pub(super) fn reserve_gprs(&mut self, mask: u16) {
        self.regs.reserved = mask;
        if mask != 0 {
            for (i, &host) in HOST.iter().enumerate().skip(STABLE) {
                if mask & (1 << host as u8) != 0 {
                    self.evict(i);
                }
            }
        }
    }

    pub(super) fn borrow_condition_scratch(&mut self) {
        self.reserve_gprs(self.regs.reserved | (1 << R8 as u8));
    }

    pub(super) fn volatile_gprs_empty(&self) -> bool {
        self.regs.slots[STABLE..].iter().all(Option::is_none)
    }

    fn evict(&mut self, i: usize) {
        if let Some(s) = self.regs.slots[i].take()
            && s.dirty
        {
            self.store(CTX, slot(s.guest), HOST[i], 8);
        }
    }

    pub(super) fn save_base(&mut self, rn: u8) -> Reg {
        let pinned = self.regs.pinned.iter().flatten().count();
        let live = self
            .regs
            .next_use
            .as_ref()
            // Without a horizon, leave enough slots for every dynamic GPR.
            .map_or(self.dynamic_gprs, |h| {
                h.iter().filter(|&&next| next != u16::MAX).count()
            });
        if pinned < 2 && live + pinned < HOST.len() {
            let saved = self.regs.reserved;
            self.regs.reserved |= VOLATILE;
            let i = self.regs.victim();
            self.regs.reserved = saved;
            self.evict(i);
            self.regs.pinned[i] = Some(rn);
            self.mov(HOST[i], Ax, true);
            HOST[i]
        } else {
            if self.regs.stacked == 0 {
                self.lea(Sp, Sp, -STACK_BYTES);
            }
            self.regs.stacked |= 1 << rn;
            self.store(Sp, 8 * i32::from(rn), Ax, 8);
            Ax
        }
    }

    pub(super) fn saved_base(&mut self, rn: u8) -> Reg {
        if let Some(i) = self.regs.pinned.iter().position(|&p| p == Some(rn)) {
            HOST[i]
        } else {
            debug_assert_ne!(self.regs.stacked & (1 << rn), 0);
            self.load(Ax, Sp, 8 * i32::from(rn), 8, false);
            Ax
        }
    }

    pub(super) fn release_base(&mut self, rn: u8) {
        if let Some(i) = self.regs.pinned.iter().position(|&p| p == Some(rn)) {
            self.regs.pinned[i] = None;
        } else {
            self.regs.stacked &= !(1 << rn);
            if self.regs.stacked == 0 {
                self.lea(Sp, Sp, STACK_BYTES);
            }
        }
    }

    pub(super) fn load_pins(&mut self) {
        self.sp_aligned_16 = false;
        self.load(SP_REG, CTX, slot(31), 8, false);
        self.load(X0_REG, CTX, slot(0), 8, false);
    }

    pub(super) fn store_pins(&mut self) {
        self.store(CTX, slot(31), SP_REG, 8);
        self.store(CTX, slot(0), X0_REG, 8);
    }

    pub(super) fn save_host(&mut self) {
        for reg in SAVED {
            self.push(reg);
        }
        #[cfg(windows)]
        {
            self.immediate(super::emit::x64::Alu::Sub, Sp, 160);
            for (i, &xmm) in super::xmm_cache::HOST[3..].iter().enumerate() {
                self.movdqu_store(Sp, 16 * i as i32, xmm);
            }
        }
        self.load(BUDGET_REG, CTX, BUDGET, 8, false);
        self.load_pins();
    }

    pub(super) fn leave(&mut self) {
        if self.shared_leave {
            let site = self.jump(None);
            self.leave_sites.push(site);
            return;
        }
        self.store(CTX, BUDGET, BUDGET_REG, 8);
        self.store_pins();
        #[cfg(windows)]
        {
            for (i, &xmm) in super::xmm_cache::HOST[3..].iter().enumerate() {
                self.movdqu_load(xmm, Sp, 16 * i as i32);
            }
            self.immediate(super::emit::x64::Alu::Add, Sp, 160);
        }
        for reg in SAVED.into_iter().rev() {
            self.pop(reg);
        }
        self.ret();
    }

    /// Register 31 is handled by the caller (SP or XZR). Allocation and
    /// write-back emit MOVs only, preserving live EFLAGS for ADC/CCMP/CSEL.
    pub(super) fn allocate(&mut self, r: u8, write: bool) -> Reg {
        debug_assert!(r < 31);
        if r == 0 {
            return X0_REG;
        }
        let i = self.regs.find(r).unwrap_or_else(|| self.regs.victim());
        let host = HOST[i];
        let old = self.regs.slots[i];
        let hit = old.is_some_and(|s| s.guest == r);
        if !hit {
            self.evict(i);
            if !write {
                self.load(host, CTX, slot(r), 8, false);
            }
        }
        self.regs.clock += 1;
        self.regs.slots[i] = Some(Slot {
            guest: r,
            last: self.regs.clock,
            dirty: write || (hit && old.is_some_and(|s| s.dirty)),
        });
        host
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pins_survive_flush_and_two_concurrent_bases() {
        let mut code = Encoder::default();
        for write in [false, true] {
            assert!(code.allocate(0, write) == X0_REG);
        }
        code.get(Ax, 31, true);
        code.put(31, true, Dx);
        code.flush_registers();
        let mut expected = Encoder::default();
        expected.mov(Ax, SP_REG, true);
        expected.mov(SP_REG, Dx, true);
        assert_eq!(code.bytes, expected.bytes);
        assert!(code.regs.cached(0) == Some(X0_REG));
        assert!(code.regs.cached(31).is_none()); // XZR in register-only forms

        let a = code.save_base(0);
        let b = code.save_base(31);
        assert!(HOST.contains(&a) && HOST.contains(&b) && a != b);
        for r in 1..=30 {
            let host = code.allocate(r, true);
            assert!(host != a && host != b && host != SP_REG && host != X0_REG);
        }
        assert!(code.saved_base(0) == a && code.saved_base(31) == b);
        code.release_base(31);
        code.release_base(0);
        assert_eq!(code.regs.stacked, 0);
    }

    #[test]
    fn victim_orders_empty_dead_distance_clean_and_age() {
        let mut code = Encoder::default();
        for r in 0..HOST.len() as u8 {
            assert_eq!(code.regs.victim(), usize::from(r));
            code.allocate(r + 1, r == 0);
        }
        assert_eq!(code.regs.victim(), 0); // unhinted LRU
        let mut horizon = [u16::MAX; 31];
        code.regs.next_use = Some(horizon);
        assert_eq!(code.regs.victim(), 1); // oldest clean dead slot
        horizon[2..=HOST.len()].fill(7);
        code.regs.next_use = Some(horizon);
        assert_eq!(code.regs.victim(), 0); // dead dirty beats live clean
        horizon[1] = 9;
        horizon[4] = 9;
        code.regs.next_use = Some(horizon);
        assert_eq!(code.regs.victim(), 3);
        horizon[1] = 10;
        code.regs.next_use = Some(horizon);
        assert_eq!(code.regs.victim(), 0);
    }

    use crate::fast_traps::tests::{check, pair, setup};
    use fyrun_arm64::PauthPolicy;
    use fyrun_types::VmmError;

    fn pressure() -> Vec<u32> {
        // Dirty every dynamic slot, including R11, R9 and R8.
        (1..=8).map(|r| 0x9100_0400 | r << 5 | r).collect()
    }

    #[test]
    fn rotate_chain_keeps_eight_accumulators_and_matches_interpreter() -> Result<(), VmmError> {
        use fyrun_arm64::Instruction;
        let mut words = pressure();
        for r in 1..=8 {
            let other = r % 8 + 1;
            words.extend([
                0x4ac0_2c00 | (other << 16) | r << 5 | r, // EOR Wd,Wd,Wm,ROR #11
                0x0b00_0000 | (r << 16) | other << 5 | r, // ADD Wd,Wn,Wd
                0x1380_1800 | (r << 16) | r << 5 | r,     // ROR Wd,Wd,#6
            ]);
        }
        let traffic = |mask| -> Result<usize, VmmError> {
            let mut code = Encoder::default();
            code.reserve_gprs(mask);
            for &word in &words {
                match fyrun_arm64::decode(word) {
                    Ok(Instruction::Integer { op, rd, rn, width }) => {
                        code.integer(0, op, rd, rn, width)
                    }
                    Ok(Instruction::IntExt(i)) => code.int_ext(i)?,
                    _ => return Err(VmmError::Unsupported("rotate chain")),
                }
            }
            let mut count = 0;
            for r in 1..=8 {
                for host in HOST {
                    let mut load = Encoder::default();
                    load.load(host, CTX, slot(r), 8, false);
                    let mut store = Encoder::default();
                    store.store(CTX, slot(r), host, 8);
                    for op in [load, store] {
                        count += code
                            .bytes
                            .windows(op.bytes.len())
                            .filter(|b| *b == op.bytes)
                            .count();
                    }
                }
            }
            Ok(count)
        };
        assert_eq!(traffic(0)?, 8); // Initial reads only, no intermediate writeback.
        assert!(traffic(VOLATILE)? > 8);
        words.extend([0xeb08_0028, 0x6a27_00e7, 0x1388_0108, 0xd65f_03c0]);
        let (m, mut s) = setup(&words, &[])?;
        s.x = std::array::from_fn(|i| 0x8765_4321_0000_0000 | (i as u64 * 0x12345));
        s.x[30] = s.pc;
        let (mut j, mut v) = pair(&m, s, PauthPolicy::FullQarma5)?;
        for n in [words.len() as u64 * 64, 7, 24, 11, 123] {
            assert_eq!(check(&mut j, &mut v, n)?, 0);
        }
        Ok(())
    }

    #[test]
    fn volatile_slots_survive_cold_and_warm_boundaries() -> Result<(), VmmError> {
        for tail in [
            &[0xf900_0008, 0xf940_0009][..], // store, load
            &[0xf827_0009, 0xf940_000a],     // LDADD and readback
            &[0x1e62_2820, 0x9e78_0009],     // FADD, FCVTZS
            &[0xdac1_00e8, 0xdac1_10e8],     // PACIA/AUTIA X8,X7
            &[0xc85f_fc09, 0xd503_3f5f],     // LDAXR, CLREX
            &[0xd400_0001],                  // SVC, kernel returns to the following instruction
            &[],                             // indirect dispatch with all slots still dirty
        ] {
            let mut words = pressure();
            words.extend_from_slice(tail);
            words.extend([0x8b07_00ca, 0xca08_014b, 0xd65f_03c0]);
            let (m, mut s) = setup(&words, &[0xd69f_03e0])?;
            let (reference, _) = setup(&words, &[0xd69f_03e0])?;
            s.x[0] = 0x5000;
            s.x[30] = s.pc;
            s.sys.sctlr_el1 |= 1 << 31;
            s.sys.cpacr_el1 = 3 << 20;
            s.v[1] = u128::from(1.5f64.to_bits());
            s.v[2] = u128::from(2.5f64.to_bits());
            let (mut j, _) = pair(&m, s.clone(), PauthPolicy::FullQarma5)?;
            let (_, mut v) = pair(&reference, s, PauthPolicy::FullQarma5)?;
            let len = words.len() as u64 + u64::from(tail == [0xd400_0001]);
            check(&mut j, &mut v, len * 3)?;
            if tail.first() == Some(&0xf900_0008) {
                assert!(j.stats().fast_misses > 0);
            }
            assert_eq!(check(&mut j, &mut v, len * 16)?, 0, "{tail:x?}");
            assert_eq!(j.state().x[6], 19);
        }
        Ok(())
    }
}
