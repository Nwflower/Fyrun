//! One flat path per translation. Bit 31 denotes SP, never XZR.
use super::lower::mem::{Access, StoreGuard};
use super::lower::mem_ext::Extended;
use fyrun_arm64::{
    AtomicOp, Branch, DecodeFault, ExtOp, FloatOp, Index, Instruction, IntegerOp, IsaExt, MemExt,
    Operand, PairKind, VectorOp, decode,
};

pub(super) type Horizon = [u16; 31];

pub(super) struct IrNode {
    pub pc: u64,
    pub word: u32,
    pub insn: Result<Instruction, DecodeFault>,
    pub access: Option<Access>,
    pub extended: Option<Extended>,
    pub redirect: Option<u64>,
    pub uses: u32,
    pub defs: u32,
    pub reads_nzcv: bool,
    pub writes_nzcv: bool,
    pub is_barrier_or_call: bool,
    pub group: Option<usize>,
}

fn gpr(r: u8) -> u32 {
    (1 << r) & 0x7fff_ffff
}

fn operand(op: Operand) -> u32 {
    match op {
        Operand::Immediate(_) => 0,
        Operand::Shifted { reg, .. } | Operand::Extended { reg, .. } => gpr(reg),
    }
}

impl IrNode {
    pub fn decode(pc: u64, word: u32) -> Self {
        let insn = decode(word);
        let access = insn.ok().and_then(|op| Access::decode(op, pc));
        let extended = insn.ok().and_then(|op| Extended::decode(op, word));
        let mut node = Self {
            pc,
            word,
            insn,
            access,
            extended,
            redirect: None,
            uses: 0,
            defs: 0,
            reads_nzcv: false,
            writes_nzcv: false,
            is_barrier_or_call: true,
            group: None,
        };
        if let Some(a) = access.or_else(|| extended.map(|e| e.access)) {
            node.is_barrier_or_call = extended.is_some() || a.transfer.vector;
            node.transfer(a);
        } else if let Ok(op) = insn {
            node.effects(op);
        }
        node
    }

    fn transfer(&mut self, a: Access) {
        let t = a.transfer;
        if a.literal.is_none() {
            self.uses = (1 << t.rn) | operand(t.offset);
            if matches!(t.index, Index::Pre | Index::Post) {
                self.defs = 1 << t.rn;
            }
        }
        if !t.vector {
            let data = gpr(t.rt) | t.second.map_or(0, gpr);
            if t.load {
                self.defs |= data;
            } else {
                self.uses |= data;
            }
        }
    }

    fn integer(&mut self, op: IntegerOp, rd: u8, rn: u8) {
        use IntegerOp::*;
        self.is_barrier_or_call = false;
        self.defs = gpr(rd);
        self.uses = match op {
            Address { .. } | Move { keep: 0, .. } => 0,
            Move { .. } => gpr(rd),
            Add { flags, rhs, .. } => {
                self.writes_nzcv = flags;
                if matches!(rhs, Operand::Shifted { .. }) {
                    gpr(rn) | operand(rhs)
                } else {
                    if !flags {
                        self.defs = 1 << rd;
                    }
                    (1 << rn) | operand(rhs)
                }
            }
            Logical { opc, rhs, .. } => {
                self.writes_nzcv = opc == 3;
                if opc != 3 && matches!(rhs, Operand::Immediate(_)) {
                    self.defs = 1 << rd;
                }
                gpr(rn) | operand(rhs)
            }
            Bitfield { opc, .. } => gpr(rn) | if opc == 1 { gpr(rd) } else { 0 },
            Multiply { rm, ra, .. } => gpr(rn) | gpr(rm) | gpr(ra),
            Select { rm, .. } => {
                self.reads_nzcv = true;
                gpr(rn) | gpr(rm)
            }
        };
    }

    fn effects(&mut self, op: Instruction) {
        use Instruction as I;
        match op {
            I::Nop => self.is_barrier_or_call = false,
            I::Integer { op, rd, rn, .. } => self.integer(op, rd, rn),
            I::IntExt(i) => {
                use ExtOp::*;
                self.is_barrier_or_call = matches!(i.op, Crc { .. });
                self.defs = gpr(i.rd);
                self.uses = gpr(i.rn) | gpr(i.rm);
                match i.op {
                    Count { .. } | Reverse(_) => self.uses = gpr(i.rn),
                    Compare { imm, .. } => {
                        self.defs = 0;
                        if imm {
                            self.uses = gpr(i.rn);
                        }
                        self.reads_nzcv = true;
                        self.writes_nzcv = true;
                    }
                    Carry { flags, .. } => {
                        self.reads_nzcv = true;
                        self.writes_nzcv = flags;
                    }
                    Long { ra, .. } => self.uses |= gpr(ra),
                    _ => {}
                }
            }
            I::Branch { kind, .. } => match kind {
                Branch::Condition(_) => self.reads_nzcv = true,
                Branch::Test { rt, .. } => self.uses = gpr(rt),
                Branch::Direct { link } => self.defs = u32::from(link) << 30,
                Branch::Register { rn, link } => {
                    self.uses = gpr(rn);
                    self.defs = u32::from(link) << 30;
                }
            },
            I::Pauth { op, rd, rn } => {
                self.uses = gpr(rd) | if op < 8 { 1 << rn } else { 0 };
                self.defs = gpr(rd);
            }
            I::MemExt(MemExt::Structure { rn, post, .. }) => {
                self.uses = (1 << rn) | post.map_or(0, gpr);
                if post.is_some() {
                    self.defs = 1 << rn;
                }
            }
            I::MemExt(MemExt::IsaExt(ext)) => match ext {
                IsaExt::PauthBranch {
                    rn, modifier, link, ..
                } => {
                    self.uses = gpr(rn) | modifier.map_or(0, |r| 1 << r);
                    self.defs = u32::from(link) << 30;
                }
                IsaExt::Pacga { rd, rn, rm } => {
                    self.uses = gpr(rn) | (1 << rm);
                    self.defs = gpr(rd);
                }
                IsaExt::AtomicExtrema { rs, rn, rt, .. } => {
                    self.uses = (1 << rn) | gpr(rs);
                    self.defs = gpr(rt);
                }
                IsaExt::FloatCondCompare { .. } => {
                    self.reads_nzcv = true;
                    self.writes_nzcv = true;
                }
                _ => {}
            },
            I::Float(i) => match i.op {
                FloatOp::FromGpr => self.uses = gpr(i.rn),
                FloatOp::ToGpr => self.defs = gpr(i.rd),
                FloatOp::FromInt { .. } if i.lanes == 1 => self.uses = gpr(i.rn),
                FloatOp::ToInt { .. } if i.lanes == 1 => self.defs = gpr(i.rd),
                FloatOp::Select(_) => self.reads_nzcv = true,
                FloatOp::Compare { .. } => self.writes_nzcv = true,
                _ => {}
            },
            I::Vector { op, rd, rn, .. } => match op {
                VectorOp::Dup { .. } | VectorOp::Ins { .. } => self.uses = gpr(rn),
                VectorOp::Umov { .. } | VectorOp::Smov { .. } => self.defs = gpr(rd),
                _ => {}
            },
            I::Exclusive(t) => {
                self.uses = 1 << t.rn;
                if t.load {
                    self.defs = gpr(t.rt);
                } else {
                    self.uses |= gpr(t.rt);
                    self.defs = gpr(t.rs);
                }
            }
            I::Atomic(t) => {
                self.uses = (1 << t.rn) | gpr(t.rs);
                if t.op == AtomicOp::Cas {
                    self.uses |= gpr(t.rt);
                    self.defs = gpr(t.rs);
                } else {
                    self.defs = gpr(t.rt);
                }
            }
            I::AtomicPair(t) => {
                self.uses = 1 << t.rn;
                let data = gpr(t.rt) | gpr(t.rt2);
                match t.kind {
                    PairKind::Load => self.defs = data,
                    PairKind::Store => {
                        self.uses |= data;
                        self.defs = gpr(t.rs);
                    }
                    PairKind::Cas => {
                        self.defs = gpr(t.rs) | gpr(t.rs + 1);
                        self.uses |= self.defs | data;
                    }
                }
            }
            I::Hvc(0) => {
                self.uses = gpr(0) | gpr(1) | gpr(2);
                self.defs = gpr(0) | gpr(2) | gpr(3);
            }
            I::System { read, register, rt } => {
                if read {
                    self.defs = gpr(rt);
                } else {
                    self.uses = gpr(rt);
                }
                if register == 0xda10 {
                    self.reads_nzcv = read;
                    self.writes_nzcv = !read;
                }
            }
            I::CacheZero { rt }
            | I::AtTranslate { rt, .. }
            | I::Dc { rt, .. }
            | I::Tlbi { rt, .. }
            | I::Ic { rt, .. } => self.uses = gpr(rt),
            _ => {}
        }
    }

    pub fn kills_flags(&self, dead_after: bool) -> bool {
        !self.reads_nzcv
            && (!self.is_barrier_or_call || self.redirect.is_some())
            && self.access.is_none()
            && (self.writes_nzcv || dead_after)
    }
}

pub(super) struct Span {
    pub first: usize,
    pub adjacent: bool,
    pub last: usize,
    pub min: i32,
    pub end: i32,
    pub align: u8,
    pub permission: u32,
}

impl Span {
    fn try_extend(&mut self, i: usize, a: Access, off: i32, end: i32) -> bool {
        let adjacent = self.adjacent && i == self.last + 1;
        let limit = if adjacent {
            4096
        } else if a.transfer.rn == 31 {
            512
        } else {
            256
        };
        let (min, end) = (self.min.min(off), self.end.max(end));
        if self.permission != a.permission() || end - min > limit {
            return false;
        }
        self.adjacent = adjacent;
        self.last = i;
        self.min = min;
        self.end = end;
        self.align = self.align.max(a.transfer.bytes);
        true
    }
}

#[derive(Default)]
pub(super) struct Ir {
    pub nodes: Vec<IrNode>,
    pub next_use: Vec<Horizon>,
    pub nzcv_dead_after: u64,
    pub dynamic_gprs: usize,
    pub spans: Vec<Span>,
}

impl Ir {
    pub fn build(&mut self, pc: u64, words: &[u32], page: Option<&[u32]>, guard: StoreGuard) {
        self.nodes.clear();
        self.spans.clear();
        let (touched_gprs, fixed_mem_count) =
            super::inline_block::flatten(&mut self.nodes, pc, words, page);
        self.dynamic_gprs = touched_gprs.count_ones() as usize;
        if fixed_mem_count >= 2 {
            self.spans.reserve(64);
            self.group(guard);
        }
        self.analyze();
    }

    // Variable translations expose every instruction boundary to a budget exit.
    pub fn optimize_fixed_path(&mut self, variable: bool) {
        if !variable {
            self.sink_compare();
            self.fold_moves();
        }
    }

    // Place a flag-only comparison beside its consumer. No guard, observer
    // or write to an operand may intervene. Keep the terminating branch
    // and memory group indices fixed, and preserve the PC of each operation.
    fn sink_compare(&mut self) {
        let Some((tail, body)) = self.nodes.split_last_mut() else {
            return;
        };
        if !matches!(
            tail.insn,
            Ok(Instruction::Branch {
                kind: Branch::Condition(_),
                ..
            })
        ) {
            return;
        }
        let mut changed = 0;
        for i in (0..body.len()).rev() {
            let n = &body[i];
            if !matches!(n.insn, Ok(Instruction::Integer { .. })) || n.reads_nzcv {
                break;
            }
            if n.writes_nzcv {
                if n.defs == 0 && n.uses & changed == 0 && i + 1 < body.len() {
                    body[i..].rotate_left(1);
                    self.analyze();
                }
                break;
            }
            changed |= n.defs;
        }
    }

    // A contiguous run of integer instructions cannot bail out. Fold MOVK
    // only while the earlier constant has not been observed. Keep every
    // PC and retirement count, including the elided materializations.
    fn fold_moves(&mut self) {
        let mut constants = [(0usize, 0u64); 31];
        let mut live = 0u32;
        for i in 0..self.nodes.len() {
            let n = &self.nodes[i];
            let Ok(Instruction::Integer { op, rd, width, rn }) = n.insn else {
                live = 0;
                continue;
            };
            let IntegerOp::Move { bits, keep } = op else {
                live &= !(n.uses | n.defs);
                continue;
            };
            if rd == 31 {
                continue;
            }
            let entry = &mut constants[rd as usize];
            let value = if live & (1 << rd) != 0 {
                let (last, old) = *entry;
                let value = ((old & keep) | bits) & fyrun_arm64::native::ones(width);
                self.nodes[last].insn = Ok(Instruction::Nop);
                self.nodes[last].defs = 0;
                self.nodes[i].uses = 0;
                self.nodes[i].insn = Ok(Instruction::Integer {
                    op: IntegerOp::Move {
                        bits: value,
                        keep: 0,
                    },
                    rd,
                    width,
                    rn,
                });
                value
            } else if keep == 0 {
                bits & fyrun_arm64::native::ones(width)
            } else {
                continue;
            };
            *entry = (i, value);
            live |= 1 << rd;
        }
    }

    pub fn flags_dead(&self, index: usize) -> bool {
        self.nzcv_dead_after & (1 << index) != 0
    }

    fn analyze(&mut self) {
        self.nzcv_dead_after = 0;
        let mut dead = false;
        for (i, n) in self.nodes.iter().enumerate().rev() {
            self.nzcv_dead_after |= u64::from(dead) << i;
            dead = n.kills_flags(dead);
        }
        self.next_use.clear();
        if self.dynamic_gprs <= super::regalloc::STABLE {
            return;
        }
        // Side exits observe all registers via their unfiltered spill maps.
        let mut next = [u16::MAX; 31];
        self.next_use.reserve(64);
        self.next_use.resize(self.nodes.len(), next);
        for (i, n) in self.nodes.iter().enumerate().rev() {
            self.next_use[i] = next;
            // X0 is permanent. Later grouped transfers reuse the resolved
            // host address, but a store can still read Rn as its data.
            let mut uses = n.uses;
            if let Some(id) = n.group
                && self.spans[id].first != i
                && let Some(a) = n.access
            {
                let t = a.transfer;
                if t.load || (t.rt != t.rn && t.second != Some(t.rn)) {
                    uses &= !(1 << t.rn);
                }
            }
            let mut changed = (uses | n.defs) & 0x7fff_fffe;
            while changed != 0 {
                let r = changed.trailing_zeros();
                next[r as usize] = if uses & (1 << r) != 0 {
                    i as u16
                } else {
                    u16::MAX
                };
                changed &= changed - 1;
            }
        }
    }

    fn group(&mut self, guard: StoreGuard) {
        let mut open: [Option<usize>; 32] = [None; 32];
        let spans = &mut self.spans;
        for (i, n) in self.nodes.iter_mut().enumerate() {
            if n.is_barrier_or_call {
                open.fill(None);
                continue;
            }
            if let Some(a) = n.access
                && let Some(off) = a.fixed()
                && (a.transfer.load || guard != StoreGuard::Smp)
            {
                let t = a.transfer;
                let end = off + i32::from(t.bytes) * if t.second.is_some() { 2 } else { 1 };
                let current = &mut open[t.rn as usize];
                let id = match *current {
                    Some(id) if spans[id].try_extend(i, a, off, end) => id,
                    _ => {
                        spans.push(Span {
                            first: i,
                            adjacent: true,
                            last: i,
                            min: off,
                            end,
                            align: t.bytes,
                            permission: a.permission(),
                        });
                        spans.len() - 1
                    }
                };
                *current = Some(id);
                n.group = Some(id);
            }
            let mut defs = n.defs;
            while defs != 0 {
                open[defs.trailing_zeros() as usize] = None;
                defs &= defs - 1;
            }
        }
    }
}

#[cfg(test)]
mod tests;

#[test]
fn pressure_boundary_preserves_all_flag_bits() {
    let mut ir = Ir::default();
    let mut words = [0xf100_0400; 64]; // SUBS X0,X0,#1
    for (i, word) in words[..5].iter_mut().enumerate() {
        *word = 0xf100_07e1 + i as u32; // SUBS X1..X5,SP,#1
    }
    for extra in [0, 6, 0] {
        words[5] = 0xf100_0400 | extra;
        ir.build(0, &words, None, StoreGuard::Up);
        assert_eq!(ir.nzcv_dead_after, u64::MAX >> 1);
        if extra == 0 {
            assert!(ir.next_use.is_empty());
        } else {
            assert_eq!(ir.next_use.len(), ir.nodes.len());
        }
    }
}

#[test]
fn fixed_path_folds_unobserved_constants_and_sinks_only_independent_compares() {
    let mut ir = Ir::default();
    // MOVN X8,#0; ADD X3,X1,#1; MOVK W8,#2; CMP X1,#1; ADD X2,X3,#1; B.NE
    let words = [
        0x9280_0008,
        0x9100_0423,
        0x7280_0048,
        0xf100_043f,
        0x9100_0462,
        0x5400_0041,
    ];
    ir.build(0, &words, None, StoreGuard::Up);
    ir.optimize_fixed_path(true);
    assert_eq!(ir.nodes[0].insn, decode(words[0]));
    assert_eq!(ir.nodes[3].pc, 12);
    ir.optimize_fixed_path(false);
    assert!(matches!(ir.nodes[0].insn, Ok(Instruction::Nop)));
    assert!(matches!(
        ir.nodes[2].insn,
        Ok(Instruction::Integer {
            op: IntegerOp::Move {
                bits: 0xffff_0002,
                keep: 0
            },
            ..
        })
    ));
    assert_eq!(ir.nodes[4].pc, 12);
    for observer in [0x9100_0501, 0xf940_0023, 0x9a88_0101] {
        // A use of X8 or a fault boundary prevents folding. Each case
        // also overwrites X1, may exit or reads flags after the CMP.
        let mut guarded = words;
        guarded[1] = observer;
        guarded[4] = observer;
        ir.build(0, &guarded, None, StoreGuard::Up);
        ir.optimize_fixed_path(false);
        assert_eq!(ir.nodes[0].insn, decode(words[0]));
        assert_eq!(ir.nodes[3].pc, 12);
    }
}
