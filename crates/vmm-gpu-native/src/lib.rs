//! Layer 3.5 native host GPU FFI isolation crate (`reims-vgpu` C ABI + VirGL WGL/OpenGL).
//! Isolates host-native GPU dynamic library loading, callbacks, snapshot streams, and VirGL
//! renderer FFI from `vmm-reims-gpu` (Layer 3 OS-agnostic) and machine/CLI crates (Layer 4-5).

pub mod abi;
mod callbacks;
pub mod dylib;
mod dylib_construct;
pub mod stream;
#[cfg(all(windows, target_arch = "x86_64"))]
pub mod virgl;

pub use callbacks::guarded;
use vmm_contracts::VmmError;

type Result<T> = std::result::Result<T, VmmError>;

fn device(why: impl ToString) -> VmmError {
    VmmError::Device(why.to_string())
}
