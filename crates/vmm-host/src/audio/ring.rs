use super::{HostAudioFormat, HostAudioStats};
use std::collections::VecDeque;

pub(crate) const CAPTURE_FRAMES: usize = 4096;
pub(super) const MAX_BYTES: usize = CAPTURE_FRAMES * 8;

pub(super) fn aligned(bytes: usize, frame: usize) -> usize {
    bytes - bytes % frame
}

pub(crate) struct CaptureRing {
    data: VecDeque<u8>,
    frame: usize,
    limit: usize,
}

impl CaptureRing {
    pub(crate) fn new(format: HostAudioFormat) -> Self {
        let frame = format.frame_bytes();
        let limit = CAPTURE_FRAMES * frame;
        Self {
            data: VecDeque::with_capacity(limit),
            frame,
            limit,
        }
    }

    /// Discard before appending, even for a packet larger than the entire ring.
    fn make_room(&mut self, len: usize, stats: &mut HostAudioStats) -> usize {
        let keep = len.min(self.limit);
        let remaining = self.limit - keep;
        if len > keep || self.data.len() > remaining {
            stats.capture_overruns = stats.capture_overruns.saturating_add(1);
            self.data.drain(..self.data.len().saturating_sub(remaining));
        }
        keep
    }

    pub(crate) fn push(&mut self, pcm: &[u8], stats: &mut HostAudioStats) {
        let len = aligned(pcm.len(), self.frame);
        let keep = self.make_room(len, stats);
        self.data.extend(&pcm[len - keep..len]);
    }

    #[cfg(windows)]
    pub(crate) fn silence(&mut self, bytes: usize, stats: &mut HostAudioStats) {
        let keep = self.make_room(aligned(bytes, self.frame), stats);
        self.data.resize(self.data.len() + keep, 0);
    }

    pub(crate) fn read(&mut self, bytes: usize) -> Vec<u8> {
        let len = aligned(bytes.min(self.data.len()), self.frame);
        self.data.drain(..len).collect()
    }
}
