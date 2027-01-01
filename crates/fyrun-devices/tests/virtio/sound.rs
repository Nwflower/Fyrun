use super::support::*;

use AudioDirection::{Input, Output};
const OK: u32 = 0x8000;
const BAD_MSG: u32 = 0x8001;
const NOT_SUPP: u32 = 0x8002;
const IO_ERR: u32 = 0x8003;
fn command(g: &Guest, op: u32) {
    assert_eq!(g.submit(0, &words(&[op, 0]), 4), words(&[OK]))
}
fn playback(g: &Guest, n: usize) {
    let mut v = words(&[0]);
    v.extend(vec![0x55; n]);
    assert_eq!(g.submit(2, &v, 8), words(&[OK, 0]));
}
fn capture(g: &Guest, n: usize) {
    let data = g.submit(3, &words(&[0]), n + 8);
    assert_eq!(data.len(), n + 8);
    assert!(data[..n].iter().all(|v| *v == 0xa5));
    assert_eq!(&data[n..], words(&[OK, 0]));
}
#[test]
fn pcm_info_layout_for_both_functions_and_empty_eventq() {
    for dir in [Input, Output] {
        let g = Guest::sound(Audio::new(dir));
        g.start();
        assert_eq!(read(&g.d, 18, 2), 4);
        assert_eq!(read(&g.d, DEVICE + 4, 4), 1);
        let info = g.submit(0, &words(&[0x100, 0, 1, 32]), 36);
        assert_eq!(info.len(), 36);
        assert_eq!(info[..12], words(&[OK, 0, 0]));
        assert_eq!(info[12..28], words(&[(1 << 5) | (1 << 19), 0, 192, 0]));
        assert_eq!(info[28..31], [u8::from(dir == Input), 1, 2]);
        g.desc(base(1), 0x8000, 8, 2, 0);
        g.post(1, 0);
        g.kick(1);
        assert_eq!(g.idx(used(1)), 0);
    }
}
#[test]
fn dual_interleaved_sixty_rounds_s16_44100_float32_48000() {
    let a = Audio::new(Output);
    let b = Audio::new(Input);
    let out = Guest::sound(a.clone());
    let input = Guest::sound(b.clone());
    out.start();
    input.start();
    for i in 0..60 {
        start_pcm(&out, &params(1764, 2, 5, 6));
        start_pcm(&input, &params(32768, 2, 19, 7));
        assert_eq!(
            *a.format.lock().unwrap(),
            Some(AudioFormat {
                sample_rate_hz: 44100,
                channels: 2,
                bits_per_sample: 16
            })
        );
        assert_eq!(
            *b.format.lock().unwrap(),
            Some(AudioFormat {
                sample_rate_hz: 48000,
                channels: 2,
                bits_per_sample: 32
            })
        );
        playback(&out, 1764);
        command(&out, 0x105);
        capture(&input, 32768);
        assert_eq!(input.len(3, i), 32776);
        command(&out, 0x103);
        assert!(a.format.lock().unwrap().is_none());
        assert!(b.format.lock().unwrap().is_some());
        command(&input, 0x105);
        command(&input, 0x103);
    }
    assert_eq!(*a.sizes.lock().unwrap(), [1764; 60]);
    assert_eq!(*b.sizes.lock().unwrap(), [32768; 60]);
}
#[test]
fn invalid_control_unsupported_and_io_failure_are_distinct() {
    let a = Audio::new(Input);
    let g = Guest::sound(a.clone());
    g.start();
    for req in [
        words(&[0x102, 0]),
        words(&[0x100, 0, 2, 32]),
        params(3, 2, 5, 6),
        params(0, 1, 5, 7),
        words(&[0x101, 1]),
    ] {
        assert_eq!(g.submit(0, &req, 36), words(&[BAD_MSG]))
    }
    for req in [
        params(16, 3, 5, 6),
        params(16, 1, 5, 8),
        params(16, 1, 6, 6),
        words(&[0x900]),
    ] {
        assert_eq!(g.submit(0, &req, 4), words(&[NOT_SUPP]))
    }
    start_pcm(&g, &params(16, 1, 5, 7));
    assert_eq!(g.submit(2, &words(&[0, 1]), 8), words(&[IO_ERR, 0]));
    a.fail.store(true, SeqCst);
    assert_eq!(g.submit(3, &words(&[0]), 24)[16..], words(&[IO_ERR, 0]));
    a.fail.store(false, SeqCst);
    capture(&g, 16);
    g.d.reset().unwrap();
    assert!(a.format.lock().unwrap().is_none());
}
#[test]
fn prepared_capture_waits_for_start_and_release_retires_stopped_period() {
    let g = Guest::sound(Audio::new(Input));
    g.start();
    assert_eq!(g.submit(0, &params(32, 1, 19, 7), 4), words(&[OK]));
    command(&g, 0x102);
    g.desc(base(3), 0x8000, 4, 1, 1);
    g.desc(base(3) + 16, 0x9000, 32, 3, 2);
    g.desc(base(3) + 32, 0xa000, 8, 2, 0);
    g.post(3, 0);
    g.kick(3);
    assert_eq!(g.idx(used(3)), 0);
    command(&g, 0x104);
    assert_eq!(g.idx(used(3)), 1);
    assert_eq!(g.get(0x9000, 32), [0xa5; 32]);
    assert_eq!(g.get(0xa000, 8), words(&[OK, 0]));
    command(&g, 0x105);
    g.post(3, 0);
    g.kick(3);
    assert_eq!(g.idx(used(3)), 1);
    command(&g, 0x103);
    assert_eq!(g.idx(used(3)), 2);
    assert_eq!(g.get(0xa000, 8), words(&[IO_ERR, 0]));
}

#[test]
fn released_parameters_survive_restore_and_prepare_again() {
    let a = Audio::new(Output);
    let g = Guest::sound(a.clone());
    g.start();
    start_pcm(&g, &params(1764, 2, 5, 6));
    command(&g, 0x105);
    command(&g, 0x103);
    assert!(a.format.lock().unwrap().is_none());
    suspend_reset_restore(&g);
    assert!(a.format.lock().unwrap().is_none());
    command(&g, 0x102);
    command(&g, 0x104);
    playback(&g, 1764);
    assert_eq!(*a.played.lock().unwrap(), vec![0x55; 1764]);
}

#[test]
fn prepared_set_params_validates_then_retires_before_reopening() {
    let a = Audio::new(Input);
    let g = Guest::sound(a.clone());
    g.start();
    assert_eq!(g.submit(0, &params(1764, 2, 5, 6), 4), words(&[OK]));
    command(&g, 0x102);
    post_period(&g, Input);
    assert_eq!(g.submit(0, &params(32, 1, 5, 10), 4), words(&[NOT_SUPP]));
    assert_eq!(g.idx(used(3)), 0);
    assert!(a.format.lock().unwrap().is_some());
    assert_eq!(g.submit(0, &params(128, 1, 19, 7), 4), words(&[OK]));
    assert_eq!(g.idx(used(3)), 1);
    assert!(a.format.lock().unwrap().is_none());
    command(&g, 0x102);
    command(&g, 0x104);
    capture(&g, 128);
    assert_eq!(a.format.lock().unwrap().unwrap().bits_per_sample, 32);
}

fn suspend_reset_restore(g: &Guest) {
    g.d.quiesce().unwrap();
    let mut bytes = Vec::new();
    g.d.save_to(&mut bytes).unwrap();
    // Restore into an endpoint without the old stream or any partial data.
    g.d.resume().unwrap();
    g.d.reset().unwrap();
    g.d.quiesce().unwrap();
    g.d.load_from(1, &mut bytes.as_slice()).unwrap();
    let mut restored = Vec::new();
    g.d.save_to(&mut restored).unwrap();
    assert_eq!(restored, bytes);
    g.d.resume().unwrap();
}

fn post_period(g: &Guest, dir: AudioDirection) {
    let q = if dir == Output { 2 } else { 3 };
    let (input, output) = if dir == Output { (1768, 8) } else { (4, 1772) };
    g.put(0x9000, &words(&[0]));
    g.put(
        0x9004,
        &(0..1764).map(|i| (i % 251) as u8).collect::<Vec<_>>(),
    );
    g.put(0xa000, &vec![0xcc; output as usize]);
    g.desc(base(q) + 32, 0x9000, input, 1, 3);
    g.desc(base(q) + 48, 0xa000, output, 2, 0);
    g.post(q, 2);
    g.kick(q);
}

#[test]
fn nonblocking_output_resumes_exact_suffix_after_snapshot() {
    let a = Audio::new(Output);
    let g = Guest::sound(a.clone());
    g.start();
    start_pcm(&g, &params(1764, 2, 5, 6));
    a.limits.lock().unwrap().extend([0, 100]);
    post_period(&g, Output);
    assert_eq!(g.idx(used(2)), 0);
    assert!(a.played.lock().unwrap().is_empty());
    g.d.poll().unwrap();
    assert_eq!(a.played.lock().unwrap().len(), 400);
    assert_eq!(g.idx(used(2)), 0);
    assert_eq!(g.get(0xa000, 8), [0xcc; 8]);
    suspend_reset_restore(&g);
    g.d.poll().unwrap();
    assert_eq!(g.idx(used(2)), 1);
    assert_eq!(g.get(used(2) + 4, 8), words(&[2, 8]));
    assert_eq!(g.get(0xa000, 8), words(&[OK, 0]));
    assert_eq!(*a.played.lock().unwrap(), g.get(0x9004, 1764));
    assert_eq!(*a.sizes.lock().unwrap(), [1764, 1764, 1364]);
}

#[test]
fn nonblocking_capture_preserves_prefix_and_delays_guest_dma() {
    let a = Audio::new(Input);
    let g = Guest::sound(a.clone());
    g.start();
    start_pcm(&g, &params(1764, 2, 5, 6));
    a.limits.lock().unwrap().extend([100, 0]);
    post_period(&g, Input);
    assert_eq!(g.idx(used(3)), 0);
    g.d.poll().unwrap();
    assert_eq!(g.idx(used(3)), 0);
    assert_eq!(g.get(0xa000, 1772), vec![0xcc; 1772]);
    suspend_reset_restore(&g);
    *a.capture_byte.lock().unwrap() = 0x67;
    g.d.poll().unwrap();
    assert_eq!(g.get(used(3) + 4, 8), words(&[2, 1772]));
    assert_eq!(g.get(0xa000, 400), vec![0xa5; 400]);
    assert_eq!(g.get(0xa000 + 400, 1364), vec![0x67; 1364]);
    assert_eq!(g.get(0xa000 + 1764, 8), words(&[OK, 0]));
    assert_eq!(*a.sizes.lock().unwrap(), [1764, 1364, 1364]);
}

#[test]
fn release_discards_partial_capture_before_new_period() {
    let a = Audio::new(Input);
    let g = Guest::sound(a.clone());
    g.start();
    start_pcm(&g, &params(1764, 2, 5, 6));
    a.limits.lock().unwrap().push_back(100);
    post_period(&g, Input);
    command(&g, 0x105);
    command(&g, 0x103);
    assert_eq!(g.idx(used(3)), 1);
    command(&g, 0x102);
    command(&g, 0x104);
    *a.capture_byte.lock().unwrap() = 0x34;
    post_period(&g, Input);
    assert_eq!(g.get(0xa000, 1764), vec![0x34; 1764]);
}

#[test]
fn reset_reports_close_failure_to_host_and_acknowledges_guest() {
    let a = Audio::new(Output);
    let g = Guest::sound(a.clone());
    g.start();
    start_pcm(&g, &params(1764, 2, 5, 6));
    a.limits.lock().unwrap().push_back(100);
    post_period(&g, Output);
    a.close_error.store(true, SeqCst);
    write(&g.d, 20, 1, 0);
    assert_eq!(read(&g.d, 20, 1), 0);
    write(&g.d, 22, 2, 2);
    assert_eq!(read(&g.d, 28, 2), 0);
    assert_eq!(read(&g.d, 32, 8), 0);
    assert_eq!(
        g.d.take_reset_error().unwrap(),
        Some(VmmError::Device("close failed".into()))
    );
    assert!(g.d.take_reset_error().unwrap().is_none());
    g.put(avail(0), &[0; 32]);
    g.put(used(0), &[0; 80]);
    g.put(avail(2), &[0; 32]);
    g.start();
    assert_eq!(g.submit(0, &words(&[0x102, 0]), 4), words(&[BAD_MSG]));
    start_pcm(&g, &params(1764, 2, 5, 6));
    post_period(&g, Output);
    assert_eq!(*a.sizes.lock().unwrap(), [1764, 1764]);
}

#[test]
fn qemu_compatible_config_info_padding_eventq_and_tx_status() {
    for dir in [Input, Output] {
        let g = Guest::sound(Audio::new(dir));
        g.start();
        assert_eq!(g.d.config_read(0x2e, 2).unwrap(), 0x1100);
        assert_eq!(read(&g.d, DEVICE + 12, 4), 0);
        // Zero-count info queries for jacks, PCM streams, and chmaps succeed.
        assert_eq!(g.submit(0, &words(&[0x001, 0, 0, 32]), 4), words(&[OK]));
        assert_eq!(g.submit(0, &words(&[0x100, 0, 0, 32]), 4), words(&[OK]));
        assert_eq!(g.submit(0, &words(&[0x200, 0, 0, 32]), 4), words(&[OK]));
        // Oversized PCM_INFO stride pads trailing bytes with zero.
        let wide = g.submit(0, &words(&[0x100, 0, 1, 40]), 44);
        assert_eq!(wide.len(), 44);
        assert_eq!(&wide[..4], words(&[OK]));
        assert_eq!(&wide[36..], [0; 8]);
        // Non-empty or tiny eventq buffers never fault the device.
        g.desc(base(1), 0x8000, 4, 0, 0);
        g.post(1, 0);
        g.kick(1);
        assert_eq!(read(&g.d, 20, 1) & 0x40, 0);
    }

    let a = Audio::new(Output);
    let g = Guest::sound(a.clone());
    g.start();
    // SET_PARAMS ignores non-zero trailing padding byte.
    let mut set = params(1920, 2, 19, 7);
    set[23] = 0xab;
    assert_eq!(g.submit(0, &set, 4), words(&[OK]));
    command(&g, 0x102);
    command(&g, 0x104);
    // TX response buffer larger than 8 bytes writes status at offset 0.
    let mut tx = words(&[0]);
    tx.extend(vec![0x55; 1920]);
    let status = g.submit(2, &tx, 16);
    assert_eq!(status, words(&[OK, 0]));
    assert_eq!(*a.played.lock().unwrap(), vec![0x55; 1920]);
}
