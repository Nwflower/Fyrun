//! VMApple HVC #0. Guest ABI and model limits in arm64-xnu-26b131-boot-p0-v1.
use crate::PauthKeys;
use crate::gic::snapshot::{Reader, Writer};
use crate::platform::psci::{
    RET_INVALID_PARAMS, RET_NOT_SUPPORTED, VMAPPLE_CPU_INITIALIZE, VMAPPLE_PAC_SET_B_KEYS,
};
use fyrun_core::sha256::digest;
use fyrun_types::VmmError;

const GET_DEFAULT_KEYS: u64 = 0xc100_0001;
const SET_EL0_DIVERSIFIER: u64 = 0xc100_0004;
const SET_EL0_DIVERSIFIER_AT_EL1: u64 = 0xc100_0005;

const MEMO_SLOTS: usize = 64;
const MEMO_KIND_A: u8 = 1;
const MEMO_KIND_B: u8 = 2;

#[derive(Clone, Copy)]
struct Diversifiers {
    rop: u64,
    el0_jop: u64,
    el1_jop: u64,
}

#[derive(Clone, Copy, Default)]
struct MemoEntry {
    kind: u8,
    id: u64,
    k0: u128,
    k1: u128,
}

pub(in crate::platform) struct PacState {
    ecid: u64,
    defaults: Diversifiers,
    cpus: Vec<Diversifiers>,
    memo: [MemoEntry; MEMO_SLOTS],
}

// Functional, deterministic model. ECID is public and is not a secret key.
fn derive(ecid: u64, purpose: &[u8], id: u64) -> u128 {
    const PREFIX: &[u8; 16] = b"FyRun/PAC/v1/\0\0\0";
    let plen = purpose.len();
    debug_assert!(plen <= 8);
    let mut buf = [0u8; 40];
    buf[..16].copy_from_slice(PREFIX);
    buf[16..16 + plen].copy_from_slice(purpose);
    buf[16 + plen..24 + plen].copy_from_slice(&ecid.to_le_bytes());
    buf[24 + plen..32 + plen].copy_from_slice(&id.to_le_bytes());
    let hash = digest(&buf[..32 + plen]);
    u128::from_le_bytes(hash.as_chunks::<16>().0[0]).max(1)
}

impl PacState {
    pub(in crate::platform) fn new(ecid: u64, count: usize) -> Self {
        let jop = (derive(ecid, b"JOP", 0) as u64).max(1);
        let defaults = Diversifiers {
            rop: (derive(ecid, b"ROP", 0) as u64).max(1),
            el0_jop: jop,
            el1_jop: jop,
        };
        Self {
            ecid,
            defaults,
            cpus: vec![defaults; count],
            memo: [MemoEntry::default(); MEMO_SLOTS],
        }
    }

    pub(in crate::platform) fn reset(&mut self) {
        self.cpus.fill(self.defaults);
        self.memo.fill(MemoEntry::default());
    }

    fn derive_pair(&mut self, kind: u8, id: u64) -> (u128, u128) {
        let hash = id ^ (id >> 17) ^ (id >> 33) ^ u64::from(kind).wrapping_mul(0x9e37_79b9);
        let slot = &mut self.memo[hash as usize & (MEMO_SLOTS - 1)];
        if slot.kind == kind && slot.id == id {
            return (slot.k0, slot.k1);
        }
        let (p0, p1): (&[u8], &[u8]) = if kind == MEMO_KIND_A {
            (b"APIA", b"APDA")
        } else {
            (b"APIB", b"APDB")
        };
        let pair = (derive(self.ecid, p0, id), derive(self.ecid, p1, id));
        *slot = MemoEntry {
            kind,
            id,
            k0: pair.0,
            k1: pair.1,
        };
        pair
    }

    pub(in crate::platform) fn handle(
        &mut self,
        vcpu: u16,
        x: &mut [u64; 31],
        keys: &mut PauthKeys,
    ) {
        let idx = usize::from(vcpu);
        if idx >= self.cpus.len() {
            x[0] = RET_INVALID_PARAMS;
            return;
        }
        match x[0] {
            VMAPPLE_CPU_INITIALIZE => {
                self.cpus[idx] = self.defaults;
                let (jop, rop) = (self.defaults.el1_jop, self.defaults.rop);
                (keys.ia, keys.da) = self.derive_pair(MEMO_KIND_A, jop);
                (keys.ib, keys.db) = self.derive_pair(MEMO_KIND_B, rop);
                keys.ga = derive(self.ecid, b"APGA", 0);
            }
            GET_DEFAULT_KEYS => {
                x[2] = self.defaults.rop;
                x[3] = self.defaults.el0_jop;
            }
            VMAPPLE_PAC_SET_B_KEYS => {
                let rop = x[1];
                self.cpus[idx].rop = rop;
                (keys.ib, keys.db) = self.derive_pair(MEMO_KIND_B, rop);
            }
            SET_EL0_DIVERSIFIER => self.cpus[idx].el0_jop = x[1],
            SET_EL0_DIVERSIFIER_AT_EL1 => {
                // Both apply and restore supply the target ID explicitly in X2.
                if x[1] > 1 {
                    x[0] = RET_INVALID_PARAMS;
                    return;
                }
                let jop = x[2];
                self.cpus[idx].el1_jop = jop;
                (keys.ia, keys.da) = self.derive_pair(MEMO_KIND_A, jop);
            }
            _ => {
                x[0] = RET_NOT_SUPPORTED;
                return;
            }
        }
        x[0] = 0;
    }

    pub(in crate::platform) fn save(&self, w: &mut Writer) {
        w.u64(self.ecid);
        for cpu in &self.cpus {
            w.u64(cpu.rop);
            w.u64(cpu.el0_jop);
            w.u64(cpu.el1_jop);
        }
    }

    pub(in crate::platform) fn load(r: &mut Reader<'_>, count: usize) -> Result<Self, VmmError> {
        let mut state = Self::new(r.u64()?, count);
        for cpu in &mut state.cpus {
            cpu.rop = r.u64()?;
            cpu.el0_jop = r.u64()?;
            cpu.el1_jop = r.u64()?;
        }
        Ok(state)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stack_derive_and_memo_match_reference_sha256() {
        let ecid = 0x1234_5678_9abc_def0u64;
        for purpose in [
            b"APIA".as_slice(),
            b"APDA",
            b"APIB",
            b"APDB",
            b"APGA",
            b"JOP",
            b"ROP",
        ] {
            for id in [0u64, 1, 0xdead_beef, u64::MAX] {
                let hash = digest(
                    &[
                        b"FyRun/PAC/v1/\0\0\0".as_slice(),
                        purpose,
                        &ecid.to_le_bytes(),
                        &id.to_le_bytes(),
                    ]
                    .concat(),
                );
                let expected = u128::from_le_bytes(hash.as_chunks::<16>().0[0]).max(1);
                assert_eq!(derive(ecid, purpose, id), expected);
            }
        }
        let mut state = PacState::new(ecid, 2);
        let (mut k1, mut k2) = (PauthKeys::default(), PauthKeys::default());
        let mut x = [0u64; 31];
        x[0] = VMAPPLE_PAC_SET_B_KEYS;
        x[1] = 0x4242;
        state.handle(0, &mut x, &mut k1);
        assert_eq!(x[0], 0);
        // Second lookup hits memo and must return bit-exact keys; reset clears memo cleanly.
        x[0] = VMAPPLE_PAC_SET_B_KEYS;
        state.handle(1, &mut x, &mut k2);
        assert_eq!((k1.ib, k1.db), (k2.ib, k2.db));
        state.reset();
        let mut k3 = PauthKeys::default();
        x[0] = VMAPPLE_PAC_SET_B_KEYS;
        state.handle(0, &mut x, &mut k3);
        assert_eq!((k1.ib, k1.db), (k3.ib, k3.db));
    }
}
