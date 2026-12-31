//! ARM64 AdvSIMD (NEON) 128-bit decode and reference execution.
mod crypto;
mod decode;
mod decode_ext;
mod exec;
mod exec_ext;
pub(crate) mod fp16;
mod fp_ext;
mod fp_ext_decode;
mod int_ext;
mod int_ext_wide;
mod int_ext_wide_decode;
mod recip_est;
mod scalar_fp_ext;
pub(crate) mod softfloat;

pub use decode::VectorOp;
pub use decode_ext::VectorExtOp;
pub(crate) use decode_ext::decode_ext;
pub(crate) use exec::exec_vector;
