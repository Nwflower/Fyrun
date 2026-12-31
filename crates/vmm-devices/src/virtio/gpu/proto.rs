//! VirtIO 1.2 section 5.7. All offsets below are little-endian.
use super::*;
use GpuBackendError::{Fatal, Guest};

pub const VIRGL: u64 = 1;
pub const EDID: u64 = 2;
pub const RESOURCE_UUID: u64 = 4;
pub const FENCE: u32 = 1;
pub const GET_DISPLAY_INFO: u32 = 0x100;
pub const RESOURCE_CREATE_2D: u32 = 0x101;
pub const RESOURCE_UNREF: u32 = 0x102;
pub const SET_SCANOUT: u32 = 0x103;
pub const RESOURCE_FLUSH: u32 = 0x104;
pub const TRANSFER_TO_HOST_2D: u32 = 0x105;
pub const RESOURCE_ATTACH_BACKING: u32 = 0x106;
pub const RESOURCE_DETACH_BACKING: u32 = 0x107;
pub const GET_CAPSET_INFO: u32 = 0x108;
pub const GET_CAPSET: u32 = 0x109;
pub const GET_EDID: u32 = 0x10a;
pub const RESOURCE_ASSIGN_UUID: u32 = 0x10b;
pub const CTX_CREATE: u32 = 0x200;
pub const CTX_DESTROY: u32 = 0x201;
pub const CTX_ATTACH_RESOURCE: u32 = 0x202;
pub const CTX_DETACH_RESOURCE: u32 = 0x203;
pub const RESOURCE_CREATE_3D: u32 = 0x204;
pub const TRANSFER_TO_HOST_3D: u32 = 0x205;
pub const TRANSFER_FROM_HOST_3D: u32 = 0x206;
pub const SUBMIT_3D: u32 = 0x207;
pub const UPDATE_CURSOR: u32 = 0x300;
pub const MOVE_CURSOR: u32 = 0x301;
pub const OK_NODATA: u32 = 0x1100;
pub const OK_DISPLAY_INFO: u32 = 0x1101;
pub const OK_CAPSET_INFO: u32 = 0x1102;
pub const OK_CAPSET: u32 = 0x1103;
pub const OK_EDID: u32 = 0x1104;
pub const OK_RESOURCE_UUID: u32 = 0x1105;
pub const UNSPEC: u32 = 0x1200;
pub const OUT_OF_MEMORY: u32 = 0x1201;
pub const INVALID_SCANOUT: u32 = 0x1202;
pub const INVALID_RESOURCE: u32 = 0x1203;
pub const INVALID_CONTEXT: u32 = 0x1204;
pub const INVALID_PARAMETER: u32 = 0x1205;
pub(super) const MAX_ENTRIES: usize = 16384;
pub(super) const BAD: GpuBackendError = Guest(INVALID_PARAMETER);

fn words(ws: &[u32]) -> Vec<u8> {
    ws.iter().flat_map(|w| w.to_le_bytes()).collect()
}

pub(super) fn process(
    b: &mut dyn VirtioGpuBackend,
    g: &Info,
    d: &Dma,
    q: usize,
    c: &Chain,
) -> Result<(Vec<u8>, bool)> {
    let req = &c.input;
    let fenced = req.len() >= 24 && le32(&req[4..]) & FENCE != 0;
    if q == 0 && c.capacity < 24 {
        return Err(fault("short GPU response buffer"));
    }
    let resp = match dispatch(b, g, d, q, req) {
        Ok(r) => r,
        Err(Guest(code)) => GpuResponse {
            code,
            payload: vec![],
        },
        Err(Fatal(e)) => return Err(e),
    };
    let fence = fenced && resp.code < UNSPEC;
    if q == 1 {
        return Ok((vec![], fence));
    }
    let mut out = vec![0; 24];
    if fenced {
        out[4] = 1;
        out[8..20].copy_from_slice(&req[8..20]);
    }
    let code = if resp.payload.len() > c.capacity - 24 {
        INVALID_PARAMETER
    } else {
        out.extend(resp.payload);
        resp.code
    };
    out[..4].copy_from_slice(&code.to_le_bytes());
    Ok((out, fence))
}

fn dispatch(
    b: &mut dyn VirtioGpuBackend,
    g: &Info,
    d: &Dma,
    q: usize,
    r: &[u8],
) -> GpuResult<GpuResponse> {
    use GpuCommand::*;
    if r.len() < 24 || le32(&r[4..]) & !FENCE != 0 {
        return Err(BAD);
    }
    let op = le32(r);
    let ctx = le32(&r[16..]);
    if (q == 1) != matches!(op, UPDATE_CURSOR | MOVE_CURSOR) {
        return Err(BAD);
    }
    if op == CTX_CREATE && r.len() >= 32 && le32(&r[28..]) != 0 {
        return Err(BAD);
    }
    if matches!(op, GET_CAPSET_INFO | GET_CAPSET | CTX_CREATE..=SUBMIT_3D)
        && d.features & VIRGL == 0
    {
        return Err(Guest(UNSPEC));
    }
    let p = &r[24..];
    let w = |i: usize| le32(&p[i * 4..]);
    let rect = || GpuRect {
        x: w(0),
        y: w(1),
        width: w(2),
        height: w(3),
    };
    let reply = |code, payload| Ok(GpuResponse { code, payload });
    let scanout = |i| {
        if i < g.display.scanouts {
            Ok(i)
        } else {
            Err(Guest(INVALID_SCANOUT))
        }
    };
    let cmd = match (op, p.len()) {
        (GET_DISPLAY_INFO, 0) => {
            let mut data = vec![0; 384];
            for mode in data
                .as_chunks_mut::<24>()
                .0
                .iter_mut()
                .take(g.display.scanouts as usize)
            {
                mode.copy_from_slice(&words(&[0, 0, g.display.width, g.display.height, 1, 0]));
            }
            return reply(OK_DISPLAY_INFO, data);
        }
        (GET_CAPSET_INFO, 8) => {
            let info = g.capsets.get(w(0) as usize).ok_or(BAD)?;
            return reply(
                OK_CAPSET_INFO,
                words(&[info.id, info.max_version, info.max_size, 0]),
            );
        }
        (GET_CAPSET, 8) => {
            let info = g
                .capsets
                .iter()
                .find(|c| c.id == w(0) && w(1) <= c.max_version)
                .ok_or(BAD)?;
            let data = b.capset(w(0), w(1))?;
            if data.len() > info.max_size as usize {
                return Err(Fatal(fault("oversized GPU capset")));
            }
            return reply(OK_CAPSET, data);
        }
        (GET_EDID, 8) if d.features & EDID != 0 => {
            let data = b.edid(scanout(w(0))?)?;
            if data.is_empty() || data.len() > 1024 || !data.len().is_multiple_of(128) {
                return Err(Fatal(fault("bad EDID size")));
            }
            let mut payload = words(&[data.len() as u32, 0]);
            payload.extend(data);
            payload.resize(1032, 0);
            return reply(OK_EDID, payload);
        }
        (RESOURCE_ASSIGN_UUID, 8) if d.features & RESOURCE_UUID != 0 => {
            return reply(OK_RESOURCE_UUID, b.assign_uuid(w(0))?.to_vec());
        }
        (RESOURCE_CREATE_2D, 16) => Create2d {
            id: w(0),
            format: w(1),
            width: w(2),
            height: w(3),
        },
        (RESOURCE_UNREF, 8) => Unref(w(0)),
        (SET_SCANOUT, 24) => SetScanout {
            index: scanout(w(4))?,
            id: w(5),
            rect: rect(),
        },
        (RESOURCE_FLUSH, 24) => Flush {
            id: w(4),
            rect: rect(),
        },
        (TRANSFER_TO_HOST_2D, 32) => Transfer2d {
            id: w(6),
            rect: rect(),
            offset: le64(&p[16..]),
        },
        (RESOURCE_ATTACH_BACKING, 8..) => {
            let n = w(1) as usize;
            if !(1..=MAX_ENTRIES).contains(&n) || p.len() != 8 + n * 16 {
                return Err(BAD);
            }
            let mut entries = Vec::with_capacity(n);
            for e in p[8..].as_chunks::<16>().0 {
                let (addr, len) = (le64(e), le32(&e[8..]));
                if len == 0 || addr.checked_add(len.into()).is_none() {
                    return Err(BAD);
                }
                entries.push((addr, len));
            }
            Attach { id: w(0), entries }
        }
        (RESOURCE_DETACH_BACKING, 8) => Detach(w(0)),
        (UPDATE_CURSOR | MOVE_CURSOR, 32) => Cursor {
            index: scanout(w(0))?,
            move_only: op == MOVE_CURSOR,
            cursor: GpuCursor {
                x: w(1),
                y: w(2),
                resource: w(4),
                hot_x: w(5),
                hot_y: w(6),
            },
        },
        (CTX_CREATE..=SUBMIT_3D, _) => Virgl(virgl(op, ctx, p)?),
        _ => return Err(BAD),
    };
    b.execute(ctx, cmd, d.dev.mem.as_ref())
}
fn virgl(op: u32, ctx: u32, p: &[u8]) -> GpuResult<VirglCommand<'_>> {
    use VirglCommand::*;
    let w = |i: usize| le32(&p[i * 4..]);
    if ctx == 0 && matches!(op, CTX_CREATE..=CTX_DETACH_RESOURCE | SUBMIT_3D) {
        return Err(Guest(INVALID_CONTEXT));
    }
    Ok(match (op, p.len()) {
        (CTX_CREATE, 72) if w(0) <= 64 && w(1) == 0 => ContextCreate(&p[8..8 + w(0) as usize]),
        (CTX_DESTROY, 0) => ContextDestroy,
        (CTX_ATTACH_RESOURCE, 8) => ContextAttach(w(0)),
        (CTX_DETACH_RESOURCE, 8) => ContextDetach(w(0)),
        (RESOURCE_CREATE_3D, 48) if w(10) & !1 == 0 => Create(Resource3d {
            id: w(0),
            target: w(1),
            format: w(2),
            bind: w(3),
            width: w(4),
            height: w(5),
            depth: w(6),
            array_size: w(7),
            last_level: w(8),
            samples: w(9),
            flags: w(10),
        }),
        (TRANSFER_TO_HOST_3D | TRANSFER_FROM_HOST_3D, 48) => {
            for i in 0..3 {
                if w(i + 3) == 0 || w(i).checked_add(w(i + 3)).is_none() {
                    return Err(BAD);
                }
            }
            Transfer(Transfer3d {
                origin: [w(0), w(1), w(2)],
                size: [w(3), w(4), w(5)],
                offset: le64(&p[24..]),
                id: w(8),
                level: w(9),
                stride: w(10),
                layer_stride: w(11),
                from_host: op == TRANSFER_FROM_HOST_3D,
            })
        }
        (SUBMIT_3D, 8..) if w(0) as usize == p.len() - 8 && w(0).is_multiple_of(4) => {
            Submit(&p[8..])
        }
        _ => return Err(BAD),
    })
}

pub(super) fn edid(config: GpuDisplayConfig, index: u32) -> Vec<u8> {
    let mut e = vec![0; 128];
    e[..12].copy_from_slice(&[0, 255, 255, 255, 255, 255, 255, 0, 0x48, 0xad, 1, 0]);
    e[12..16].copy_from_slice(&(index + 1).to_le_bytes());
    e[16..25].copy_from_slice(&[1, 35, 1, 4, 0x80, 0, 0, 120, 2]);
    e[38..54].fill(1);
    let (x, y) = (config.width.min(4095), config.height.min(4095));
    let clock = (((x + 160) * (y + 45) * 60) / 10000).clamp(1, 65535) as u16;
    e[54..56].copy_from_slice(&clock.to_le_bytes());
    e[56..66].copy_from_slice(&[
        x as u8,
        160,
        ((x >> 8) << 4) as u8,
        y as u8,
        45,
        ((y >> 8) << 4) as u8,
        48,
        32,
        0x35,
        0,
    ]);
    e[71] = 0x1a;
    e[75] = 0xfc;
    e[77..90].copy_from_slice(b"Reims Display");
    e[93] = 0x10;
    e[111] = 0x10;
    e[127] = 0u8.wrapping_sub(e.iter().fold(0u8, |a, b| a.wrapping_add(*b)));
    e
}

pub(super) fn uuid() -> [u8; 16] {
    use std::hash::BuildHasher;
    let seed = std::collections::hash_map::RandomState::new();
    let mut bytes = [0; 16];
    bytes[..8].copy_from_slice(&seed.hash_one(0u8).to_le_bytes());
    bytes[8..].copy_from_slice(&seed.hash_one(1u8).to_le_bytes());
    bytes[6] = (bytes[6] & 15) | 0x40;
    bytes[8] = (bytes[8] & 63) | 0x80;
    bytes
}
