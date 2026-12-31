use super::*;

fn be16(b: &[u8]) -> u16 {
    u16::from_be_bytes([b[0], b[1]])
}

// hdr_len is only a hint without GUEST_HDRLEN. Parse the actual headers
// before either forwarding metadata or segmenting in software.
pub(super) fn parse(frame: &[u8], tcp: usize, ipv6: bool, mss: usize) -> Result<TcpSegmentation> {
    let invalid = || fault("invalid TCP segmentation headers");
    if mss == 0 || tcp + 20 > frame.len() {
        return Err(invalid());
    }
    let mut ip = 14;
    let mut protocol = be16(&frame[12..]);
    while matches!(protocol, 0x8100 | 0x88a8) {
        if ip + 4 > tcp {
            return Err(invalid());
        }
        protocol = be16(&frame[ip + 2..]);
        ip += 4;
    }
    if ipv6 {
        if protocol != 0x86dd || ip + 40 > tcp || frame[ip] >> 4 != 6 {
            return Err(invalid());
        }
        let mut next = frame[ip + 6];
        let mut pos = ip + 40;
        while matches!(next, 0 | 43 | 60) && pos + 2 <= tcp {
            next = frame[pos];
            pos += (usize::from(frame[pos + 1]) + 1) * 8;
        }
        if next != 6 || pos != tcp {
            return Err(invalid());
        }
    } else if protocol != 0x0800
        || ip + 20 > tcp
        || frame[ip] >> 4 != 4
        || ip + usize::from(frame[ip] & 15) * 4 != tcp
        || frame[ip + 9] != 6
        || be16(&frame[ip + 6..]) & 0x3fff != 0
    {
        return Err(invalid());
    }
    let header_len = tcp + usize::from(frame[tcp + 12] >> 4) * 4;
    if header_len < tcp + 20 || header_len >= frame.len() {
        return Err(invalid());
    }
    // IPv6's length excludes the fixed header, IPv4's includes it.
    let length_base = if ipv6 { ip + 40 } else { ip };
    let segment_end = (header_len + mss).min(frame.len());
    if segment_end - length_base > u16::MAX as usize {
        return Err(invalid());
    }
    Ok(TcpSegmentation {
        ipv6,
        ip_start: ip,
        header_len,
        mss,
    })
}

/// Reuse a single output buffer for every MSS-sized payload. The byte
/// cursor advances only after the backend has accepted a complete segment.
pub(super) fn transmit(
    segment: TcpSegmentation,
    b: &dyn NetBackend,
    d: &Dma,
    frame: &[u8],
    tcp: usize,
    offset: &mut u32,
) -> Result<bool> {
    let TcpSegmentation {
        ipv6,
        ip_start: ip,
        header_len,
        mss,
    } = segment;
    let payload = &frame[header_len..];
    let start = *offset as usize;
    if start >= payload.len() || !start.is_multiple_of(mss) {
        return Err(fault("invalid TSO retry cursor"));
    }
    let mut segment = Vec::with_capacity(header_len + mss.min(payload.len()));
    segment.extend_from_slice(&frame[..header_len]);
    let seq = u32::from_be_bytes([
        frame[tcp + 4],
        frame[tcp + 5],
        frame[tcp + 6],
        frame[tcp + 7],
    ]);
    let id = be16(&frame[ip + 4..]);
    // Bound work even for MSS=1. The event loop polls incomplete heads.
    for chunk in payload[start..].chunks(mss).take(64) {
        d.check()?;
        segment.truncate(header_len);
        segment.extend_from_slice(chunk);
        let end = *offset as usize + chunk.len();
        let len = segment.len();
        let tcp_len = (len - tcp) as u32;
        let pseudo = if ipv6 {
            put16(&mut segment, ip + 4, (len - ip - 40) as u16);
            sum(&segment[ip + 8..ip + 40])
        } else {
            put16(&mut segment, ip + 2, (len - ip) as u16);
            put16(
                &mut segment,
                ip + 4,
                id.wrapping_add((*offset as usize / mss) as u16),
            );
            put16(&mut segment, ip + 10, 0);
            let ip_sum = finish(sum(&segment[ip..tcp]));
            put16(&mut segment, ip + 10, ip_sum);
            sum(&segment[ip + 12..ip + 20])
        };
        segment[tcp + 4..tcp + 8].copy_from_slice(&seq.wrapping_add(*offset).to_be_bytes());
        if end == payload.len() {
            segment[tcp + 13] = frame[tcp + 13];
        } else {
            segment[tcp + 13] &= !0x09; // FIN and PSH belong to the final segment.
        }
        put16(&mut segment, tcp + 16, 0);
        let checksum = finish(pseudo + 6 + tcp_len + sum(&segment[tcp..]));
        put16(&mut segment, tcp + 16, checksum);
        if b.send(&segment)? == SendOutcome::WouldBlock {
            break;
        }
        if end == payload.len() {
            *offset = 0;
            return Ok(true);
        }
        *offset = end as u32;
    }
    Ok(false)
}

fn put16(buf: &mut [u8], at: usize, value: u16) {
    buf[at..at + 2].copy_from_slice(&value.to_be_bytes());
}

fn sum(bytes: &[u8]) -> u32 {
    let (words, tail) = bytes.as_chunks::<2>();
    let high = tail.first().map_or(0, |&byte| u32::from(byte) << 8);
    words
        .iter()
        .fold(high, |a, w| a + u32::from(u16::from_be_bytes(*w)))
}

fn finish(mut value: u32) -> u16 {
    while value > 0xffff {
        value = (value & 0xffff) + (value >> 16);
    }
    !(value as u16)
}

pub(super) fn complete_checksum(frame: &mut [u8], offload: TxOffload) {
    let value = finish(sum(&frame[offload.checksum_start..]));
    put16(
        frame,
        offload.checksum_start + offload.checksum_offset,
        value,
    );
}
