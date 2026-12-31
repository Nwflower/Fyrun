//! CPU-visible system registers and interrupt affinities shared with machine models.
pub const CNTFRQ_EL0: u16 = 0xDF00;
pub const CNTPCT_EL0: u16 = 0xDF01;
pub const CNTP_TVAL_EL0: u16 = 0xDF10;
pub const CNTP_CTL_EL0: u16 = 0xDF11;
pub const CNTP_CVAL_EL0: u16 = 0xDF12;
pub const CNTV_TVAL_EL0: u16 = 0xDF18;
pub const CNTV_CTL_EL0: u16 = 0xDF19;
pub const CNTV_CVAL_EL0: u16 = 0xDF1A;

pub const ISR_EL1: u16 = 0xC608;
pub const ICC_HPPIR0_EL1: u16 = 0xC642;
pub const NUM_INTID: u32 = 1020;

/// Canonical MPIDR/affinity assigned to vCPU `vcpu`: Aff0 in 0..15, Aff1 = vcpu / 16.
pub fn vcpu_mpidr(vcpu: usize) -> u64 {
    (((vcpu / 16) as u64) << 8) | ((vcpu % 16) as u64)
}

pub fn mpidr_to_vcpu(mpidr: u64) -> Option<usize> {
    if mpidr & !0xffff != 0 {
        return None;
    }
    let aff0 = (mpidr & 0xff) as usize;
    if aff0 > 15 {
        return None;
    }
    Some((((mpidr >> 8) & 0xff) as usize) * 16 + aff0)
}
