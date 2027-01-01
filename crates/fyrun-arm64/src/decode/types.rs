use super::{
    AtomicInsn, CryptoOp, ExclusiveInsn, FloatInsn, IntExt, MemExt, Pair, VectorExtOp, VectorOp,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DecodeFault {
    Undefined,
    Unimplemented,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Operand {
    Immediate(u64),
    Shifted { reg: u8, shift: u8, amount: u8 },
    Extended { reg: u8, option: u8, amount: u8 },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IntegerOp {
    Move {
        bits: u64,
        keep: u64,
    },
    Add {
        subtract: bool,
        flags: bool,
        rhs: Operand,
    },
    Logical {
        opc: u8,
        invert: bool,
        rhs: Operand,
    },
    Bitfield {
        opc: u8,
        rotate: u8,
        end: u8,
    },
    Multiply {
        subtract: bool,
        rm: u8,
        ra: u8,
    },
    Select {
        rm: u8,
        cond: u8,
        op: u8,
    },
    Address {
        page: bool,
        offset: u64,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Branch {
    Direct { link: bool },
    Register { link: bool, rn: u8 },
    Condition(u8),
    Test { rt: u8, mask: u64, nonzero: bool },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Index {
    Offset,
    Unprivileged,
    Pre,
    Post,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Transfer {
    pub rt: u8,
    pub rn: u8,
    pub second: Option<u8>,
    pub bytes: u8,
    pub load: bool,
    pub signed: bool,
    pub vector: bool,
    pub offset: Operand,
    pub index: Index,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Invalidate {
    All,
    Va,
    Asid,
    AllAsidsVa,
    VaRange,
    AllAsidsVaRange,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IcKind {
    All,
    Va,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IsaExt {
    Pacga {
        rd: u8,
        rn: u8,
        rm: u8,
    },
    PauthBranch {
        rn: u8,
        modifier: Option<u8>,
        link: bool,
        key_b: bool,
    },
    EretAuth {
        key_b: bool,
    },
    PauthLoad {
        rt: u8,
        rn: u8,
        offset: u64,
        writeback: bool,
        key_b: bool,
    },
    AtomicExtrema {
        rs: u8,
        rt: u8,
        rn: u8,
        bytes: u8,
        signed: bool,
        min: bool,
        acquire: bool,
        release: bool,
    },
    RcpcMem {
        transfer: Transfer,
        narrow: bool,
    },
    FloatCondCompare {
        cmp: FloatInsn,
        cond: u8,
        nzcv: u8,
    },
    SetPan(bool),
    SetUao(bool),
    SetDit(bool),
    SetSsbs(bool),
    DcSetWay,
    VectorExt {
        op: VectorExtOp,
        rd: u8,
        rn: u8,
        rm: u8,
    },
}

impl From<IsaExt> for Instruction {
    fn from(op: IsaExt) -> Self {
        Self::MemExt(MemExt::IsaExt(op))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Instruction {
    Integer {
        op: IntegerOp,
        rd: u8,
        rn: u8,
        width: u8,
    },
    Branch {
        kind: Branch,
        offset: u64,
    },
    Vector {
        op: VectorOp,
        rd: u8,
        rn: u8,
        rm: u8,
    },
    IntExt(IntExt),
    Float(FloatInsn),
    Crypto {
        op: CryptoOp,
        rd: u8,
        rn: u8,
        rm: u8,
    },
    MemExt(MemExt),
    AtomicPair(Pair),
    CacheZero {
        rt: u8,
    },
    AtTranslate {
        op: u8,
        rt: u8,
    },
    Memory(Transfer),
    /// Single-register exclusive/ordered family. Encoding bit 23 (o2)
    /// selects the non-exclusive LDAR/STLR forms.
    Exclusive(ExclusiveInsn),
    Atomic(AtomicInsn),
    Clrex,
    System {
        read: bool,
        register: u16,
        rt: u8,
    },
    Tlbi {
        kind: Invalidate,
        rt: u8,
        shareable: bool,
    },
    Ic {
        kind: IcKind,
        rt: u8,
        shareable: bool,
    },
    Dc {
        rt: u8,
        invalidate_only: bool,
    },
    SelectSp(bool),
    Daif {
        set: bool,
        mask: u8,
    },
    Pauth {
        op: u8,
        rd: u8,
        rn: u8,
    },
    Nop,
    Barrier,
    Wfi,
    Eret,
    Svc(u16),
    Hvc(u16),
    Smc(u16),
}
