//! Host OS cryptographic entropy source (`BCryptGenRandom` on Windows, `/dev/urandom` on Linux).

use vmm_contracts::VmmError;

/// Fill the entire buffer from the host OS entropy source.
#[cfg(windows)]
pub fn fill_random(bytes: &mut [u8]) -> Result<(), VmmError> {
    #[link(name = "bcrypt")]
    unsafe extern "system" {
        fn BCryptGenRandom(
            algorithm: *mut std::ffi::c_void,
            buf: *mut u8,
            len: u32,
            flags: u32,
        ) -> i32;
    }
    const BCRYPT_USE_SYSTEM_PREFERRED_RNG: u32 = 2;
    for chunk in bytes.chunks_mut(u32::MAX as usize) {
        // SAFETY: The OS provider accepts a null algorithm with this flag.
        // The exclusive buffer stays valid for this synchronous call.
        let status = unsafe {
            BCryptGenRandom(
                std::ptr::null_mut(),
                chunk.as_mut_ptr(),
                chunk.len() as u32,
                BCRYPT_USE_SYSTEM_PREFERRED_RNG,
            )
        };
        if status < 0 {
            return Err(VmmError::Device(format!("BCryptGenRandom: {status:#x}")));
        }
    }
    Ok(())
}

/// Fill the entire buffer from the host OS entropy source.
#[cfg(target_os = "linux")]
pub fn fill_random(bytes: &mut [u8]) -> Result<(), VmmError> {
    use std::io::Read;
    std::fs::File::open("/dev/urandom")
        .and_then(|mut f| f.read_exact(bytes))
        .map_err(|e| VmmError::Device(e.to_string()))
}

#[cfg(test)]
mod tests {
    use super::fill_random;

    #[test]
    fn fill_random_handles_empty_and_populated_buffers() {
        fill_random(&mut []).expect("empty slice");
        let mut buf = [0u8; 32];
        fill_random(&mut buf).expect("32 random bytes");
        assert!(buf.iter().any(|&b| b != 0));
    }
}
