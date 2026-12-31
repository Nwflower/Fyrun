//! Audio backend counting frames. Only S16 and IEEE binary32 are offered,
//! so the lossy bits_per_sample field is unambiguous at this boundary.
pub use vmm_contracts::{AudioBackend, AudioDirection, AudioFormat};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum PcmSampleFormat {
    S16Le = 5,
    Float32 = 19,
}

impl PcmSampleFormat {
    pub(super) fn bits(self) -> u8 {
        match self {
            Self::S16Le => 16,
            Self::Float32 => 32,
        }
    }
}
