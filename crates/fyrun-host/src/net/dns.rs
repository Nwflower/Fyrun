use std::net::{Ipv4Addr, SocketAddrV4};

/// Return the first usable host IPv4 resolver, or the fallback on discovery failure.
pub fn discover_host_dns() -> SocketAddrV4 {
    SocketAddrV4::new(resolver().unwrap_or(Ipv4Addr::new(1, 1, 1, 1)), 53)
}

fn usable(ip: &Ipv4Addr) -> bool {
    !ip.is_unspecified() && !ip.is_broadcast() && !ip.is_multicast()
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
        fields.next()?.parse().ok().filter(usable)
    })
}

#[cfg(windows)]
use windows::resolver;

#[cfg(windows)]
mod windows {
    use super::*;
    use windows_sys::Win32::Foundation::{ERROR_BUFFER_OVERFLOW, ERROR_SUCCESS};
    use windows_sys::Win32::NetworkManagement::{
        IpHelper::{GAA_FLAG_INCLUDE_GATEWAYS, GetAdaptersAddresses, IP_ADAPTER_ADDRESSES_LH},
        Ndis::IfOperStatusUp,
    };
    use windows_sys::Win32::Networking::WinSock::{AF_INET, SOCKADDR_IN, SOCKET_ADDRESS};

    // SAFETY: The caller holds the successful GetAdaptersAddresses buffer alive.
    unsafe fn ipv4(addr: SOCKET_ADDRESS) -> Option<Ipv4Addr> {
        if addr.lpSockaddr.is_null() || addr.iSockaddrLength < size_of::<SOCKADDR_IN>() as i32 {
            return None;
        }
        // SAFETY: WinSock supplied at least a whole sockaddr_in. Check the
        // family before interpreting the IPv4 address in network byte order.
        unsafe {
            if (*addr.lpSockaddr).sa_family != AF_INET {
                return None;
            }
            let raw = addr.lpSockaddr.cast::<SOCKADDR_IN>().read_unaligned();
            Some(Ipv4Addr::from(raw.sin_addr.S_un.S_addr.to_ne_bytes())).filter(usable)
        }
    }

    pub(super) fn resolver() -> Option<Ipv4Addr> {
        let mut size = 15 * 1024;
        for _ in 0..3 {
            let mut buf = vec![0u64; (size as usize).div_ceil(size_of::<u64>())];
            let head = buf.as_mut_ptr().cast::<IP_ADAPTER_ADDRESSES_LH>();
            // SAFETY: The allocation is 8-byte aligned and covers size bytes.
            let rc = unsafe {
                GetAdaptersAddresses(
                    AF_INET.into(),
                    GAA_FLAG_INCLUDE_GATEWAYS,
                    std::ptr::null(),
                    head,
                    &mut size,
                )
            };
            match rc {
                ERROR_BUFFER_OVERFLOW => continue,
                // SAFETY: All linked lists belong to buf, which is not moved
                // or resized until selection returns a copied IP address.
                ERROR_SUCCESS => return unsafe { select(head) },
                _ => break,
            }
        }
        None
    }

    unsafe fn select(mut head: *const IP_ADAPTER_ADDRESSES_LH) -> Option<Ipv4Addr> {
        let mut best = None;
        // SAFETY: The caller supplies live, null-terminated adapter lists.
        while let Some(adapter) = unsafe { head.as_ref() } {
            head = adapter.Next;
            if adapter.OperStatus != IfOperStatusUp {
                continue;
            }
            let mut gw = adapter.FirstGatewayAddress;
            // SAFETY: The gateway list and its socket addresses share the buffer.
            while let Some(entry) = unsafe { gw.as_ref() } {
                if unsafe { ipv4(entry.Address) }.is_some() {
                    break;
                }
                gw = entry.Next;
            }
            // Prefer a default gateway, then the lower IPv4 interface metric.
            // Keep the OS order on ties and allow gateway-less tunnels as fallback.
            let rank = (gw.is_null(), adapter.Ipv4Metric);
            let mut dns = adapter.FirstDnsServerAddress;
            // SAFETY: The DNS list and its socket addresses share the buffer.
            while let Some(entry) = unsafe { dns.as_ref() } {
                if let Some(ip) = unsafe { ipv4(entry.Address) } {
                    if best.is_none_or(|(old, _)| rank < old) {
                        best = Some((rank, ip));
                    }
                    break;
                }
                dns = entry.Next;
            }
        }
        best.map(|(_, ip)| ip)
    }

    #[cfg(test)]
    fn fixture(up: bool, family: u16, len: i32) -> Option<Ipv4Addr> {
        use windows_sys::Win32::NetworkManagement::IpHelper::{
            IP_ADAPTER_DNS_SERVER_ADDRESS_XP, IP_ADAPTER_GATEWAY_ADDRESS_LH,
        };
        use windows_sys::Win32::NetworkManagement::Ndis::IfOperStatusDown;
        let mut addresses = [SOCKADDR_IN::default(); 4];
        let mut servers = [IP_ADAPTER_DNS_SERVER_ADDRESS_XP::default(); 4];
        let mut adapters = [IP_ADAPTER_ADDRESSES_LH::default(); 4];
        let mut gateway = IP_ADAPTER_GATEWAY_ADDRESS_LH::default();
        for i in 0..4 {
            addresses[i].sin_family = if i == 2 { family } else { AF_INET };
            addresses[i].sin_addr.S_un.S_addr = u32::from_ne_bytes([192, 0, 2, i as u8 + 1]);
            servers[i].Address = SOCKET_ADDRESS {
                lpSockaddr: (&raw mut addresses[i]).cast(),
                iSockaddrLength: if i == 3 {
                    len
                } else {
                    size_of::<SOCKADDR_IN>() as i32
                },
            };
            adapters[i].OperStatus = IfOperStatusUp;
            adapters[i].FirstDnsServerAddress = &raw mut servers[i];
            if i == 0 {
                gateway.Address = servers[0].Address;
            } else {
                adapters[i - 1].Next = &raw mut adapters[i];
                adapters[i].FirstGatewayAddress = &raw mut gateway;
            }
        }
        if !up {
            adapters[0].OperStatus = IfOperStatusDown;
        }
        adapters[1].OperStatus = IfOperStatusDown;
        adapters[2].Ipv4Metric = 40;
        adapters[3].Ipv4Metric = 10;
        // SAFETY: All fixture pointers remain live until selection returns.
        unsafe { select(adapters.as_ptr()) }
    }

    #[test]
    fn prefer_live_gateway_by_metric_then_live_tunnel() {
        let len = size_of::<SOCKADDR_IN>() as i32;
        assert_eq!(
            fixture(true, AF_INET, len),
            Some(Ipv4Addr::new(192, 0, 2, 4))
        );
        assert_eq!(fixture(true, AF_INET, 0), Some(Ipv4Addr::new(192, 0, 2, 3)));
        assert_eq!(fixture(true, 0, 0), Some(Ipv4Addr::new(192, 0, 2, 1)));
        assert_eq!(fixture(false, 0, 0), None);
    }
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
