use super::*;
use gpu_proto::*;
use std::time::{Duration, Instant};
pub fn config(scanouts: u32) -> GpuDisplayConfig {
    GpuDisplayConfig {
        width: 640,
        height: 480,
        scanouts,
    }
}
pub fn wait(mut f: impl FnMut() -> bool) {
    let start = Instant::now();
    while !f() {
        assert!(start.elapsed() < Duration::from_secs(4), "GPU timeout");
        std::thread::yield_now();
    }
}
pub fn cmd(op: u32, ctx: u32, body: &[u32]) -> Vec<u8> {
    let mut v = words(&[op, 0, 0, 0, ctx, 0]);
    v.extend(words(body));
    v
}
pub fn fenced(mut v: Vec<u8>, id: u64) -> Vec<u8> {
    v[4] = 1;
    v[8..16].copy_from_slice(&id.to_le_bytes());
    v
}
pub fn submit(g: &Guest, q: u16, req: &[u8]) -> Vec<u8> {
    let old = g.idx(used(q));
    g.put(0x10000, req);
    g.desc(base(q), 0x10000, req.len() as u32, u16::from(q == 0), 1);
    g.desc(base(q) + 16, 0x20000, 4096, 2, 0);
    g.post(q, 0);
    g.kick(q);
    wait(|| g.idx(used(q)) == old.wrapping_add(1));
    g.get(0x20000, g.len(q, old) as usize)
}
pub fn expect(g: &Guest, req: Vec<u8>, code: u32) -> Vec<u8> {
    let result = submit(g, 0, &req);
    assert_eq!(result[..4], code.to_le_bytes(), "request {req:?}");
    if req[4] & 1 != 0 {
        assert_eq!(result[4..20], req[4..20]);
    }
    result[24..].to_vec()
}
pub fn ok(g: &Guest, op: u32, body: &[u32]) {
    assert!(expect(g, cmd(op, 0, body), OK_NODATA).is_empty());
}
pub fn reset(g: &Guest) {
    g.d.reset().unwrap();
    wait(|| read(&g.d, 20, 1) == 0);
    for i in 0..2 {
        g.put(avail(i), &[0; 32]);
        g.put(used(i), &[0; 72]);
    }
    g.start();
}
