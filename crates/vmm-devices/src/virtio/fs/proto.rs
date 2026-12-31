//! Linux FUSE 7.12–7.31 wire format for little-endian guests.
use super::{FsAttr, FsBackend, FsChanges, FsError::*, FsResult, Session, le32, le64};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const LOOKUP: u32 = 1;
const FORGET: u32 = 2;
const GETATTR: u32 = 3;
const SETATTR: u32 = 4;
const READLINK: u32 = 5;
const SYMLINK: u32 = 6;
const LINK: u32 = 13;
const ACCESS: u32 = 34;
const FALLOCATE: u32 = 43;
const LSEEK: u32 = 46;
const MKDIR: u32 = 9;
const UNLINK: u32 = 10;
const RMDIR: u32 = 11;
const RENAME: u32 = 12;
const OPEN: u32 = 14;
const READ: u32 = 15;
const WRITE: u32 = 16;
const STATFS: u32 = 17;
const RELEASE: u32 = 18;
const FSYNC: u32 = 20;
const FLUSH: u32 = 25;
const INIT: u32 = 26;
const OPENDIR: u32 = 27;
const READDIR: u32 = 28;
const RELEASEDIR: u32 = 29;
const CREATE: u32 = 35;
const INTERRUPT: u32 = 36;
const DESTROY: u32 = 38;
const BATCH_FORGET: u32 = 42;
const READDIRPLUS: u32 = 44;
const RENAME2: u32 = 45;
const MAX_IO: usize = 128 * 1024;
pub(in crate::virtio) fn flags(minor: u32) -> u32 {
    (1 << 5) | (u32::from(minor >= 21) << 13) | (u32::from(minor >= 28) << 22)
}

fn name(bytes: &[u8]) -> FsResult<&str> {
    let n = bytes.strip_suffix(&[0]).ok_or(Invalid)?;
    let s = std::str::from_utf8(n).map_err(|_| Invalid)?;
    if s.is_empty() || s == "." || s == ".." || s.contains(['\0', '/']) {
        return Err(Access);
    }
    if s.len() > 255 {
        return Err(NameTooLong);
    }
    Ok(s)
}

fn time(sec: u64, ns: u32) -> FsResult<SystemTime> {
    if ns >= 1_000_000_000 {
        return Err(Invalid);
    }
    let s = sec as i64;
    let base = if s < 0 {
        UNIX_EPOCH.checked_sub(Duration::from_secs(s.unsigned_abs()))
    } else {
        UNIX_EPOCH.checked_add(Duration::from_secs(sec))
    };
    base.and_then(|t| t.checked_add(Duration::from_nanos(ns.into())))
        .ok_or(Overflow)
}
fn changes(b: &[u8]) -> FsResult<FsChanges> {
    let mask = le32(b);
    if mask & !0xfff != 0 {
        return Err(Unsupported);
    }
    let stamp = |bit: u32, offset: usize, ns: usize| {
        if mask & (bit << 3) != 0 {
            Ok(Some(SystemTime::now()))
        } else if mask & bit != 0 {
            time(le64(&b[offset..]), le32(&b[ns..])).map(Some)
        } else {
            Ok(None)
        }
    };
    Ok(FsChanges {
        size: (mask & 8 != 0).then(|| le64(&b[16..])),
        mode: (mask & 1 != 0).then(|| le32(&b[68..]) & 0o7777),
        uid: (mask & 2 != 0).then(|| le32(&b[76..])),
        gid: (mask & 4 != 0).then(|| le32(&b[80..])),
        ctime: if mask & 0x400 != 0 {
            Some(time(le64(&b[48..]), le32(&b[64..]))?)
        } else {
            None
        },
        kill_suidgid: mask & 0x800 != 0,
        atime: stamp(16u32, 32, 56)?,
        mtime: stamp(32u32, 40, 60)?,
        handle: (mask & 64 != 0).then(|| le64(&b[8..])),
    })
}

fn attr(out: &mut Vec<u8>, a: &FsAttr, entry: bool) {
    if entry {
        out.extend(a.ino.to_le_bytes());
        out.extend([0; 32]);
    } else {
        out.extend([0; 16]);
    }
    for n in [a.ino, a.size, a.size.div_ceil(512)] {
        out.extend(n.to_le_bytes());
    }
    let times = [a.atime, a.mtime, a.ctime].map(|t| match t.duration_since(UNIX_EPOCH) {
        Ok(d) => d.as_nanos() as i128,
        Err(e) => -(e.duration().as_nanos() as i128),
    });
    for t in times {
        out.extend((t.div_euclid(1_000_000_000) as i64).to_le_bytes());
    }
    for t in times {
        out.extend((t.rem_euclid(1_000_000_000) as u32).to_le_bytes());
    }
    for v in [a.mode, a.nlink, a.uid, a.gid, 0, 4096, 0] {
        out.extend(v.to_le_bytes());
    }
}
fn opened(out: &mut Vec<u8>, fh: u64) {
    out.extend(fh.to_le_bytes());
    out.extend([0; 8]);
}
pub(super) fn dir_size(n: usize, plus: bool) -> usize {
    (24 + n).next_multiple_of(8) + if plus { 128 } else { 0 }
}
fn init(fs: &mut dyn FsBackend, s: &mut Session, b: &[u8], cap: usize) -> FsResult<Vec<u8>> {
    let major = le32(b);
    let minor = le32(&b[4..]);
    if major < 7 || (major == 7 && minor < 12) {
        return Err(Protocol);
    }
    let mut out = 7u32.to_le_bytes().to_vec();
    let negotiated = if major > 7 { 31 } else { minor.min(31) };
    out.extend(negotiated.to_le_bytes());
    if major > 7 {
        return Ok(out);
    }
    let size = if negotiated < 23 { 24 } else { 64 };
    if cap < size {
        return Err(Invalid);
    }
    fs.reset();
    s.minor = negotiated;
    s.flags = le32(&b[12..]) & flags(negotiated);
    for v in [
        le32(&b[8..]).min(MAX_IO as u32),
        s.flags,
        if negotiated >= 13 { 16 | (12 << 16) } else { 0 },
        MAX_IO as u32,
        1,
        if negotiated >= 28 { 32 } else { 0 },
    ] {
        out.extend(v.to_le_bytes());
    }
    out.resize(size, 0);
    Ok(out)
}

// Validate both sides before invoking any mutating operation. Lengths exclude headers.
fn request(
    fs: &mut dyn FsBackend,
    s: &mut Session,
    header: &[u8],
    b: &[u8],
    cap: usize,
) -> FsResult<Vec<u8>> {
    let op = le32(&header[4..]);
    let ino = le64(&header[16..]);
    let (min, reply) = match op {
        READLINK => (0, 0),
        SYMLINK => (4, 128),
        LINK => (10, 128),
        ACCESS => (8, 0),
        LSEEK => (24, 8),
        FALLOCATE => (32, 0),
        22 => return Err(NoData),                           // GETXATTR
        21 | 23 | 24 | 48 | 49 => return Err(NotSupported), // other xattrs, DAX
        LOOKUP => (2, 128),
        GETATTR => (16, 104),
        SETATTR => (88, 104),
        MKDIR => (10, 128),
        UNLINK | RMDIR => (2, 0),
        RENAME => (12, 0),
        OPEN | OPENDIR => (8, 16),
        READ | READDIR | READDIRPLUS => (40, 0),
        WRITE => (40, 8),
        STATFS => (0, 80),
        RELEASE | FLUSH | RELEASEDIR => (24, 0),
        FSYNC => (16, 0),
        INIT => (16, 8),
        CREATE => (18, 144),
        DESTROY => (0, 0),
        RENAME2 => (20, 0),
        _ => return Err(Unsupported),
    };
    if b.len() < min || cap < reply {
        return Err(Invalid);
    }
    if op == INIT {
        return init(fs, s, b, cap);
    }
    if s.minor == 0 {
        return Err(Protocol);
    }
    let mut out = Vec::with_capacity(reply);
    match op {
        READLINK => {
            out = fs.readlink(ino)?.into_bytes();
            if out.len() > cap {
                return Err(Invalid);
            }
        }
        SYMLINK => {
            let split = b.iter().position(|x| *x == 0).ok_or(Invalid)? + 1;
            let target = std::str::from_utf8(b[split..].strip_suffix(&[0]).ok_or(Invalid)?)
                .map_err(|_| Invalid)?;
            if target.is_empty() || target.contains('\0') {
                return Err(Invalid);
            }
            attr(
                &mut out,
                &fs.symlink(ino, name(&b[..split])?, target)?,
                true,
            );
        }
        LINK => attr(&mut out, &fs.link(ino, name(&b[8..])?, le64(b))?, true),
        ACCESS => fs.access(ino, le32(b), le32(&header[24..]), le32(&header[28..]))?,
        LSEEK => out.extend(
            fs.lseek(ino, le64(b), le64(&b[8..]), le32(&b[16..]))?
                .to_le_bytes(),
        ),
        FALLOCATE => fs.fallocate(ino, le64(b), le64(&b[8..]), le64(&b[16..]), le32(&b[24..]))?,
        LOOKUP => attr(&mut out, &fs.lookup(ino, name(b)?)?, true),
        GETATTR => attr(&mut out, &fs.getattr(ino)?, false),
        SETATTR => attr(&mut out, &fs.setattr(ino, changes(b)?)?, false),
        MKDIR => attr(&mut out, &fs.mkdir(ino, name(&b[8..])?, le32(b))?, true),
        UNLINK | RMDIR => fs.unlink(ino, name(b)?, op == RMDIR)?,
        RENAME | RENAME2 => {
            let (flags, names) = if op == RENAME2 {
                (le32(&b[8..]), &b[16..])
            } else {
                (0, &b[8..])
            };
            let split = names.iter().position(|x| *x == 0).ok_or(Invalid)? + 1;
            fs.rename(
                ino,
                name(&names[..split])?,
                le64(b),
                name(&names[split..])?,
                flags,
            )?;
        }
        OPEN | OPENDIR => opened(&mut out, fs.open(ino, le32(b), op == OPENDIR)?),
        READ | WRITE | READDIR | READDIRPLUS => {
            let fh = le64(b);
            let offset = le64(&b[8..]);
            let n = le32(&b[16..]) as usize;
            if n > MAX_IO || (op != WRITE && n > cap) {
                return Err(Invalid);
            }
            if op == WRITE {
                if b.len() != 40 + n {
                    return Err(Invalid);
                }
                out.extend(fs.write(ino, fh, offset, &b[40..])?.to_le_bytes());
                out.extend([0; 4]);
            } else if op == READ {
                out = fs.read(ino, fh, offset, n)?;
                if out.len() > n {
                    return Err(Io);
                }
            } else {
                let plus = op == READDIRPLUS;
                for (i, (name, a)) in fs
                    .readdir(ino, fh, offset, n, plus)?
                    .into_iter()
                    .enumerate()
                {
                    let next = offset.checked_add(i as u64 + 1).ok_or(Overflow)?;
                    let end = out.len() + dir_size(name.len(), plus);
                    if end > n {
                        return Err(Io);
                    }
                    if plus {
                        attr(&mut out, &a, true);
                    }
                    out.extend(a.ino.to_le_bytes());
                    out.extend(next.to_le_bytes());
                    out.extend((name.len() as u32).to_le_bytes());
                    out.extend((a.mode >> 12).to_le_bytes());
                    out.extend(name.as_bytes());
                    out.resize(end, 0);
                }
            }
        }
        STATFS => {
            for v in fs.statfs()? {
                out.extend(v.to_le_bytes());
            }
            for v in [4096u32, 255, 4096] {
                out.extend(v.to_le_bytes());
            }
            out.resize(80, 0);
        }
        RELEASE | RELEASEDIR => fs.release(ino, le64(b), op == RELEASEDIR)?,
        FSYNC | FLUSH => fs.sync(ino, le64(b), op == FSYNC && le32(&b[8..]) & 1 != 0)?,
        CREATE => {
            let (a, fh) = fs.create(ino, name(&b[16..])?, le32(&b[4..]), le32(b))?;
            attr(&mut out, &a, true);
            opened(&mut out, fh);
        }
        DESTROY => {
            fs.reset();
            *s = Session::default();
        }
        _ => return Err(Unsupported),
    }
    Ok(out)
}

fn reply(head: &[u8], result: FsResult<Vec<u8>>) -> Vec<u8> {
    let (errno, data) = match result {
        Ok(data) => (0i32, data),
        Err(e) => (-(e as i32), vec![]),
    };
    let mut out = ((16 + data.len()) as u32).to_le_bytes().to_vec();
    out.extend(errno.to_le_bytes());
    out.extend(&head[8..]);
    out.extend(data);
    out
}

pub(super) fn dispatch(
    fs: &mut dyn FsBackend,
    s: &mut Session,
    input: &[u8],
    cap: usize,
) -> Vec<u8> {
    let Some(head) = input.get(..16) else {
        return vec![];
    };
    let op = le32(&head[4..]);
    if cap < 16 && op != DESTROY {
        return vec![];
    }
    let result = if input.len() < 40
        || le32(head) as usize != input.len()
        || matches!(op, FORGET | INTERRUPT | BATCH_FORGET)
    {
        Err(Invalid)
    } else {
        request(fs, s, input, &input[40..], cap.saturating_sub(16))
    };
    if cap < 16 {
        return vec![];
    }
    reply(head, result)
}

// Interrupt never needs a backend lock. Forget counts are coalesced until
// the exclusive backend is available, including during a reentrant kick.
pub(super) fn hiprio(
    input: &[u8],
    cap: usize,
    active: bool,
    pending: &mut std::collections::BTreeMap<u64, u64>,
) -> Vec<u8> {
    let Some(head) = input.get(..16) else {
        return vec![];
    };
    let error = |e| {
        if cap >= 16 {
            reply(head, Err(e))
        } else {
            vec![]
        }
    };
    let op = le32(&head[4..]);
    let valid = active && input.len() >= 48 && le32(head) as usize == input.len();
    if !matches!(op, FORGET | BATCH_FORGET) {
        return error(if valid && op == INTERRUPT {
            Again
        } else {
            Invalid
        });
    }
    if !valid {
        return vec![];
    }
    let mut queue = |ino: u64, count: u64| {
        if count == 0 || ino <= 1 {
            return true;
        }
        if pending.len() >= super::local::NODES && !pending.contains_key(&ino) {
            return false;
        }
        let n = pending.entry(ino).or_default();
        *n = n.saturating_add(count);
        true
    };
    if op == FORGET {
        if !queue(le64(&input[16..]), le64(&input[40..])) {
            return error(NoMemory);
        }
    } else if input.len() == 48 + le32(&input[40..]) as usize * 16 {
        for pair in input[48..].as_chunks::<16>().0 {
            if !queue(le64(pair), le64(&pair[8..])) {
                return error(NoMemory);
            }
        }
    }
    vec![]
}
