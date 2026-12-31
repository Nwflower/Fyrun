//! Legacy XMM crypto instructions. Feature selection belongs to lowering.
use super::sse::Xmm;
use super::x64::Encoder;

#[derive(Clone, Copy)]
#[repr(u8)]
pub(in crate::jit) enum Crypto38 {
    Aesimc = 0xdb,
    Aesenc = 0xdc,
    Aesenclast = 0xdd,
    #[cfg(test)]
    Aesdec = 0xde,
    Aesdeclast = 0xdf,
    Sha256rnds2 = 0xcb,
    Sha256msg1 = 0xcc,
    Sha256msg2 = 0xcd,
}

impl Encoder {
    pub(in crate::jit) fn crypto38(&mut self, op: Crypto38, dst: Xmm, src: Xmm) {
        use Crypto38::*;
        let prefix = match op {
            Sha256rnds2 | Sha256msg1 | Sha256msg2 => 0,
            Aesimc | Aesenc | Aesenclast | Aesdeclast => 0x66,
            #[cfg(test)]
            Aesdec => 0x66,
        };
        self.simd_rr(prefix, false, &[0x0f, 0x38, op as u8], dst as u8, src as u8);
    }

    pub(in crate::jit) fn pclmulqdq(&mut self, dst: Xmm, src: Xmm, imm: u8) {
        self.simd_rr(0x66, false, &[0x0f, 0x3a, 0x44], dst as u8, src as u8);
        self.bytes.push(imm);
    }

    pub(in crate::jit) fn palignr(&mut self, dst: Xmm, src: Xmm, imm: u8) {
        self.simd_rr(0x66, false, &[0x0f, 0x3a, 0x0f], dst as u8, src as u8);
        self.bytes.push(imm);
    }
}

#[cfg(test)]
mod tests {
    use super::{Crypto38::*, Encoder};
    use crate::jit::{compile::compile, emit_sse::Xmm::*, probe::Simd, tlb::Layout};
    use vmm_contracts::HostSimdCap;

    #[test]
    fn llvm_mc_register_encodings() {
        for (d, s, rex, m) in [
            (X0, X1, None, 0xc1),
            (X15, X8, Some(0x45), 0xf8),
            (X8, X1, Some(0x44), 0xc1),
            (X1, X15, Some(0x41), 0xcf),
        ] {
            let mut e = Encoder::default();
            let expected = |prefix: bool, tail: &[u8]| {
                prefix
                    .then_some(0x66)
                    .into_iter()
                    .chain(rex)
                    .chain(tail.iter().copied())
                    .collect::<Vec<_>>()
            };
            for (op, byte) in [
                (Aesimc, 0xdb),
                (Aesenc, 0xdc),
                (Aesenclast, 0xdd),
                (Aesdec, 0xde),
                (Aesdeclast, 0xdf),
                (Sha256rnds2, 0xcb),
                (Sha256msg1, 0xcc),
                (Sha256msg2, 0xcd),
            ] {
                e.crypto38(op, d, s);
                assert_eq!(e.bytes, expected(byte >= 0xdb, &[0x0f, 0x38, byte, m]));
                e.bytes.clear();
            }
            e.pclmulqdq(d, s, 0x11);
            assert_eq!(e.bytes, expected(true, &[0x0f, 0x3a, 0x44, m, 0x11]));
            e.bytes.clear();
            e.palignr(d, s, 4);
            assert_eq!(e.bytes, expected(true, &[0x0f, 0x3a, 0x0f, m, 4]));
            e.bytes.clear();
            e.punpckhqdq(d, s);
            assert_eq!(e.bytes, expected(true, &[0x0f, 0x6d, m]));
        }
    }

    #[test]
    fn crypto_block_machine_code() {
        use crate::jit::{
            abi::{CRYPTO_FN, CTX},
            emit_x64::Reg::Ax,
        };
        let mut helper = Encoder::default();
        helper.load(Ax, CTX, CRYPTO_FN, 8, false);
        helper.call(Ax);
        let auto = Simd::detect(HostSimdCap::Auto);
        eprintln!(
            "aes={} sha={} ssse3={} pclmulqdq={}",
            auto.aes, auto.sha, auto.ssse3, auto.pclmulqdq
        );
        let all = Simd {
            sha: true,
            aes: true,
            pclmulqdq: true,
            ssse3: true,
            ..Default::default()
        };
        for simd in [
            auto,
            Simd::detect(HostSimdCap::Sse2),
            all,
            Simd {
                ssse3: false,
                ..all
            },
        ] {
            let sha = simd.sha && simd.ssse3;
            for (word, inline, opcode) in [
                (0x4e28_4820, simd.aes, &[0x66, 0x0f, 0x38, 0xdd][..]),
                (0x4e28_5820, simd.aes, &[0x66, 0x0f, 0x38, 0xdf]),
                (0x4e28_6820, simd.aes, &[0x66, 0x0f, 0x38, 0xdc]),
                (0x4e28_7820, simd.aes, &[0x66, 0x0f, 0x38, 0xdb]),
                (
                    0x0ee2_e020,
                    simd.pclmulqdq,
                    &[0x66, 0x0f, 0x3a, 0x44, 0xc1, 0],
                ),
                (
                    0x4ee2_e020,
                    simd.pclmulqdq,
                    &[0x66, 0x0f, 0x3a, 0x44, 0xc1, 0x11],
                ),
                (0x5e02_4020, sha, &[0x0f, 0x38, 0xcb]),
                (0x5e02_5020, sha, &[0x0f, 0x38, 0xcb]),
                (0x5e28_2820, sha, &[0x0f, 0x38, 0xcc]),
                (0x5e02_6020, sha, &[0x0f, 0x38, 0xcd]),
                (0xce02_0c20, true, &[0x66, 0x0f, 0xef]),
                (0xce22_0c20, true, &[0x66, 0x0f, 0xdf]),
                (0xce62_8c20, true, &[0x66, 0x0f, 0x73]),
                (0xce82_fc20, true, &[0x66, 0x0f, 0x73]),
            ] {
                let layout = Layout::new(&crate::CpuState::default(), 256);
                let block = compile(
                    0,
                    &[word],
                    layout,
                    crate::PauthPolicy::NullCompat,
                    false,
                    (simd, Default::default()),
                )
                .unwrap();
                assert_eq!(block.lowered_insns, 1);
                let has = |seq: &[u8]| block.code.bytes.windows(seq.len()).any(|b| b == seq);
                assert_eq!(has(opcode), inline, "{word:x}");
                // emit_vector_helper_call loads [CTX+CRYPTO_FN] into RAX, then CALL RAX.
                assert_eq!(has(&helper.bytes), !inline, "{word:x}");
                if inline {
                    assert!(!has(&[0xff, 0xd0]), "{word:x}");
                }
            }
        }
    }
}
