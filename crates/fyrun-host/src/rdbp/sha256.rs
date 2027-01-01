//! Stream the pinned RDBP artifact without reopening it by path.
use fyrun_core::sha256::Sha256;
use std::fs::File;
use std::io::{self, BufRead};
use std::path::Path;

pub fn sha256_hex(path: impl AsRef<Path>) -> io::Result<String> {
    hash_file(File::open(path)?)
}

pub fn sha256_bytes_hex(bytes: &[u8]) -> String {
    let mut hash = Sha256::new();
    hash.update(bytes);
    Sha256::hex(&hash.finalize())
}

pub(super) fn hash_file(file: File) -> io::Result<String> {
    let mut input = io::BufReader::with_capacity(65536, file);
    let mut hash = Sha256::new();
    let mut remaining = u64::MAX / 8;
    loop {
        let chunk = match input.fill_buf() {
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            result => result?,
        };
        let n = chunk.len();
        if n == 0 {
            return Ok(Sha256::hex(&hash.finalize()));
        }
        remaining = remaining
            .checked_sub(n as u64)
            .ok_or(io::ErrorKind::InvalidData)?;
        hash.update(chunk);
        input.consume(n);
    }
}
