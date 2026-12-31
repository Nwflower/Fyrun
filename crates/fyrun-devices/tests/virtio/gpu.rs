use super::driver::*;
use super::support::*;
use gpu_proto::*;
use std::time::Duration;

fn soft(count: u32) -> Guest {
    Guest::new(|m, irq| VirtioPci::gpu(m, irq, 19, config(count)).unwrap())
}
#[test]
fn configuration_negotiation_and_edid() {
    for (name, kind) in [
        ("2d", GpuBackendKind::Soft2D),
        ("auto", GpuBackendKind::Auto),
        ("virgl", GpuBackendKind::Virgl),
    ] {
        assert_eq!(GpuBackendKind::parse(name).unwrap(), kind);
    }
    assert!(GpuBackendKind::parse("blob").is_err());
    for count in [0, 17] {
        assert!(VirtioPci::gpu(ram(), Arc::new(Irq::default()), 19, config(count)).is_err());
    }
    let g = soft(16);
    let d = &g.d;
    assert_eq!(d.slot() as u8, 9);
    assert_eq!(d.config_read(2, 2).unwrap(), 0x1050);
    assert_eq!(d.config_read(10, 2).unwrap(), 0x0380);
    assert_eq!(d.config_read(0x90, 4).unwrap(), 16);
    d.config_write(4, 2, 6).unwrap();
    assert_eq!(read(d, 24, 2), 64);
    write(d, 20, 1, 0);
    wait(|| read(d, 20, 1) == 0);
    write(d, 22, 2, 1);
    write(d, 24, 2, 32);
    assert_eq!(read(d, 24, 2), 16);
    assert_eq!(read(d, DEVICE + 8, 8), 16);
    assert_eq!(
        d.offered_features(),
        VERSION_1 | INDIRECT_DESC | EVENT_IDX | EDID | RESOURCE_UUID
    );
    setup(d, VERSION_1);
    expect(&g, cmd(GET_EDID, 0, &[0, 0]), INVALID_PARAMETER);
    expect(&g, cmd(RESOURCE_ASSIGN_UUID, 0, &[1, 0]), INVALID_PARAMETER);
    expect(&g, cmd(SUBMIT_3D, 1, &[0, 0]), UNSPEC);
    reset(&g);
    let modes = expect(&g, cmd(GET_DISPLAY_INFO, 0, &[]), OK_DISPLAY_INFO);
    assert_eq!(modes, words(&[0, 0, 640, 480, 1, 0]).repeat(16));
    let data = expect(&g, cmd(GET_EDID, 0, &[15, 0]), OK_EDID);
    assert_eq!(data.len(), 1032);
    assert_eq!(data[..8], words(&[128, 0]));
    assert_eq!(data[8..16], [0, 255, 255, 255, 255, 255, 255, 0]);
    assert_eq!(data[8..136].iter().copied().fold(0u8, u8::wrapping_add), 0);
    expect(&g, cmd(GET_EDID, 0, &[16, 0]), INVALID_SCANOUT);
    for op in [0x10c, 0x10d, 0x208, 0x209, 0xffff] {
        expect(&g, cmd(op, 0, &[]), INVALID_PARAMETER);
    }
    let mut bad = cmd(GET_DISPLAY_INFO, 0, &[]);
    bad[4] = 2;
    expect(&g, bad, INVALID_PARAMETER);
    expect(&g, vec![0; 9], INVALID_PARAMETER);
}
#[test]
fn formats_scattered_backing_png_and_immutable_snapshots() {
    let g = soft(1);
    g.start();
    for (format, expected) in [
        (1, [3, 2, 1, 4]),
        (2, [3, 2, 1, 255]),
        (3, [2, 3, 4, 1]),
        (4, [2, 3, 4, 255]),
        (67, [1, 2, 3, 4]),
        (68, [4, 3, 2, 255]),
        (121, [4, 3, 2, 1]),
        (134, [1, 2, 3, 255]),
    ] {
        ok(&g, RESOURCE_CREATE_2D, &[1, format, 2, 2]);
        ok(
            &g,
            RESOURCE_ATTACH_BACKING,
            &[1, 2, 0x5000, 0, 3, 0, 0x6000, 0, 13, 0],
        );
        g.put(0x5000, &[1, 2, 3]);
        g.put(0x6000, &[1, 2, 3, 4].repeat(4)[3..]);
        ok(&g, SET_SCANOUT, &[0, 0, 2, 2, 0, 1]);
        ok(&g, TRANSFER_TO_HOST_2D, &[0, 0, 2, 2, 0, 0, 1, 0]);
        let flush = cmd(RESOURCE_FLUSH, 0, &[0, 0, 2, 2, 1, 0]);
        expect(&g, fenced(flush.clone(), u64::MAX - 1), OK_NODATA);
        let frame = g.d.gpu_display(0).unwrap();
        assert_eq!(*frame.rgba, expected.repeat(4));
        let png = frame.encode_png().unwrap();
        assert_eq!(&png[..8], b"\x89PNG\r\n\x1a\n");
        assert_eq!(&png[16..24], &[0, 0, 0, 2, 0, 0, 0, 2]);
        assert_eq!(&png[png.len() - 8..png.len() - 4], b"IEND");
        g.put(0x5000, &[9; 3]);
        g.put(0x6000, &[9; 13]);
        ok(&g, TRANSFER_TO_HOST_2D, &[0, 0, 2, 2, 0, 0, 1, 0]);
        expect(&g, flush, OK_NODATA);
        assert_eq!(*frame.rgba, expected.repeat(4));
        assert_eq!(g.d.gpu_display(0).unwrap().rgba[0], 9);
        ok(&g, RESOURCE_DETACH_BACKING, &[1, 0]);
        expect(
            &g,
            cmd(TRANSFER_TO_HOST_2D, 0, &[0, 0, 2, 2, 0, 0, 1, 0]),
            INVALID_PARAMETER,
        );
        ok(&g, RESOURCE_UNREF, &[1, 0]);
        assert!(!g.d.gpu_display(0).unwrap().active);
    }
}
#[test]
fn sixteen_scanouts_crop_flush_and_unref() {
    let g = soft(16);
    g.start();
    ok(&g, RESOURCE_CREATE_2D, &[7, 67, 16, 2]);
    ok(&g, RESOURCE_ATTACH_BACKING, &[7, 1, 0x5000, 0, 128, 0]);
    g.put(0x5000, &(0..128).collect::<Vec<u8>>());
    ok(&g, TRANSFER_TO_HOST_2D, &[0, 0, 16, 2, 0, 0, 7, 0]);
    for i in 0..16 {
        ok(&g, SET_SCANOUT, &[i, 1, 1, 1, i, 7]);
    }
    ok(&g, RESOURCE_FLUSH, &[0, 0, 16, 2, 7, 0]);
    ok(&g, RESOURCE_FLUSH, &[0, 1, 1, 1, 7, 0]);
    for i in 0..16 {
        let frame = g.d.gpu_display(i).unwrap();
        assert_eq!(frame.rgba[0], 64 + 4 * i as u8);
        assert_eq!(frame.frame_count, 1 + u64::from(i == 0));
    }
    expect(
        &g,
        cmd(SET_SCANOUT, 0, &[u32::MAX, 0, 2, 1, 0, 7]),
        INVALID_PARAMETER,
    );
    expect(
        &g,
        cmd(RESOURCE_CREATE_2D, 0, &[7, 67, 1, 1]),
        INVALID_RESOURCE,
    );
    expect(
        &g,
        cmd(RESOURCE_CREATE_2D, 0, &[8, 5, 1, 1]),
        INVALID_PARAMETER,
    );
    ok(&g, RESOURCE_UNREF, &[7, 0]);
    for i in 0..16 {
        assert!(!g.d.gpu_display(i).unwrap().active);
    }
}
fn save(g: &Guest) -> Vec<u8> {
    let mut b = vec![];
    g.d.save_to(&mut b).unwrap();
    b
}
fn repair(b: &mut [u8]) {
    let (body, end) = b.split_at_mut(b.len() - 4);
    let sum = body.iter().fold(2166136261u32, |a, b| {
        (a ^ u32::from(*b)).wrapping_mul(16777619)
    });
    end.copy_from_slice(&sum.to_le_bytes());
}
#[test]
fn vmstate_preserves_unflushed_pixels_cursor_uuid_and_rolls_back() {
    let g = soft(2);
    g.start();
    ok(&g, RESOURCE_CREATE_2D, &[9, 1, 64, 64]);
    ok(&g, RESOURCE_CREATE_2D, &[1, 67, 1, 1]);
    ok(&g, RESOURCE_ATTACH_BACKING, &[1, 1, 0x5000, 0, 4, 0]);
    ok(&g, SET_SCANOUT, &[0, 0, 1, 1, 1, 1]);
    ok(&g, RESOURCE_FLUSH, &[0, 0, 1, 1, 1, 0]);
    g.put(0x5000, &[1, 2, 3, 4]);
    ok(&g, TRANSFER_TO_HOST_2D, &[0, 0, 1, 1, 0, 0, 1, 0]);
    let uuid = expect(&g, cmd(RESOURCE_ASSIGN_UUID, 0, &[1, 0]), OK_RESOURCE_UUID);
    assert_eq!(uuid.len(), 16);
    for (op, x) in [(UPDATE_CURSOR, 10), (MOVE_CURSOR, 20)] {
        assert!(submit(&g, 1, &cmd(op, 0, &[1, x, 2, 0, 9, 3, 4, 0])).is_empty());
    }
    let old = g.d.gpu_display(1).unwrap();
    assert_eq!(
        old.cursor,
        GpuCursor {
            x: 20,
            y: 2,
            resource: 9,
            hot_x: 3,
            hot_y: 4
        }
    );
    g.d.gpu_display_changed().unwrap();
    wait(|| g.d.quiesce().is_ok());
    let bytes = save(&g);
    let marker = bytes.windows(4).position(|s| s == b"2D01").unwrap();
    assert_eq!(bytes[marker + 8..marker + 12], 1u32.to_le_bytes());
    let h = soft(2);
    h.d.quiesce().unwrap();
    h.d.load_from(1, &mut &bytes[..]).unwrap();
    assert_eq!(save(&h), bytes);
    for pos in [marker + 8, marker + 28, bytes.len() - 25] {
        let mut bad = bytes.clone();
        bad[pos..pos + 4].fill(255);
        repair(&mut bad);
        assert!(h.d.load_from(1, &mut &bad[..]).is_err(), "{pos}");
        assert_eq!(save(&h), bytes);
        assert_eq!(h.d.gpu_display(1).unwrap(), old);
    }
    assert!(h.d.load_from(1, &mut &bytes[..bytes.len() - 1]).is_err());
    let mut corrupt = bytes.clone();
    corrupt[0] ^= 1;
    assert!(h.d.load_from(1, &mut &corrupt[..]).is_err());
    assert_eq!(save(&h), bytes);
    assert!(h.d.load_from(2, &mut &bytes[..]).is_err());
    for i in 0..2 {
        h.put(avail(i), &g.get(avail(i), 32));
        h.put(used(i), &g.get(used(i), 72));
    }
    h.d.resume().unwrap();
    assert_eq!(read(&h.d, DEVICE, 4), 1);
    assert_eq!(
        expect(&h, cmd(RESOURCE_ASSIGN_UUID, 0, &[1, 0]), OK_RESOURCE_UUID),
        uuid
    );
    ok(&h, RESOURCE_FLUSH, &[0, 0, 1, 1, 1, 0]);
    assert_eq!(*h.d.gpu_display(1).unwrap().rgba, [1, 2, 3, 4]);
    h.put(0x5000, &[8; 4]);
    ok(&h, TRANSFER_TO_HOST_2D, &[0, 0, 1, 1, 0, 0, 1, 0]);
    ok(&h, RESOURCE_FLUSH, &[0, 0, 1, 1, 1, 0]);
    assert_eq!(*h.d.gpu_display(1).unwrap().rgba, [8; 4]);
}
#[test]
fn msix_per_queue_display_change_mask_coalescing_and_w1c() {
    let g = soft(1);
    setup(&g.d, VERSION_1);
    let d = &g.d;
    for i in 0..3 {
        write(d, TABLE + 16 * i, 8, 0xfee00000);
        write(d, TABLE + 16 * i + 8, 4, 40 + i);
        if i < 2 {
            write(d, 22, 2, i);
            write(d, 26, 2, i);
        }
    }
    write(d, 16, 2, 2);
    d.config_write(0x42, 2, 0xc000).unwrap();
    for _ in 0..2 {
        d.gpu_display_changed().unwrap();
        expect(&g, cmd(GET_DISPLAY_INFO, 0, &[]), OK_DISPLAY_INFO);
        submit(&g, 1, &cmd(MOVE_CURSOR, 0, &[0; 8]));
    }
    wait(|| read(d, PBA, 8) == 7);
    assert_eq!(read(d, DEVICE, 4), 1);
    write(d, DEVICE + 4, 4, 2);
    assert_eq!(read(d, DEVICE, 4), 1);
    write(d, DEVICE + 4, 4, 1);
    assert_eq!(read(d, DEVICE, 4), 0);
    d.config_write(0x42, 2, 0x8000).unwrap();
    assert_eq!(
        g.irq
            .msgs
            .lock()
            .unwrap()
            .iter()
            .map(|m| m.data)
            .collect::<Vec<_>>(),
        [40, 41, 42]
    );
}
#[test]
fn indirect_limit_cycles_nesting_and_byte_cap() {
    for case in 0..5 {
        let g = soft(1);
        g.start();
        let base_table = 0x40000;
        g.desc(
            base(0),
            base_table,
            if case == 1 { 4097 * 16 } else { 4096 * 16 },
            4,
            0,
        );
        g.put(0x8000, &cmd(GET_DISPLAY_INFO, 0, &[]));
        g.desc(base_table, 0x8000, 24, 1, 4095);
        let last = base_table + 4095 * 16;
        match case {
            2 => g.desc(last, 0x9000, 32, 1, 0),
            3 => g.desc(last, 0x9000, 32, 4, 0),
            4 => g.desc(last, 0x9000, GPU_MAX_BYTES as u32, 2, 0),
            _ => g.desc(last, 0x9000, 408, 2, 0),
        }
        g.post(0, 0);
        g.kick(0);
        if case == 0 {
            wait(|| g.idx(used(0)) == 1);
            assert_eq!(g.get(0x9000, 4), OK_DISPLAY_INFO.to_le_bytes());
        } else {
            wait(|| read(&g.d, 20, 1) == 79);
            assert_eq!(g.idx(used(0)), 0);
        }
    }
}
#[test]
fn drop_joins_worker_and_releases_pins() {
    let g = soft(1);
    g.start();
    ok(&g, RESOURCE_CREATE_2D, &[1, 1, 1, 1]);
    ok(&g, RESOURCE_ATTACH_BACKING, &[1, 1, 0x5000, 0, 4, 0]);
    wait(|| g.d.quiesce().is_ok());
    let mem = g.m.clone();
    let id = mem.acquire_lease(Gpa(0x5000), 4).unwrap().region_id();
    assert!(mem.unmap_region_and_wait(id, Duration::ZERO).is_err());
    drop(g);
    mem.unmap_region_and_wait(id, Duration::from_secs(1))
        .unwrap();
}

#[test]
fn gpu_accepts_full_64_mib_aggregate_in_indirect_writable_segments() {
    let g = soft(1);
    g.start();
    g.put(0x8000, &cmd(GET_DISPLAY_INFO, 0, &[]));
    g.desc(base(0), 0x4000, 129 * 16, 4, 0);
    g.desc(0x4000, 0x8000, 24, 1, 1);
    for i in 1..=128u16 {
        let last = i == 128;
        let len = (1 << 19) - if last { 24 } else { 0 };
        g.desc(
            0x4000 + 16 * u64::from(i),
            0x20000,
            len,
            if last { 2 } else { 3 },
            i + 1,
        );
    }
    g.post(0, 0);
    g.kick(0);
    wait(|| g.idx(used(0)) == 1);
    assert_eq!(g.get(0x20000, 4), OK_DISPLAY_INFO.to_le_bytes());
}

#[test]
fn resource_and_scanout_budgets_recover_after_unref() {
    let g = soft(3);
    g.start();
    for i in 1..=2 {
        ok(&g, RESOURCE_CREATE_2D, &[i, 1, 4096, 4096]);
        ok(&g, SET_SCANOUT, &[0, 0, 4096, 4096, i - 1, i]);
    }
    expect(&g, cmd(RESOURCE_CREATE_2D, 0, &[3, 1, 1, 1]), OUT_OF_MEMORY);
    expect(&g, cmd(SET_SCANOUT, 0, &[0, 0, 1, 1, 2, 1]), OUT_OF_MEMORY);
    ok(&g, RESOURCE_UNREF, &[1, 0]);
    ok(&g, RESOURCE_CREATE_2D, &[3, 1, 1, 1]);
    ok(&g, SET_SCANOUT, &[0, 0, 1, 1, 2, 3]);
    expect(
        &g,
        cmd(
            RESOURCE_ATTACH_BACKING,
            0,
            &[3, 1, u32::MAX, u32::MAX, 4, 0],
        ),
        INVALID_PARAMETER,
    );
    expect(
        &g,
        cmd(RESOURCE_ATTACH_BACKING, 0, &[3, 1, 0x100000, 0, 4, 0]),
        INVALID_PARAMETER,
    );
    ok(&g, RESOURCE_ATTACH_BACKING, &[3, 1, 0x8000, 0, 4, 0]);
    expect(
        &g,
        cmd(
            TRANSFER_TO_HOST_2D,
            0,
            &[0, 0, 1, 1, u32::MAX, u32::MAX, 3, 0],
        ),
        INVALID_PARAMETER,
    );
}
