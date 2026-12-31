//! E004 reuses the E002 loops and E003 MMU Images verbatim.
use super::mmu_payloads::{MmuWorkload, build_tier2_mmu_payload, emit_hex_sum};
use super::payloads::{A64Asm, Arm64WorkloadKind as E2, PayloadScale, build_payload};
use serde::{Deserialize, Serialize};
use vmm_contracts::{PauthPolicy, VmmError};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Tier2Workload {
    ColdExit,
    IntAlu,
    BranchIndirect,
    MemStrided4K,
    MemStrided16K,
    NeonSimd,
    PauthStress,
    MmuTlbWalk4K,
    MmuTlbWalk16K,
    XnuMixedTrace,
    NeonAdvSimd,
}
pub(super) struct Image {
    pub kind: Tier2Workload,
    pub policy: PauthPolicy,
    pub bytes: Vec<u8>,
    pub insns: u64,
    pub marker: String,
}
impl Tier2Workload {
    pub const ALL: [Self; 11] = [
        Self::ColdExit,
        Self::IntAlu,
        Self::BranchIndirect,
        Self::MemStrided4K,
        Self::MemStrided16K,
        Self::NeonSimd,
        Self::PauthStress,
        Self::MmuTlbWalk4K,
        Self::MmuTlbWalk16K,
        Self::XnuMixedTrace,
        Self::NeonAdvSimd,
    ];

    pub(super) fn image(self, policy: PauthPolicy, n: u32) -> Result<Image, VmmError> {
        use Tier2Workload::*;
        if n == 0
            || !matches!(
                policy,
                PauthPolicy::FullQarma5 | PauthPolicy::ImpdefFast | PauthPolicy::NullCompat
            )
        {
            return Err(VmmError::InvalidConfig(
                "invalid E004 policy or loop count".into(),
            ));
        }
        let count = u64::from(n);
        let e2 = match self {
            ColdExit => E2::ColdExit,
            IntAlu => E2::AluBranch,
            MemStrided4K => E2::MemTlbWalk4k,
            MemStrided16K => E2::MemTlbWalk16k,
            NeonSimd => E2::NeonSimd,
            PauthStress => E2::PauthLoop,
            BranchIndirect | NeonAdvSimd => return Ok(custom(self, policy, count)),
            other => {
                let kind = match other {
                    MmuTlbWalk4K => MmuWorkload::MmuTlbWalk4K,
                    MmuTlbWalk16K => MmuWorkload::MmuTlbWalk16K,
                    _ => MmuWorkload::XnuMixedTrace,
                };
                let p = build_tier2_mmu_payload(kind, policy, n)?;
                return Ok(Image {
                    kind: self,
                    policy,
                    bytes: p.bytes,
                    insns: p.guest_insns,
                    marker: p.expected_uart,
                });
            }
        };
        let p = build_payload(
            e2,
            PayloadScale {
                alu_iters: count,
                neon_iters: count,
                mem_walk_outer_iters: count,
                pauth_iters: count,
            },
        );
        let mut bytes = p.bytes;
        let marker = e2.uart_line(policy == PauthPolicy::NullCompat);
        if e2 != E2::ColdExit {
            // Replace only SYSTEM_OFF + hang with a guest-computed X8 checksum and SYSTEM_OFF.
            // All Images remain within their original 4 KiB header allocation.
            let mut a = A64Asm::new();
            match e2 {
                E2::AluBranch => {
                    a.eor_x(8, 3, 4);
                    a.eor_x(8, 8, 5);
                    a.eor_x(8, 8, 6);
                }
                E2::MemTlbWalk4k | E2::MemTlbWalk16k => {
                    a.movz_x(8, 0, 0);
                    a.movz_x(13, 256, 0);
                    let start = a.pc();
                    a.ldr_x(14, 10);
                    a.add_x(8, 8, 14);
                    a.add_x(10, 10, 15);
                    a.subs_imm_x(13, 13, 1);
                    a.b_cond(1, start as i32 - a.pc() as i32);
                }
                E2::NeonSimd => a.orr_x(8, 31, 7),
                _ => a.orr_x(8, 31, 30),
            }
            finish(&mut a);
            bytes.truncate(bytes.len() - 16);
            bytes.extend_from_slice(&a.into_linux_image()[64..]);
        }
        Ok(Image {
            kind: self,
            policy,
            bytes,
            insns: p.guest_insns,
            marker,
        })
    }
}

fn finish(a: &mut A64Asm) {
    emit_hex_sum(a);
    a.emit_uart_str("\n");
    a.emit_psci_system_off();
}

fn custom(kind: Tier2Workload, policy: PauthPolicy, n: u64) -> Image {
    let mut a = A64Asm::new();
    a.emit_uart_init();
    a.load_u64(2, n);
    let start;
    if kind == Tier2Workload::BranchIndirect {
        a.movz_x(8, 0, 0);
        a.emit(0x1000_006c); // adr x12, .+12
        start = a.pc();
        a.emit(0xd61f_0180); // br x12
        a.b_rel(0); // fallthrough is a failure
        a.add_imm_x(8, 8, 3);
    } else {
        a.load_u64(0, 3 << 20);
        a.emit(0xd518_1040); // msr cpacr_el1, x0
        a.emit(0xd503_3fdf);
        a.movz_x(3, 127, 0);
        a.movz_x(4, 1, 0);
        a.emit(0x4e01_0c60); // dup v0.16b,w3
        a.emit(0x4e01_0c81); // dup v1.16b,w4
        start = a.pc();
        a.emit(0x4e21_8402); // add v2.16b,v0.16b,v1.16b
        a.emit(0x4e21_3403); // cmgt v3.16b,v0.16b,v1.16b
        a.emit(0x4e21_6c04); // smin v4.16b,v0.16b,v1.16b
        a.emit(0x6e21_6405); // umax v5.16b,v0.16b,v1.16b
        a.emit(0x4e21_0c06); // sqadd v6.16b,v0.16b,v1.16b
        a.emit(0x4e01_0047); // tbl v7.16b,{v2.16b},v1.16b
        a.emit(0x4e11_2ce8); // smov x8,v7.b[8]
    }
    a.subs_imm_x(2, 2, 1);
    a.b_cond(1, start as i32 - a.pc() as i32);
    let insns = n * (a.pc() - start - usize::from(kind == Tier2Workload::BranchIndirect)) as u64;
    if kind == Tier2Workload::NeonAdvSimd {
        a.emit(0xd53b_4429); // mrs x9,fpsr
        a.eor_x(8, 8, 9);
    }
    let marker = format!("{kind:?}:");
    a.emit_uart_str(&marker);
    finish(&mut a);
    Image {
        kind,
        policy,
        bytes: a.into_linux_image(),
        insns,
        marker,
    }
}
