//! Opt-in metadata for diagnosing guest negotiation, DHCP, DNS and TCP handshakes.
use std::sync::LazyLock;
use std::sync::atomic::{AtomicUsize, Ordering};

static ENABLED: LazyLock<bool> =
    LazyLock::new(|| std::env::var("FYRUN_NET_TRACE").as_deref() == Ok("1"));

pub(in crate::virtio) fn event(message: std::fmt::Arguments<'_>) {
    static COUNT: AtomicUsize = AtomicUsize::new(0);
    if *ENABLED && COUNT.fetch_add(1, Ordering::Relaxed) < 256 {
        eprintln!("virtio-net {message}");
    }
}

pub(super) fn packet(frame: &[u8], header: Option<&[u8]>) {
    if !*ENABLED || frame.len() < 42 || frame[12..14] != [8, 0] {
        return;
    }
    let ip_len = usize::from(frame[14] & 15) * 4;
    if frame[14] >> 4 != 4 || ip_len < 20 || frame.len() < 14 + ip_len + 8 {
        return;
    }
    if frame[23] == 17 {
        let udp = &frame[14 + ip_len..];
        let src = u16::from_be_bytes([udp[0], udp[1]]);
        let dst = u16::from_be_bytes([udp[2], udp[3]]);
        if matches!(src, 53 | 67 | 68) || matches!(dst, 53 | 67 | 68) {
            let (dir, mac) = if header.is_some() {
                ("TX src", &frame[6..12])
            } else {
                ("RX dst", &frame[..6])
            };
            event(format_args!(
                "{dir}={mac:02x?} udp {src} -> {dst} len={}",
                udp.len()
            ));
        }
        return;
    }
    if frame[23] != 6 || frame.len() < 14 + ip_len + 20 {
        return;
    }
    let tcp = &frame[14 + ip_len..];
    if tcp[13] & 6 == 0 {
        return;
    }
    let flags = tcp[13];
    if let Some(h) = header {
        event(format_args!(
            "TX src={:02x?} dport={} tcp={flags:#x} flags={:#x} gso={} start={} offset={}",
            &frame[6..12],
            u16::from_be_bytes([tcp[2], tcp[3]]),
            h[0],
            h[1],
            super::le16(&h[6..]),
            super::le16(&h[8..])
        ));
    } else {
        event(format_args!(
            "RX dst={:02x?} sport={} tcp={flags:#x}",
            &frame[..6],
            u16::from_be_bytes([tcp[0], tcp[1]])
        ));
    }
}
