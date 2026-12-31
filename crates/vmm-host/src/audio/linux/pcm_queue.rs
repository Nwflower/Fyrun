//! Bounded SPSC queue. The audio worker and process callback have opposite roles
//! on playback and capture. One slot holds a whole interleaved frame.
use std::sync::atomic::{
    AtomicU64, AtomicUsize,
    Ordering::{Acquire, Relaxed, Release},
};

pub struct PcmQueue {
    slots: Box<[AtomicU64]>,
    head: AtomicUsize,
    tail: AtomicUsize,
    pub frame: usize,
}

impl PcmQueue {
    pub fn new(frame: usize, capacity: usize) -> Self {
        Self {
            slots: (0..capacity).map(|_| AtomicU64::new(0)).collect(),
            head: AtomicUsize::new(0),
            tail: AtomicUsize::new(0),
            frame,
        }
    }

    pub fn push(&self, pcm: &[u8]) -> usize {
        let tail = self.tail.load(Relaxed);
        let used = tail.wrapping_sub(self.head.load(Acquire));
        let count = (pcm.len() / self.frame).min(self.slots.len().saturating_sub(used));
        for (i, src) in pcm.chunks_exact(self.frame).take(count).enumerate() {
            let mut word = [0; 8];
            word[..self.frame].copy_from_slice(src);
            self.slots[tail.wrapping_add(i) % self.slots.len()]
                .store(u64::from_ne_bytes(word), Relaxed);
        }
        self.tail.store(tail.wrapping_add(count), Release);
        count
    }

    pub fn push_wrapped(&self, first: &[u8], second: &[u8]) -> usize {
        let count = self.push(first);
        let trailing = &first[count * self.frame..];
        if trailing.len() >= self.frame {
            return count;
        }
        if trailing.is_empty() {
            return count + self.push(second);
        }
        let mut joined = [0; 8];
        let split = self.frame - trailing.len();
        let Some((start, rest)) = second.split_at_checked(split) else {
            return count;
        };
        joined[..trailing.len()].copy_from_slice(trailing);
        joined[trailing.len()..self.frame].copy_from_slice(start);
        if self.push(&joined[..self.frame]) == 0 {
            return count;
        }
        count + 1 + self.push(rest)
    }

    fn drain(&self, capacity: usize, mut write: impl FnMut(usize, &[u8])) -> usize {
        let head = self.head.load(Relaxed);
        let count = (capacity / self.frame).min(self.tail.load(Acquire).wrapping_sub(head));
        for i in 0..count {
            let word = self.slots[head.wrapping_add(i) % self.slots.len()].load(Relaxed);
            write(i * self.frame, &word.to_ne_bytes()[..self.frame]);
        }
        self.head.store(head.wrapping_add(count), Release);
        count
    }

    pub fn pop(&self, pcm: &mut [u8]) -> usize {
        self.drain(pcm.len(), |start, bytes| {
            pcm[start..start + self.frame].copy_from_slice(bytes)
        })
    }

    pub fn playback(&self, pcm: &mut [std::mem::MaybeUninit<u8>]) {
        let end = self.drain(pcm.len(), |start, bytes| {
            pcm[start..start + self.frame].write_copy_of_slice(bytes);
        }) * self.frame;
        pcm[end..].fill(std::mem::MaybeUninit::new(0));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pcm_queue_wrap_full_partial_and_underrun() {
        let wrapped = PcmQueue::new(4, 3);
        assert_eq!(
            wrapped.push_wrapped(&[1, 2, 3, 4, 5], &[6, 7, 8, 9, 10, 11, 12]),
            3
        );
        let mut frames = [0; 12];
        assert_eq!(wrapped.pop(&mut frames), 3);
        assert_eq!(frames, [1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12]);
        let q = PcmQueue::new(2, 2);
        assert_eq!(q.push(&[1, 2, 3, 4, 5]), 2);
        assert_eq!(q.push(&[9, 9]), 0);
        let mut first = [0; 2];
        assert_eq!(q.pop(&mut first), 1);
        assert_eq!(first, [1, 2]);
        assert_eq!(q.push(&[5, 6]), 1);
        let mut output = [std::mem::MaybeUninit::new(0xff); 8];
        q.playback(&mut output);
        // SAFETY: All elements start initialized and playback writes only initialized bytes.
        let output = output.map(|b| unsafe { b.assume_init() });
        assert_eq!(output, [3, 4, 5, 6, 0, 0, 0, 0]);
    }
}
