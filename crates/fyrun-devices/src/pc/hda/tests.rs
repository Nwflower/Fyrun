#![cfg(test)]
use super::*;
use fyrun_memory::GuestMemoryManager;
use fyrun_types::{AudioDirection, AudioFormat, Gpa, MemoryLayout, MsiMessage, VmStateCodec};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::SeqCst};
use std::time::{Duration, Instant};

#[derive(Default)]
struct Probe {
    ns: AtomicU64,
    irq: AtomicBool,
    fail: AtomicBool,
    opened: AtomicBool,
    block: AtomicBool,
    pcm: Mutex<Vec<u8>>,
}
impl VirtualClock for Probe {
    fn now_ns(&self) -> u64 {
        self.ns.load(SeqCst)
    }
}
impl IrqSink for Probe {
    fn set_gsi_level(&self, gsi: u32, high: bool) -> Result<()> {
        assert_eq!(gsi, 16);
        self.irq.store(high, SeqCst);
        Ok(())
    }
    fn signal_msi(&self, _: MsiMessage) -> Result<()> {
        panic!()
    }
}
impl AudioBackend for Probe {
    fn direction(&self) -> AudioDirection {
        AudioDirection::Output
    }
    fn open_stream(&self, f: AudioFormat) -> Result<()> {
        assert_eq!(
            f,
            AudioFormat {
                sample_rate_hz: 44100,
                channels: 2,
                bits_per_sample: 16
            }
        );
        self.opened.store(true, SeqCst);
        if self.fail.load(SeqCst) {
            return Err(VmmError::Device("no endpoint".into()));
        }
        Ok(())
    }
    fn close_stream(&self) -> Result<()> {
        self.opened.store(false, SeqCst);
        Ok(())
    }
    fn read_frames(&self, _: &mut [u8]) -> Result<usize> {
        panic!()
    }
    fn write_frames(&self, b: &[u8]) -> Result<usize> {
        if self.block.load(SeqCst) {
            return Ok(0);
        }
        let n = b.len().min(128);
        self.pcm.lock().unwrap().extend(&b[..n]);
        Ok(n / 4)
    }
}
fn wait(f: impl Fn() -> bool) {
    let until = Instant::now() + Duration::from_secs(3);
    while !f() {
        assert!(Instant::now() < until);
        std::thread::sleep(Duration::from_millis(2));
    }
}
fn rig(audio: bool) -> (HdaController, Arc<Probe>) {
    let p = Arc::new(Probe::default());
    let mem = Arc::new(GuestMemoryManager::new_ram(MemoryLayout::macos_q35(), 1 << 20).unwrap());
    let h = HdaController::new(
        mem,
        p.clone(),
        16,
        p.clone(),
        audio.then(|| p.clone() as Arc<dyn AudioBackend>),
    )
    .unwrap();
    h.config_write(4, 2, 6).unwrap();
    h.w(8, 1, 1);
    (h, p)
}
impl HdaController {
    fn w(&self, p: u64, n: usize, v: u32) {
        assert_eq!(self.mmio_write(p, &v.to_le_bytes()[..n]), Access::Handled)
    }
    fn r(&self, p: u64, n: usize) -> u32 {
        let mut b = [0; 4];
        assert_eq!(self.mmio_read(p, &mut b[..n]), Access::Handled);
        u32::from_le_bytes(b)
    }
    fn immediate(&self, cmd: u32) -> u32 {
        self.w(0x60, 4, cmd);
        self.w(0x68, 2, 3);
        assert_eq!(self.r(0x68, 2), 2);
        self.r(0x64, 4)
    }
    fn start(&self, size: u32) {
        for cmd in [0x0022_4011, 0x0027_0610, 0x0037_0740, 0x0023_b060] {
            self.immediate(cmd);
        }
        for i in 0..2 {
            let mut b = [0; 16];
            b[..8].copy_from_slice(&(0x4000u64 + i * 0x40000).to_le_bytes());
            b[8..12].copy_from_slice(&size.to_le_bytes());
            b[12] = 1;
            self.mem.write_gpa(Gpa(0x1000 + 16 * i), &b).unwrap();
        }
        self.w(0x70, 4, 0x2001);
        self.w(0x98, 4, 0x1000);
        self.w(0x88, 4, size * 2);
        self.w(0x8c, 2, 1);
        self.w(0x92, 2, 0x4011);
        self.w(0x20, 4, GIE | 1);
        self.w(0x80, 4, 0x10001e);
    }
}
#[test]
fn pci_reset_wall_clock_and_codec() {
    let (h, p) = rig(false);
    assert_eq!(h.config_read(0, 4).unwrap(), 0x293e8086);
    assert_eq!(h.config_read(8, 4).unwrap() >> 8, 0x040300);
    h.config_write(16, 4, 0xf1234567).unwrap();
    assert_eq!(h.config_read(16, 4).unwrap(), 0xf1234004);
    assert_eq!(h.r(0, 4), 0x01001001);
    assert_eq!(h.r(14, 2), 1);
    h.w(14, 2, 1);
    assert_eq!(h.r(14, 2), 0);
    p.ns.store(1_000_000, SeqCst);
    assert_eq!(h.r(0x2030, 4), 24000);
    assert_eq!(h.immediate(0xf0004), 0x10001);
    assert_eq!(h.immediate(0x1f0004), 0x20002);
    assert_eq!(h.immediate(0x3f0200), 2);
    h.immediate(0x23a053);
    assert_eq!(h.immediate(0x2ba000), 0x53);
    h.w(8, 4, 0);
    assert_eq!(h.r(0x30, 4), 0);
    h.w(8, 4, 1);
    assert_eq!(h.immediate(0x2ba000), 0);
    assert_eq!(h.mmio_write(u64::MAX, &[0]), Access::Fault);
}
#[test]
fn ring_bus_master_reset_response_irq_and_dma_fault() {
    let (h, p) = rig(false);
    h.config_write(4, 1, 2).unwrap();
    h.w(0x20, 4, GIE | CIE);
    h.w(0x40, 4, 0x1000);
    h.w(0x50, 4, 0x2000);
    h.w(0x4a, 2, 0x8000);
    assert_eq!(h.r(0x4a, 2), 0x8000);
    h.w(0x4a, 2, 0);
    h.w(0x5a, 2, 2);
    h.w(0x5c, 1, 3);
    h.w(0x4c, 1, 3);
    for (i, cmd) in [0xf0000u32, 0x2f000a].iter().enumerate() {
        h.mem
            .write_gpa(Gpa(0x1004 + i as u64 * 4), &cmd.to_le_bytes())
            .unwrap();
    }
    h.w(0x48, 2, 2);
    assert_eq!(h.r(0x58, 1), 0);
    h.config_write(4, 1, 6).unwrap();
    assert_eq!(h.r(0x58, 1), 2);
    let mut b = [0; 8];
    h.mem.read_gpa(Gpa(0x2010), &mut b).unwrap();
    assert_eq!(u64::from_le_bytes(b), 0x20060);
    assert!(p.irq.load(SeqCst));
    h.w(0x5d, 1, 1);
    assert!(!p.irq.load(SeqCst));
    h.w(0x59, 1, 128);
    assert_eq!(h.r(0x58, 1), 0);
    h.w(0x44, 4, u32::MAX);
    h.w(0x48, 2, 3);
    assert_eq!(h.r(0x4d, 1), 1);
    assert!(p.irq.load(SeqCst));
    h.w(8, 1, 0);
    assert!(!p.irq.load(SeqCst));
}
#[test]
fn dma_position_completion_wrap_and_resume_without_host() {
    let (h, p) = rig(false);
    h.start(4096);
    h.poll().unwrap();
    assert_eq!(h.r(0x2084, 4), 2820);
    h.quiesce().unwrap();
    let mut saved = vec![];
    h.save_to(&mut saved).unwrap();
    h.poll().unwrap();
    h.load_from(1, &mut saved.as_slice()).unwrap();
    h.resume().unwrap();
    h.poll().unwrap();
    let mut b = [0; 4];
    h.mem.read_gpa(Gpa(0x2000), &mut b).unwrap();
    assert_eq!(u32::from_le_bytes(b), 4096);
    assert_eq!(h.r(0x24, 4), GIE | 1);
    assert!(p.irq.load(SeqCst));
    h.quiesce().unwrap();
    let mut pending = vec![];
    h.save_to(&mut pending).unwrap();
    h.resume().unwrap();
    h.w(0x83, 1, 4);
    assert!(!p.irq.load(SeqCst));
    h.quiesce().unwrap();
    h.load_from(1, &mut pending.as_slice()).unwrap();
    assert!(!p.irq.load(SeqCst));
    h.resume().unwrap();
    assert!(p.irq.load(SeqCst));
    h.w(0x83, 1, 4);
    h.poll().unwrap();
    h.poll().unwrap();
    assert_eq!(h.r(0x84, 4), 0);
    h.w(0x80, 1, 1);
    assert_eq!(h.r(0x80, 4), 1);
    assert!(!p.irq.load(SeqCst));
    h.quiesce().unwrap();
    let i = saved.len() - 0xa0;
    saved[i] = 0;
    assert!(h.load_from(1, &mut saved.as_slice()).is_err());
}
#[test]
fn invalid_bdl_stops_with_descriptor_error() {
    for (off, value) in [
        (0x1008, 0u32),
        (0x1008, 1025),
        (0x1008, u32::MAX),
        (0x1000, u32::MAX),
        (0x1004, u32::MAX),
    ] {
        let (h, p) = rig(false);
        h.start(1024);
        h.mem.write_gpa(Gpa(off), &value.to_le_bytes()).unwrap();
        h.poll().unwrap();
        assert_eq!(h.r(0x83, 1), 16);
        assert!(p.irq.load(SeqCst));
        assert_eq!(h.r(0x84, 4), 0);
    }
}

#[test]
fn bdl_count_and_position_faults_stop_dma() {
    for (reg, value) in [
        (0x8c, 0),
        (0x8c, 255),
        (0x98, 0xffff_ff80),
        (0x70, 0xfff0_0001),
    ] {
        let (h, _) = rig(false);
        h.start(1024);
        h.w(0x80, 1, 0);
        h.w(reg, 4, value);
        h.w(0x80, 1, 0x1e);
        h.poll().unwrap();
        if value == 255 {
            h.poll().unwrap();
        }
        assert_eq!(h.r(0x83, 1) & 16, 16);
        assert_eq!(h.r(0x80, 1) & 2, 0);
    }
}

#[test]
fn codec_respects_routing_attenuation_and_mute() {
    let mut codec = Codec::default();
    for cmd in [
        0x0022_4011,
        0x0027_0610,
        0x0037_0740,
        0x0023_a04c,
        0x0023_9080,
    ] {
        codec.verb(cmd);
    }
    let mut frame = [0x10, 0x27, 0x10, 0x27];
    codec.amplify(1, 0x4011, &mut frame);
    assert_eq!(frame, [0xe8, 3, 0, 0]);
    codec.amplify(2, 0x4011, &mut frame);
    assert_eq!(frame, [0; 4]);
}
#[test]
fn short_writes_finish_after_stop_and_reset_discards_blocked_audio() {
    let (h, p) = rig(true);
    h.mem.write_gpa(Gpa(0x4000), &[45; 1024]).unwrap();
    h.start(1024);
    h.poll().unwrap();
    h.w(0x80, 1, 0);
    wait(|| p.pcm.lock().unwrap().len() == 1024);
    assert_eq!(*p.pcm.lock().unwrap(), vec![45; 1024]);
    p.block.store(true, SeqCst);
    h.w(0x80, 1, 2);
    h.poll().unwrap();
    h.w(8, 1, 0);
    wait(|| !p.opened.load(SeqCst));
    assert_eq!(p.pcm.lock().unwrap().len(), 1024);
}
#[test]
fn unavailable_output_does_not_stall_dma() {
    let (h, p) = rig(true);
    p.fail.store(true, SeqCst);
    h.start(1024);
    h.poll().unwrap();
    wait(|| p.opened.load(SeqCst));
    for tick in 1..=1001 {
        p.ns.store(tick * 10_000_000, SeqCst);
        h.poll().unwrap();
    }
    assert_eq!(h.r(0x84, 4), 0);
    assert!(p.pcm.lock().unwrap().is_empty());
}

#[test]
fn late_stop_does_not_replay_the_first_period() {
    // Two IOC periods, as programmed by AudioDxe.
    let mut counts = vec![];
    for delay in [0, 1, 10, 44, 100, 500] {
        let (h, p) = rig(true);
        p.block.store(true, SeqCst);
        h.mem.write_gpa(Gpa(0x4000), &vec![45; 262144]).unwrap();
        h.start(262144);
        for tick in 1..=186 + delay {
            p.ns.store(tick * 1_000_000, SeqCst);
            h.poll().unwrap();
            if tick == 93 {
                assert_eq!(h.r(0x84, 4), 262144);
                h.w(0x83, 1, 4);
            }
        }
        h.w(0x80, 1, 0);
        counts.push(h.output.queued_bytes() / 4);
    }
    assert_eq!(counts, [131072; 6]);
}

#[test]
fn acknowledged_wrap_plays_the_full_tail_then_the_refilled_period() {
    let (h, p) = rig(true);
    h.start(8192);
    for (addr, value) in [(0x4000, 45), (0x44000, 37), (0x4000, 21)] {
        h.mem.write_gpa(Gpa(addr), &[value; 8192]).unwrap();
        h.w(0x83, 1, 4);
        for _ in 0..3 {
            h.poll().unwrap();
        }
        assert!(p.irq.load(SeqCst));
    }
    h.w(0x80, 1, 0);
    wait(|| p.pcm.lock().unwrap().len() == 3 * 8192);
    assert_eq!(
        *p.pcm.lock().unwrap(),
        [[45; 8192], [37; 8192], [21; 8192]].concat()
    );
}

#[test]
fn polling_without_ack_advances_at_the_mixer_clock() {
    let (h, p) = rig(false);
    h.start(32768);
    for _ in 0..100 {
        h.poll().unwrap();
    }
    assert_eq!(h.r(0x84, 4), 32768);
    for tick in 1..=500 {
        p.ns.store(tick * 1_000_000, SeqCst);
        h.poll().unwrap();
    }
    assert_eq!(h.r(0x84, 4), (540 * 44100 / 1000 * 4) % 65536);
    assert!(p.irq.load(SeqCst));
}

#[test]
fn stalled_host_accepts_a_whole_chime_but_never_buffers_over_four_seconds() {
    let (h, p) = rig(true);
    p.block.store(true, SeqCst);
    h.start(32768);
    for _ in 0..180 {
        h.poll().unwrap();
        h.w(0x83, 1, 4);
    }
    let chime = 111744 * 4;
    assert!(h.output.queued_bytes() >= chime);
    for _ in 0..500 {
        h.poll().unwrap();
        h.w(0x83, 1, 4);
    }
    let capacity = 4 * 44100 * 4;
    assert!((capacity - 3072..=capacity).contains(&h.output.queued_bytes()));
    h.quiesce().unwrap();
    assert_eq!(h.output.queued_bytes(), 0);
    assert!(!p.opened.load(SeqCst));
}

#[test]
fn ring_wrap_writes_the_last_response_at_index_zero() {
    let (h, _) = rig(false);
    h.w(0x40, 4, 0x1000);
    h.w(0x50, 4, 0x2000);
    h.w(0x5a, 2, 0);
    h.w(0x5c, 1, 3);
    h.w(0x4c, 1, 2);
    h.mem
        .write_gpa(Gpa(0x1000), &0xf0004u32.to_le_bytes())
        .unwrap();
    h.w(0x48, 2, 255);
    assert_eq!(h.r(0x58, 2), 255);
    assert_eq!(h.r(0x5d, 1), 0);
    h.w(0x48, 2, 0);
    assert_eq!(h.r(0x58, 2), 0);
    assert_eq!(h.r(0x5d, 1), 1);
    let mut reply = [0; 8];
    h.mem.read_gpa(Gpa(0x2000), &mut reply).unwrap();
    assert_eq!(u64::from_le_bytes(reply), 0x10001);
}
