use std::io;

/// Only retry a failed syscall. A successful short transfer has already made progress.
pub fn interrupted<T>(mut call: impl FnMut() -> io::Result<T>) -> io::Result<T> {
    loop {
        match call() {
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            result => return result,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn interrupted_wayland_and_tap_calls_retry_only_before_progress() {
        use std::io::ErrorKind::{Interrupted, WouldBlock};
        for result in [Ok(1), Ok(16), Err(WouldBlock)] {
            let mut calls = 0;
            let actual = interrupted(|| {
                calls += 1;
                if calls < 3 {
                    return Err(Interrupted.into());
                }
                result.map_err(Into::into)
            });
            assert_eq!(actual.map_err(|e| e.kind()), result);
            assert_eq!(calls, 3);
        }
    }
}
