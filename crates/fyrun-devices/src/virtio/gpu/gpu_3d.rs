//! Typed VirGL messages. Host renderer handles never cross this boundary.
use std::collections::VecDeque;

pub const CAPSET_VIRGL: u32 = 1;
pub const CAPSET_VIRGL2: u32 = 2;
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct GpuCapsetInfo {
    pub id: u32,
    pub max_version: u32,
    pub max_size: u32,
}
#[derive(Clone, Copy, Debug)]
pub struct Resource3d {
    pub id: u32,
    pub target: u32,
    pub format: u32,
    pub bind: u32,
    pub width: u32,
    pub height: u32,
    pub depth: u32,
    pub array_size: u32,
    pub last_level: u32,
    pub samples: u32,
    pub flags: u32,
}
#[derive(Clone, Copy, Debug)]
pub struct Transfer3d {
    pub origin: [u32; 3],
    pub size: [u32; 3],
    pub offset: u64,
    pub id: u32,
    pub level: u32,
    pub stride: u32,
    pub layer_stride: u32,
    pub from_host: bool,
}
#[derive(Debug)]
pub enum VirglCommand<'a> {
    ContextCreate(&'a [u8]),
    ContextDestroy,
    ContextAttach(u32),
    ContextDetach(u32),
    Create(Resource3d),
    Transfer(Transfer3d),
    Submit(&'a [u8]),
}
/// Host-only fence identity. Only `token` crosses a 32-bit renderer ABI.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FenceToken {
    pub generation: u64,
    pub token: u32,
}

struct Pending<T> {
    token: u32,
    ready: bool,
    value: T,
}
/// A renderer token is a cumulative completion watermark. Guest IDs remain
/// opaque in the response bytes. At most 256+16 jobs can be outstanding.
pub struct FenceQueue<T> {
    generation: u64,
    next: u32,
    pending: VecDeque<Pending<T>>,
}
impl<T> FenceQueue<T> {
    pub fn new(first: u32) -> Self {
        Self {
            generation: 0,
            next: first,
            pending: VecDeque::new(),
        }
    }
    pub(super) fn push_token(&mut self, token: u32, value: T, ready: bool) {
        self.next = token.wrapping_add(1);
        self.pending.push_back(Pending {
            token,
            ready,
            value,
        });
    }
    pub(super) fn count(&self) -> u16 {
        self.pending.len() as u16
    }
    pub fn generation(&self) -> u64 {
        self.generation
    }
    pub fn push(&mut self, value: T, ready: bool) -> FenceToken {
        let token = self.next;
        self.push_token(token, value, ready);
        FenceToken {
            generation: self.generation,
            token,
        }
    }
    pub fn signal(&mut self, retired: FenceToken) {
        if retired.generation != self.generation {
            return;
        }
        for p in &mut self.pending {
            if (retired.token.wrapping_sub(p.token) as i32) < 0 {
                break;
            }
            p.ready = true;
        }
    }
    pub fn pop_signaled(&mut self) -> Option<T> {
        if self.pending.front()?.ready {
            self.pending.pop_front().map(|p| p.value)
        } else {
            None
        }
    }
    pub fn is_empty(&self) -> bool {
        self.pending.is_empty()
    }
    pub fn reset(&mut self) -> super::Result<()> {
        self.generation = self
            .generation
            .checked_add(1)
            .ok_or_else(|| super::fault("GPU fence generation exhausted"))?;
        self.pending.clear();
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reset_generation_rejects_old_zero_after_full_wrap() {
        let mut q = FenceQueue::new(0);
        let old = q.push("old", false);
        assert!(q.reset().is_ok());
        // Skip the intervening retired tokens and exercise the actual MAX -> 0 transition.
        q.next = u32::MAX;
        q.push("last", true);
        assert_eq!(q.pop_signaled(), Some("last"));
        let current = q.push("new", false);
        assert_eq!((old.token, current.token), (0, 0));
        assert_eq!(current.generation, old.generation + 1);
        q.signal(old);
        assert_eq!(q.pop_signaled(), None);
        q.signal(current);
        assert_eq!(q.pop_signaled(), Some("new"));
    }
}
