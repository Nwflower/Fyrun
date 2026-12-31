//! One issuer per native file. Each round can have BATCH requests outstanding.
//! The worker keeps ownership until all submitted operations have retired.
use super::*;

pub(crate) const BATCH: usize = 128;

pub(crate) struct Transfer {
    job: Accepted,
    bytes: Vec<u8>,
    done: usize,
    cursor: request::GuestCursor,
    pub result: Result<(), VmmError>,
}

impl Transfer {
    fn new(mut job: Accepted) -> Self {
        let bytes = match &mut job.owned {
            Some(owned) => std::mem::take(&mut owned.bytes),
            None => vec![0; CHUNK.min(job.req.len as usize)],
        };
        Self {
            job,
            bytes,
            done: 0,
            cursor: request::GuestCursor::default(),
            result: Ok(()),
        }
    }

    pub fn read(&self) -> bool {
        self.job.req.op == BlockOp::Read
    }
    pub fn offset(&self) -> u64 {
        self.job.req.offset + self.done as u64
    }

    pub fn len(&self) -> usize {
        let max = if self.job.owned.is_some() {
            16 << 20
        } else {
            CHUNK
        };
        (self.job.req.len as usize - self.done).min(max)
    }

    pub fn buffer(&mut self) -> *mut u8 {
        let start = if self.job.owned.is_some() {
            self.done
        } else {
            0
        };
        self.bytes.as_mut_ptr().wrapping_add(start)
    }

    fn guest_copy(&mut self) {
        if self.job.owned.is_none() {
            let count = self.len();
            self.cursor.copy(&self.job.req, &mut self.bytes[..count]);
        }
    }
}

impl Shared {
    pub(super) fn run_native(&self, driver: &mut os::Driver, raw: &crate::RawImageBackend) {
        let mut batch = Vec::with_capacity(BATCH);
        while let Some(job) = self.next() {
            match job.req.op {
                BlockOp::Flush => {
                    self.complete(job, driver.flush().map(|()| 0));
                    continue;
                }
                BlockOp::Discard => {
                    let len = job.req.len;
                    let result = raw.discard(job.req.offset, len);
                    self.complete(job, result.map(|()| len as usize));
                    continue;
                }
                _ => {}
            }
            batch.push(Transfer::new(job));
            {
                let mut state = self.lock();
                while batch.len() < BATCH
                    && state.pending.front().is_some_and(|job| {
                        matches!(job.req.op, BlockOp::Read | BlockOp::Write { .. })
                    })
                {
                    if let Some(next) = state.pending.pop_front() {
                        state.running += 1;
                        batch.push(Transfer::new(next));
                    }
                }
            }
            while !batch.is_empty() {
                for transfer in &mut batch {
                    if !transfer.read() {
                        transfer.guest_copy();
                    }
                }
                driver.execute(&mut batch);
                let mut i = 0;
                while i < batch.len() {
                    let transfer = &mut batch[i];
                    if transfer.result.is_ok() {
                        if transfer.read() {
                            transfer.guest_copy();
                        }
                        transfer.done += transfer.len();
                        if transfer.done < transfer.job.req.len as usize {
                            i += 1;
                            continue;
                        }
                        if transfer.job.req.op == (BlockOp::Write { fua: true }) {
                            transfer.result = driver.flush();
                        }
                    }
                    let mut finished = batch.swap_remove(i);
                    if let Some(owned) = &mut finished.job.owned {
                        owned.bytes = finished.bytes;
                    }
                    self.complete(finished.job, finished.result.map(|()| finished.done));
                }
            }
        }
    }
}
