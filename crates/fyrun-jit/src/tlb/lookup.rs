//! Native FastTLB probes. The second way is emitted with the deferred exits.
use super::{ATOMIC, EXCLUSIVE, Entry, IC_CLEAN, Layout, TlbSet, WRITE};
use crate::ExitEdge;
use crate::abi::{CTX, ELIGIBILITY_BIAS, FAST};
use crate::emit::x64::{Alu::*, Cc, Encoder, Reg::*, Shift::*};
use std::mem::offset_of;

impl Encoder {
    // AX is the VA. Leave the matched tag in CX and the entry in R8.
    pub(crate) fn lookup(
        &mut self,
        bytes: u8,
        pair: bool,
        permission: u32,
        layout: Layout,
        misses: &mut crate::exits::Sites,
    ) {
        let last = pair.then_some(bytes);
        self.lookup_span(FAST, bytes, last, permission, layout, misses);
    }

    pub(crate) fn lookup_span(
        &mut self,
        table: i32,
        bytes: u8,
        last: Option<u8>,
        permission: u32,
        layout: Layout,
        misses: &mut crate::exits::Sites,
    ) {
        let scale = size_of::<TlbSet>().trailing_zeros() as u8;
        let mask = |shift: u8| (u64::MAX << shift) | u64::from(bytes - 1);
        self.mov(R8, Ax, true);
        let mixed = layout.lower != layout.upper;
        if mixed {
            // VA[55] selects both TG and mask, even for top-byte tags.
            self.mov(Dx, Ax, true);
            self.shift(Shl, Dx, 8, true);
            self.imm(Cx, (layout.lower - scale).into());
            self.imm(Dx, (layout.upper - scale).into());
            self.cmov(Cc::Sign, Cx, Dx, false);
            self.imm(R9, mask(layout.lower));
            self.imm(Dx, mask(layout.upper));
            self.cmov(Cc::Sign, R9, Dx, true);
            self.shift_cl(Shr, R8, true);
        } else {
            self.shift(Shr, R8, layout.lower - scale, true);
        }
        self.immediate(And, R8, (layout.mask << scale) as i32);
        self.alu_mem(Add, R8, CTX, table, true);
        let tag = if permission & WRITE != 0 {
            offset_of!(Entry, wr_tag)
        } else {
            offset_of!(Entry, rd_tag)
        };
        // Probe #1 checks VA against entry.{rd_tag|wr_tag} and leaves the matched tag in CX.
        self.mov(Cx, Ax, true);
        if mixed {
            self.alu(And, Cx, R9, true);
        } else {
            self.immediate(And, Cx, mask(layout.lower) as i32);
        }
        self.alu_mem(Cmp, Cx, R8, tag as i32, true);
        misses.probe_way1(self.jump(Some(Cc::NotEqual)), tag as u8);
        // Both ways resume here with R8 pointing to the matching entry.
        // A tag occurs at most once per set, so one eligibility test suffices.
        let extra = permission & (ATOMIC | EXCLUSIVE | IC_CLEAN);
        debug_assert!(extra == 0 || table == FAST);
        if extra != 0 {
            self.mov(Dx, R8, true);
            self.shift(Shr, Dx, size_of::<Entry>().trailing_zeros() as u8, true);
            self.alu_mem(Add, Dx, CTX, ELIGIBILITY_BIAS, true);
            self.mem(false, &[0xf6], 0, Dx, 0, false);
            self.bytes.push(extra as u8);
            misses.push(self.jump(Some(Cc::Equal)), ExitEdge::TlbEligibility);
        }
        if bytes == 16 && permission & ATOMIC != 0 {
            // Slot::bind guarantees only 8-byte host alignment. The VA is
            // aligned, so check the delta before publishing a CASP resident.
            self.mem(
                false,
                &[0xf6],
                0,
                R8,
                offset_of!(Entry, host_delta) as i32,
                false,
            );
            self.bytes.push(15);
            misses.push(self.jump(Some(Cc::NotEqual)), ExitEdge::TlbEligibility);
        }
        // Probe #2 checks the end of a pair or unaligned span against CX (including VA wrap).
        if let Some(offset) = last {
            self.lea(Dx, Ax, i32::from(offset));
            if mixed {
                self.alu(And, Dx, R9, true);
            } else {
                self.immediate(And, Dx, mask(layout.lower) as i32);
            }
            self.alu(Cmp, Dx, Cx, true);
            misses.push(self.jump(Some(Cc::NotEqual)), ExitEdge::TlbSpanEnd);
        }
    }
}
