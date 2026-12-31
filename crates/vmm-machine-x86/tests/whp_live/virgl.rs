use crate::common::virgl_rig::*;
use vmm_contracts::Gpa;
use vmm_devices::virtio::{gpu_proto::*, *};
const RESOURCE_FLAG_Y_0_TOP: u32 = 1;
const W: u32 = 64;
const H: u32 = 48;
const BACKING: u64 = 0x20_0000;
const PIPE_FORMAT_B8G8R8A8: u32 = 1;
/// RENDER_TARGET | SAMPLER_VIEW | SCANOUT
const BIND: u32 = (1 << 1) | (1 << 3) | (1 << 18);

fn attach_scattered_backing(rig: &mut Rig, res: u32) {
    // Two segments with a gap, split in the middle of a row.
    let first = 1000 * 4;
    let total = u64::from(W * H * 4);
    let second = BACKING + 0x10_0000;
    let mut table = Vec::new();
    for (addr, len) in [(BACKING, first), (second, total - first)] {
        table.extend_from_slice(&addr.to_le_bytes());
        table.extend_from_slice(&len.to_le_bytes());
    }
    let attach = cmd_with_payload(RESOURCE_ATTACH_BACKING, 0, &[res, 2], &table);
    rig.expect(&attach, OK_NODATA);
}

fn backing_pixel(x: u32, y: u32) -> u64 {
    let off = u64::from((y * W + x) * 4);
    if off < 4000 {
        BACKING + off
    } else {
        BACKING + 0x10_0000 + off - 4000
    }
}

/// Command stream clearing `res` to RGB (0, 0.5, 1) from sub-context 1, as Mesa does.
fn clear_stream(res: u32) -> Vec<u8> {
    let op = |code: u32, obj: u32, len: u32| code | (obj << 8) | (len << 16);
    let words = [
        op(29, 0, 1), // CREATE_SUB_CTX
        1,
        op(28, 0, 1), // SET_SUB_CTX
        1,
        op(1, 8, 5), // CREATE_OBJECT(SURFACE): handle, resource, format, level, layers
        7,
        res,
        PIPE_FORMAT_B8G8R8A8,
        0,
        0,
        op(5, 0, 3), // SET_FRAMEBUFFER_STATE: nr_cbufs, zsurf, cbuf0
        1,
        0,
        7,
        op(7, 0, 8), // CLEAR: COLOR0, rgba, depth (f64), stencil
        1 << 2,
        0f32.to_bits(),
        0.5f32.to_bits(),
        1f32.to_bits(),
        0f32.to_bits(),
        0,
        0,
        0,
    ];
    words.iter().flat_map(|w| w.to_le_bytes()).collect()
}

fn assert_rgb(frame: &GpuDisplay, x: u32, y: u32, rgb: [u8; 3], what: &str) {
    let off = ((y * frame.width + x) * 4) as usize;
    let px = &frame.rgba[off..off + 4];
    let close = px.iter().zip(rgb).all(|(a, b)| a.abs_diff(b) <= 1);
    assert!(close && px[3] == 0xFF, "{what}: pixel ({x},{y}) is {px:?}");
}

/// Renders with SUBMIT_3D, uploads a red block to the guest's top-left corner and checks that
/// scanout and transfers agree on orientation.
fn render_and_check(rig: &mut Rig, ctx: u32, res: u32, flags: u32) {
    const RED: [u8; 3] = [255, 0, 0];
    const CLEAR: [u8; 3] = [0, 128, 255];
    let ok = OK_NODATA;
    let create = [
        res,
        2,
        PIPE_FORMAT_B8G8R8A8,
        BIND,
        W,
        H,
        1,
        1,
        0,
        0,
        flags,
        0,
    ];
    rig.expect(&cmd(RESOURCE_CREATE_3D, 0, &create), ok);
    attach_scattered_backing(rig, res);
    rig.expect(&cmd(CTX_ATTACH_RESOURCE, ctx, &[res, 0]), ok);

    let stream = clear_stream(res);
    let submit = cmd_with_payload(SUBMIT_3D, ctx, &[stream.len() as u32, 0], &stream);
    rig.expect_fenced(&submit, 0xAABB_CCDD_0000_0000 | u64::from(res), ok);

    for y in 0..H {
        for x in 0..W {
            rig.mem
                .write_gpa(Gpa(backing_pixel(x, y)), &[0, 0, 0xFF, 0xFF])
                .unwrap();
        }
    }
    // box (0,0,0) 8x4x1, offset 0, resource, level 0, row stride, layer stride
    let upload = [0, 0, 0, 8, 4, 1, 0, 0, res, 0, W * 4, 0];
    rig.expect(&cmd(TRANSFER_TO_HOST_3D, ctx, &upload), ok);

    rig.expect(&cmd(SET_SCANOUT, 0, &[0, 0, W, H, 0, res]), ok);
    let flush = cmd(RESOURCE_FLUSH, 0, &[0, 0, W, H, res, 0]);
    let frames = rig.frame_count();
    rig.expect_fenced(&flush, 1 << 40, ok);
    let frame = rig.wait_frame(frames + 1);
    assert_eq!((frame.width, frame.height), (W, H));
    let what = format!("flags {flags}");
    assert_rgb(&frame, 0, 0, RED, &what);
    assert_rgb(&frame, 7, 3, RED, &what);
    assert_rgb(&frame, 8, 0, CLEAR, &what);
    assert_rgb(&frame, 0, 4, CLEAR, &what);
    assert_rgb(&frame, 0, H - 1, CLEAR, &what);

    // A sub-rectangle scanout starting inside the red block.
    let part = [4, 2, 16, 8, 0, res];
    rig.expect(&cmd(SET_SCANOUT, 0, &part), ok);
    rig.expect(&flush, ok);
    let frame = rig.wait_frame(frames + 2);
    assert_eq!((frame.width, frame.height), (16, 8));
    assert_rgb(&frame, 0, 0, RED, &what);
    assert_rgb(&frame, 3, 1, RED, &what);
    assert_rgb(&frame, 0, 2, CLEAR, &what);
    assert_rgb(&frame, 4, 0, CLEAR, &what);

    // Read the texture back into guest memory.
    let whole = [0, 0, 0, W, H, 1, 0, 0, res, 0, W * 4, 0];
    rig.expect(&cmd(TRANSFER_FROM_HOST_3D, ctx, &whole), ok);
    let mut px = [0u8; 4];
    rig.mem.read_gpa(Gpa(backing_pixel(0, 0)), &mut px).unwrap();
    assert_eq!(px[..3], [0, 0, 255], "{what}: read back BGRA");
    rig.mem
        .read_gpa(Gpa(backing_pixel(0, H - 1)), &mut px)
        .unwrap();
    assert!(px[0] == 255 && px[1].abs_diff(128) <= 1 && px[2] == 0);
}

fn check_buffer_scanout(rig: &Rig) {
    const PIPE_BUFFER: u32 = 0;
    let id = 20;
    let buffer = [id, PIPE_BUFFER, 64, 1 << 4, 64, 1, 1, 1, 0, 0, 0, 0];
    rig.expect(&cmd(RESOURCE_CREATE_3D, 0, &buffer), OK_NODATA);
    let backing = [id, 1, BACKING as u32, 0, 64, 0];
    rig.expect(&cmd(RESOURCE_ATTACH_BACKING, 0, &backing), OK_NODATA);
    rig.expect(&cmd(SET_SCANOUT, 0, &[0, 0, 64, 1, 0, id]), OK_NODATA);
    let flush = cmd(RESOURCE_FLUSH, 0, &[0, 0, 64, 1, id, 0]);
    for _ in 0..4 {
        rig.expect(&flush, UNSPEC);
        assert!(rig.gpu.take_gpu_error().unwrap().is_none());
    }
    rig.expect(&cmd(RESOURCE_UNREF, 0, &[id, 0]), OK_NODATA);
    eprintln!("PIPE_BUFFER flush returned UNSPEC four times, no GPU error, unref succeeded");

    // A volume texture reaches the GL framebuffer path, but cannot be
    // attached as GL_TEXTURE_2D. Exercise cleanup beyond the three PBOs.
    const PIPE_TEXTURE_3D: u32 = 3;
    let volume = [
        id,
        PIPE_TEXTURE_3D,
        PIPE_FORMAT_B8G8R8A8,
        1 << 3,
        64,
        1,
        2,
        1,
        0,
        0,
        0,
        0,
    ];
    rig.expect(&cmd(RESOURCE_CREATE_3D, 0, &volume), OK_NODATA);
    rig.expect(&cmd(SET_SCANOUT, 0, &[0, 0, 64, 1, 0, id]), OK_NODATA);
    for _ in 0..4 {
        rig.expect(&flush, UNSPEC);
        assert!(rig.gpu.take_gpu_error().unwrap().is_none());
    }
    rig.expect(&cmd(RESOURCE_UNREF, 0, &[id, 0]), OK_NODATA);
}

fn check_cursor(rig: &Rig) {
    let id = 21;
    let texture = [id, 2, PIPE_FORMAT_B8G8R8A8, BIND, 64, 64, 1, 1, 0, 0, 0, 0];
    rig.expect(&cmd(RESOURCE_CREATE_3D, 0, &texture), OK_NODATA);
    let update = cmd(UPDATE_CURSOR, 0, &[0, 10, 11, 0, id, 2, 3, 0]);
    let cursor = GpuCursor {
        x: 10,
        y: 11,
        resource: id,
        hot_x: 2,
        hot_y: 3,
    };
    assert_eq!(rig.cursor(&update), cursor);
    let movement = cmd(MOVE_CURSOR, 0, &[0, 30, 31, 0, 0, 0, 0, 0]);
    assert_eq!(
        rig.cursor(&movement),
        GpuCursor {
            x: 30,
            y: 31,
            ..cursor
        }
    );
    rig.expect(&cmd(RESOURCE_UNREF, 0, &[id, 0]), OK_NODATA);
    assert_eq!(rig.gpu.gpu_display(0).unwrap().cursor, GpuCursor::default());
    assert!(rig.gpu.take_gpu_error().unwrap().is_none());
    eprintln!("3D cursor update, move and unref succeeded on the same GPU");
}

#[test]
fn virgl_renders_3d_scanout_through_the_pci_transport() {
    let mut rig = match Rig::new(640, 480, GpuBackendKind::Virgl) {
        Ok(rig) => rig,
        Err(e) if e.to_string().contains("cannot load libvirglrenderer-1.dll") => {
            eprintln!("UNCOVERED_PLATFORM: {e}");
            return;
        }
        Err(e) => panic!("libvirglrenderer-1.dll is present but unusable: {e}"),
    };
    // The renderer is process-global. A concurrent Auto machine falls back
    // without disturbing the live worker. Forced VirGL must surface the error.
    let fallback = Rig::new(640, 480, GpuBackendKind::Auto).unwrap();
    assert_eq!(fallback.gpu.gpu_backend_name().unwrap(), "2d");
    assert!(Rig::new(640, 480, GpuBackendKind::Virgl).is_err());
    drop(fallback);
    let ok = OK_NODATA;
    assert_eq!(rig.gpu.offered_features() & VIRGL, 1);

    for (index, id) in [(0, CAPSET_VIRGL), (1, CAPSET_VIRGL2)] {
        let info = rig.expect(&cmd(GET_CAPSET_INFO, 0, &[index, 0]), OK_CAPSET_INFO);
        assert_eq!(req_u32(&info, 24), id);
        let (version, size) = (req_u32(&info, 28), req_u32(&info, 32));
        let caps = rig.expect(&cmd(GET_CAPSET, 0, &[id, version]), OK_CAPSET);
        assert_eq!(caps.len(), 24 + size as usize);
        assert!(caps[24..].iter().any(|&b| b != 0));
    }

    check_buffer_scanout(&rig);
    check_cursor(&rig);
    let create_ctx = |id| cmd(CTX_CREATE, id, &[0; 18]);
    // Destroying the first context must not break the share group of later ones.
    rig.expect(&create_ctx(1), ok);
    rig.expect(&cmd(CTX_DESTROY, 1, &[]), ok);
    rig.expect(&create_ctx(2), ok);
    assert!(rig.ready().unwrap_err().to_string().contains("live 3D"));
    render_and_check(&mut rig, 2, 10, 0);
    rig.expect(&create_ctx(3), ok);
    rig.expect(&cmd(CTX_DESTROY, 2, &[]), ok);
    render_and_check(&mut rig, 3, 11, RESOURCE_FLAG_Y_0_TOP);

    // Errors are reported and leave the device usable.
    rig.expect(&cmd(SUBMIT_3D, 9, &[0, 0]), INVALID_CONTEXT);
    rig.expect(
        &cmd(RESOURCE_FLUSH, 0, &[0, 0, W, H, 99, 0]),
        INVALID_RESOURCE,
    );

    // After reset a portable 2D resource can reuse the old 3D ID.
    rig.reset_and_reactivate();
    rig.expect(
        &cmd(RESOURCE_CREATE_2D, 0, &[10, PIPE_FORMAT_B8G8R8A8, W, H]),
        ok,
    );
    attach_scattered_backing(&mut rig, 10);
    rig.mem
        .write_gpa(Gpa(backing_pixel(5, 0)), &[0x10, 0x20, 0x30, 0])
        .unwrap();
    rig.expect(&cmd(SET_SCANOUT, 0, &[0, 0, W, H, 0, 10]), ok);
    rig.expect(&cmd(TRANSFER_TO_HOST_2D, 0, &[0, 0, W, H, 0, 0, 10, 0]), ok);
    let frames = rig.frame_count();
    rig.expect(&cmd(RESOURCE_FLUSH, 0, &[0, 0, W, H, 10, 0]), ok);
    let frame = rig.wait_frame(frames + 1);
    assert_rgb(&frame, 5, 0, [0x30, 0x20, 0x10], "2D");
    rig.ready().unwrap();
    let mut saved = std::io::Cursor::new(Vec::new());
    rig.machine.save(&mut saved).unwrap();
    saved.set_position(0);
    rig.machine.restore(&mut saved).unwrap();
    assert_rgb(
        &rig.wait_frame(frames + 1),
        5,
        0,
        [0x30, 0x20, 0x10],
        "restored",
    );
    rig.expect(&create_ctx(1), ok);
    render_and_check(&mut rig, 1, 12, 0);
    rig.expect(&cmd(RESOURCE_UNREF, 0, &[12, 0]), ok);
    drop(rig);

    // The process-global renderer can be started again on another thread.
    let mut rig = Rig::new(640, 480, GpuBackendKind::Virgl).expect("second instance");
    rig.expect(&create_ctx(1), ok);
    render_and_check(&mut rig, 1, 1, 0);
}
