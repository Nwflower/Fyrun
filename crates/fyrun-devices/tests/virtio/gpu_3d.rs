use super::driver::*;
use super::renderer::*;
use super::support::*;
use gpu_proto::*;

fn create(ctx: u32) -> Vec<u8> {
    let mut b = [0; 18];
    b[0] = 4;
    b[2] = u32::from_le_bytes(*b"test");
    cmd(CTX_CREATE, ctx, &b)
}
fn resource(flags: u32) -> Vec<u8> {
    cmd(
        RESOURCE_CREATE_3D,
        0,
        &[7, 2, 67, 2, 4, 2, 1, 1, 0, 0, flags, 0],
    )
}
#[test]
fn construction_validates_features_and_queues() {
    for (features, num_capsets) in [(VIRGL, 0), (8, 0), (16, 0), (32, 0), (EDID, 1)] {
        assert!(
            build(
                Arc::default(),
                GpuBackendCaps {
                    features,
                    num_capsets
                }
            )
            .is_err()
        );
    }
    let (g, _ctl) = fake();
    g.d.config_write(4, 2, 6).unwrap();
    assert_eq!(g.d.gpu_backend_name().unwrap(), "test-virgl");
    assert_eq!(read(&g.d, 24, 2), 256);
    write(&g.d, 22, 2, 1);
    assert_eq!(read(&g.d, 24, 2), 16);
    assert_eq!(read(&g.d, DEVICE + 12, 4), 2);
    setup(&g.d, VERSION_1);
    expect(&g, create(1), UNSPEC);
    expect(&g, cmd(GET_CAPSET_INFO, 0, &[0, 0]), UNSPEC);
}
#[test]
fn capsets_contexts_scattered_subrect_readback_and_save_refusal() {
    let (g, ctl) = fake();
    g.start();
    for i in 0..2 {
        let info = expect(&g, cmd(GET_CAPSET_INFO, 0, &[i, 0]), OK_CAPSET_INFO);
        assert_eq!(info, words(&[i + 1, 2, 4, 0]));
        let data = expect(&g, cmd(GET_CAPSET, 0, &[i + 1, 2]), OK_CAPSET);
        assert_eq!(data, words(&[(i + 1) * 100 + 2]));
    }
    expect(&g, cmd(GET_CAPSET_INFO, 0, &[2, 0]), INVALID_PARAMETER);
    expect(&g, cmd(GET_CAPSET, 0, &[2, 3]), INVALID_PARAMETER);
    let mut bad = create(1);
    bad[28] = 1;
    expect(&g, bad, INVALID_PARAMETER);
    expect(&g, cmd(SUBMIT_3D, 1, &[8, 0, 1]), INVALID_PARAMETER);
    expect(&g, cmd(SUBMIT_3D, 9, &[0, 0]), INVALID_CONTEXT);
    expect(
        &g,
        cmd(RESOURCE_FLUSH, 0, &[0, 0, 4, 2, 99, 0]),
        INVALID_RESOURCE,
    );
    for flags in 0..=1 {
        expect(&g, create(1), OK_NODATA);
        expect(&g, create(2), OK_NODATA);
        expect(&g, cmd(CTX_DESTROY, 1, &[]), OK_NODATA);
        expect(&g, resource(flags), OK_NODATA);
        ok(
            &g,
            RESOURCE_ATTACH_BACKING,
            &[7, 2, 0x8000, 0, 5, 0, 0x9000, 0, 27, 0],
        );
        expect(&g, cmd(CTX_ATTACH_RESOURCE, 2, &[7, 0]), OK_NODATA);
        expect(&g, cmd(SUBMIT_3D, 2, &[4, 0, 0xffff8000]), OK_NODATA);
        g.put(0x8000, &[255, 0, 0, 255, 255]);
        g.put(0x9000, &[0, 0, 255]);
        expect(
            &g,
            cmd(
                TRANSFER_TO_HOST_3D,
                2,
                &[0, 0, 0, 2, 1, 1, 0, 0, 7, 0, 16, 0],
            ),
            OK_NODATA,
        );
        ok(&g, SET_SCANOUT, &[1, 0, 2, 2, 0, 7]);
        ok(&g, RESOURCE_FLUSH, &[0, 0, 4, 2, 7, 0]);
        let f = g.d.gpu_display(0).unwrap();
        assert_eq!((f.width, f.height), (2, 2));
        assert_eq!(
            *f.rgba,
            words(&[0xff0000ff, 0xffff8000, 0xffff8000, 0xffff8000])
        );
        g.put(0x8000, &[0; 5]);
        expect(
            &g,
            cmd(
                TRANSFER_FROM_HOST_3D,
                2,
                &[0, 0, 0, 4, 2, 1, 0, 0, 7, 0, 16, 0],
            ),
            OK_NODATA,
        );
        assert_eq!(g.get(0x8000, 5), [255, 0, 0, 255, 255]);
        assert_eq!(g.get(0x9000 + 23, 4), [0, 128, 255, 255]);
        expect(&g, cmd(CTX_DETACH_RESOURCE, 2, &[7, 0]), OK_NODATA);
        expect(&g, cmd(CTX_DESTROY, 2, &[]), OK_NODATA);
        wait(
            || matches!(g.d.check_save_ready(),Err(VmmError::VmState(s)) if s=="live VirGL state"),
        );
        assert!(g.d.quiesce().is_err());
        assert!(g.d.save_to(&mut vec![]).is_err());
        if flags == 1 {
            ok(&g, RESOURCE_UNREF, &[7, 0]);
        }
        reset(&g);
    }
    assert_eq!(ctl.resets.load(SeqCst), 2);
    ok(&g, RESOURCE_CREATE_2D, &[7, 2, 1, 1]);
    ok(&g, RESOURCE_ATTACH_BACKING, &[7, 1, 0x8000, 0, 4, 0]);
    g.put(0x8000, &[1, 2, 3, 0]);
    ok(&g, SET_SCANOUT, &[0, 0, 1, 1, 0, 7]);
    ok(&g, TRANSFER_TO_HOST_2D, &[0, 0, 1, 1, 0, 0, 7, 0]);
    ok(&g, RESOURCE_FLUSH, &[0, 0, 1, 1, 7, 0]);
    assert_eq!(*g.d.gpu_display(0).unwrap().rgba, [3, 2, 1, 255]);
    wait(|| g.d.quiesce().is_ok());
    let mut bytes = vec![];
    g.d.save_to(&mut bytes).unwrap();
    g.d.load_from(1, &mut &bytes[..]).unwrap();
}
fn post(g: &Guest, i: u16, request: Vec<u8>) {
    let table = 0x30000 + 0x1000 * u64::from(i);
    g.desc(base(0) + u64::from(i) * 16, table, 32, 4, 0);
    g.put(table + 32, &request);
    g.desc(table, table + 32, request.len() as u32, 1, 1);
    g.desc(table + 16, table + 512, 512, 2, 0);
    g.post(0, i);
}
#[test]
fn nonblocking_notifications_and_reset_wait_for_worker() {
    for reset_during_work in [false, true] {
        let (g, c) = fake();
        g.start();
        c.blocked.store(true, SeqCst);
        post(&g, 0, create(1));
        g.kick(0);
        wait(|| c.entered.load(SeqCst));
        post(&g, 1, create(2));
        g.kick(0);
        assert_eq!(g.idx(used(0)), 0);
        if reset_during_work {
            g.d.reset().unwrap();
            assert_eq!(read(&g.d, 20, 1), 15);
            assert!(g.d.check_save_ready().is_err());
        }
        c.blocked.store(false, SeqCst);
        if reset_during_work {
            wait(|| read(&g.d, 20, 1) == 0);
            assert_eq!(g.idx(used(0)), 0);
            assert_eq!(g.get(0x30200, 24), [0; 24]);
            g.put(avail(0), &[0; 32]);
            g.start();
            expect(&g, create(1), OK_NODATA);
        } else {
            wait(|| g.idx(used(0)) == 2);
            assert_eq!(g.get(0x31200, 4), OK_NODATA.to_le_bytes());
        }
        drop(g);
        assert!(c.dropped.load(SeqCst));
    }
}
#[test]
fn bounded_fences_poll_without_kicks_and_keep_full_guest_ids() {
    let (g, c) = fake();
    g.start();
    for i in 0..8 {
        post(
            &g,
            i,
            fenced(cmd(GET_DISPLAY_INFO, 0, &[]), u64::MAX - u64::from(i)),
        );
    }
    g.kick(0);
    wait(|| c.tokens.lock().unwrap().len() == 8);
    assert_eq!(g.idx(used(0)), 0);
    assert!(g.d.quiesce().is_err());
    assert!(g.d.save_to(&mut vec![]).is_err());
    assert!(submit(&g, 1, &cmd(MOVE_CURSOR, 0, &[0, 7, 8, 0, 0, 0, 0, 0])).is_empty());
    assert_eq!(g.d.gpu_display(0).unwrap().cursor.x, 7);
    assert_eq!(g.idx(used(0)), 0);
    let tokens = c.tokens.lock().unwrap().clone();
    c.retired.lock().unwrap().push(tokens[3]);
    wait(|| g.idx(used(0)) == 4);
    for i in 0..4 {
        assert_eq!(g.get(0x30208 + 0x1000 * i, 8), (u64::MAX - i).to_le_bytes());
        post(&g, i as u16, fenced(cmd(GET_DISPLAY_INFO, 0, &[]), i));
    }
    g.kick(0);
    wait(|| c.tokens.lock().unwrap().len() == 12);
    let last = c.tokens.lock().unwrap()[11];
    c.retired.lock().unwrap().push(last);
    wait(|| g.idx(used(0)) == 12);
    assert_eq!(g.get(0x33208, 8), 3u64.to_le_bytes());
}
#[test]
fn stale_retirement_after_reset_does_not_complete_reused_head() {
    let (g, c) = fake();
    g.start();
    post(&g, 0, fenced(create(1), u64::MAX));
    post(&g, 1, fenced(create(2), u64::MAX - 1));
    g.kick(0);
    wait(|| c.tokens.lock().unwrap().len() == 2);
    reset(&g);
    post(&g, 0, fenced(create(1), 1 << 48));
    g.kick(0);
    wait(|| c.tokens.lock().unwrap().len() == 3);
    let tokens = c.tokens.lock().unwrap().clone();
    // A larger watermark from the old generation must also be ignored.
    assert!(tokens[1].token > tokens[2].token);
    c.retired.lock().unwrap().push(tokens[1]);
    wait(|| c.retired.lock().unwrap().is_empty());
    submit(&g, 1, &cmd(MOVE_CURSOR, 0, &[0; 8]));
    assert_eq!(g.idx(used(0)), 0);
    c.retired.lock().unwrap().push(tokens[2]);
    wait(|| g.idx(used(0)) == 1);
    assert_eq!(g.get(0x30200, 4), OK_NODATA.to_le_bytes());
    assert_eq!(g.get(0x30208, 8), (1u64 << 48).to_le_bytes());
}
#[test]
fn reset_generation_blocks_reused_renderer_token_until_current_retirement() {
    let (g, c) = fake();
    g.start();
    post(&g, 0, fenced(create(1), 41));
    g.kick(0);
    wait(|| c.tokens.lock().unwrap().len() == 1);
    reset(&g);
    post(&g, 0, fenced(create(1), 42));
    g.kick(0);
    wait(|| c.tokens.lock().unwrap().len() == 2);
    let tokens = c.tokens.lock().unwrap().clone();
    assert_eq!(tokens[0].token, tokens[1].token);
    assert_eq!(tokens[0].generation + 1, tokens[1].generation);
    c.retired.lock().unwrap().push(tokens[0]);
    wait(|| c.retired.lock().unwrap().is_empty());
    // A cursor completion in a later pass proves the stale poll was processed.
    submit(&g, 1, &cmd(MOVE_CURSOR, 0, &[0; 8]));
    assert_eq!(g.idx(used(0)), 0);
    assert_eq!(g.get(0x30200, 24), [0; 24]);
    c.retired.lock().unwrap().push(tokens[1]);
    wait(|| g.idx(used(0)) == 1);
    assert_eq!(g.get(0x30200, 4), OK_NODATA.to_le_bytes());
    assert_eq!(g.get(0x30208, 8), 42u64.to_le_bytes());
}

#[test]
fn wraparound_and_synchronous_followers_respect_fifo() {
    let mut f = FenceQueue::new(u32::MAX - 1);
    assert_eq!(f.push(u64::MAX, false).token, u32::MAX - 1);
    assert_eq!(f.push(1 << 60, true).token, u32::MAX);
    let zero = f.push(1, false);
    let one = f.push(2, false);
    assert_eq!((zero.token, one.token), (0, 1));
    assert_eq!(f.pop_signaled(), None);
    f.signal(zero);
    assert_eq!(f.pop_signaled(), Some(u64::MAX));
    assert_eq!(f.pop_signaled(), Some(1 << 60));
    assert_eq!(f.pop_signaled(), Some(1));
    assert_eq!(f.pop_signaled(), None);
    f.signal(one);
    assert_eq!(f.pop_signaled(), Some(2));
}
#[test]
fn panic_and_fatal_error_need_reset_and_drop_on_owner_thread() {
    for crash in [false, true] {
        let (g, c) = fake();
        g.start();
        c.crash.store(crash, SeqCst);
        c.fatal.store(!crash, SeqCst);
        post(&g, 0, create(1));
        g.kick(0);
        wait(|| read(&g.d, 20, 1) == 79);
        assert_eq!(g.idx(used(0)), 0);
        assert!(g.d.take_gpu_error().unwrap().is_some());
        assert_eq!(read(&g.d, ISR, 1), 3);
        c.crash.store(false, SeqCst);
        c.fatal.store(false, SeqCst);
        reset(&g);
        expect(&g, create(1), OK_NODATA);
        drop(g);
        assert!(c.dropped.load(SeqCst));
    }
}
