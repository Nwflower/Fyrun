//! Worker-owned endpoint. No sleeps on an audio call and at most one open per deadline.
use fyrun_types::VmmError;
use std::time::{Duration, Instant};

#[derive(Debug)]
pub(crate) enum Fault {
    Lost(VmmError),
    Fatal(VmmError),
}

impl From<VmmError> for Fault {
    fn from(e: VmmError) -> Self {
        Self::Fatal(e)
    }
}

impl From<Fault> for VmmError {
    fn from(e: Fault) -> Self {
        match e {
            Fault::Lost(e) | Fault::Fatal(e) => e,
        }
    }
}

const FIRST: Duration = Duration::from_millis(50);

pub(crate) struct Endpoint<T> {
    pub current: Option<T>,
    retry: Instant,
    delay: Duration,
}

impl<T> Endpoint<T> {
    pub fn new(device: T) -> Self {
        Self {
            current: Some(device),
            retry: Instant::now(),
            delay: FIRST,
        }
    }

    #[cfg(windows)]
    pub fn lost() -> Self {
        Self {
            current: None,
            retry: Instant::now() + FIRST,
            delay: FIRST,
        }
    }

    pub fn run<R>(
        &mut self,
        now: Instant,
        open: impl FnOnce() -> Result<T, Fault>,
        transfer: impl FnOnce(&mut T) -> Result<R, Fault>,
    ) -> Result<Option<R>, VmmError> {
        if self.current.is_none() && now < self.retry {
            return Ok(None);
        }
        let result = match self.current.as_mut() {
            Some(device) => transfer(device),
            None => open().and_then(|d| transfer(self.current.insert(d))),
        };
        match result {
            Ok(value) => {
                self.delay = FIRST;
                Ok(Some(value))
            }
            Err(Fault::Lost(e)) => {
                if self.delay == FIRST {
                    eprintln!("audio endpoint lost: {e}");
                }
                self.current = None;
                self.retry = now + self.delay;
                self.delay = (self.delay * 2).min(Duration::from_secs(2));
                Ok(None)
            }
            Err(Fault::Fatal(e)) => Err(e),
        }
    }
}
