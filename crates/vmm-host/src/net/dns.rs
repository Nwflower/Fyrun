use std::net::{Ipv4Addr, SocketAddrV4};

/// Return the first usable host IPv4 resolver, or the fallback on discovery failure.
pub fn discover_host_dns() -> SocketAddrV4 {
    SocketAddrV4::new(resolver().unwrap_or(Ipv4Addr::new(1, 1, 1, 1)), 53)
}

fn server(s: &str) -> Option<Ipv4Addr> {
    s.trim()
        .parse::<Ipv4Addr>()
        .ok()
        .filter(|ip| !ip.is_unspecified() && !ip.is_broadcast() && !ip.is_multicast())
}

#[cfg(target_os = "linux")]
fn resolver() -> Option<Ipv4Addr> {
    let conf = std::fs::read_to_string("/etc/resolv.conf").ok()?;
    parse_resolvers(&conf)
}

#[cfg(any(target_os = "linux", test))]
fn parse_resolvers(conf: &str) -> Option<Ipv4Addr> {
    conf.lines().find_map(|line| {
        let mut fields = line.split_whitespace();
        if fields.next()? != "nameserver" {
            return None;
        }
        server(fields.next()?)
    })
}

#[cfg(windows)]
fn resolver() -> Option<Ipv4Addr> {
    use windows_sys::Win32::Foundation::{ERROR_BUFFER_OVERFLOW, ERROR_SUCCESS};
    use windows_sys::Win32::NetworkManagement::IpHelper::{
        FIXED_INFO_W2KSP1, GetNetworkParams, IP_ADDR_STRING,
    };

    let mut buf_len = 0u32;
    // SAFETY: Querying required buffer size with null pointer is documented by Win32 API.
    let rc = unsafe { GetNetworkParams(std::ptr::null_mut(), &mut buf_len) };
    if rc != ERROR_BUFFER_OVERFLOW || buf_len < size_of::<FIXED_INFO_W2KSP1>() as u32 {
        return None;
    }

    let mut storage = vec![0u64; (buf_len as usize).div_ceil(size_of::<u64>())];
    let info_ptr = storage.as_mut_ptr().cast::<FIXED_INFO_W2KSP1>();
    // SAFETY: `storage` is 8-byte aligned and at least `buf_len` bytes long.
    let rc = unsafe { GetNetworkParams(info_ptr, &mut buf_len) };
    if rc != ERROR_SUCCESS {
        return None;
    }

    // SAFETY: `GetNetworkParams` succeeded; walk the null-terminated `IP_ADDR_STRING` list.
    let mut node: *const IP_ADDR_STRING = unsafe { &(*info_ptr).DnsServerList };
    let mut hops = 0usize;
    while !node.is_null() && hops < 16 {
        hops += 1;

        // SAFETY: Each node comes from the successful query's list and storage is live
        // and never resized or mutated during traversal.
        let entry = unsafe { &*node };
        let bytes = entry.IpAddress.String.map(|c| c as u8);
        let end = bytes.iter().position(|&c| c == 0).unwrap_or(bytes.len());
        if let Ok(s) = std::str::from_utf8(&bytes[..end])
            && let Some(ip) = server(s)
        {
            return Some(ip);
        }
        node = entry.Next;
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn resolv_conf_skips_comments_ipv6_and_invalid_servers() {
        let conf = "# nameserver 10.0.0.1
nameserver ::1
nameserver 0.0.0.0
 nameserver 127.0.0.53 # stub
nameserver 10.1.1.1";
        assert_eq!(parse_resolvers(conf), Some(Ipv4Addr::new(127, 0, 0, 53)));
    }
}
