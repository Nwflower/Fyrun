//! Ethernet backends for standalone NAT, local switching and host TAP bridging.
mod bridge;
mod config;
mod dial;
mod dns;
mod handle;
mod packets;
mod phy;
mod process;
mod queue;
mod switch;
mod tcp;
mod udp;
mod worker;

pub use config::*;
pub use dns::discover_host_dns;
pub use handle::HostNet;
pub use packets::{build_arp_reply, build_dhcp_reply, build_icmp_echo_reply, build_udp_ipv4_frame};
pub use queue::{NetSend, NetStats};
pub use switch::{SwitchPort, VirtualSwitchHub};

use std::net::{Ipv4Addr, SocketAddrV4, TcpListener};

struct ForwardListener {
    listener: TcpListener,
    guest_port: u16,
}

/// Pre-bound networking resources ready to spawn the user-mode network worker thread.
pub struct PreparedNetStack {
    guest_mac: [u8; 6],
    guest_ip: Ipv4Addr,
    listeners: Vec<ForwardListener>,
    pub bound_forwards: Vec<BoundPortForward>,
    host_dns: SocketAddrV4,
}

impl PreparedNetStack {
    /// Binds all configured `--port-forward` listeners on `127.0.0.1` immediately so
    /// ephemeral (`0`) host ports are known before emitting the control plane `ready` event.
    pub fn bind(config: &NetConfig) -> Result<Self, String> {
        if !config::valid_mac(config.guest_mac) {
            return Err("expected a non-zero unicast guest MAC".into());
        }
        let mut listeners = Vec::with_capacity(config.port_forwards.len());
        let mut bound_forwards = Vec::with_capacity(config.port_forwards.len());

        for pf in &config.port_forwards {
            if pf.guest_port == 0 {
                return Err("port forward needs a non-zero guest port".into());
            }
            let bind_addr = SocketAddrV4::new(Ipv4Addr::LOCALHOST, pf.host_port);
            let listener = TcpListener::bind(bind_addr).map_err(|e| {
                format!(
                    "failed to bind port forward 127.0.0.1:{} -> guest:{}: {e}",
                    pf.host_port, pf.guest_port
                )
            })?;
            listener
                .set_nonblocking(true)
                .map_err(|e| format!("failed to set nonblocking on port forward listener: {e}"))?;
            let actual_port = listener
                .local_addr()
                .map_err(|e| format!("failed to query local_addr on port forward listener: {e}"))?
                .port();
            listeners.push(ForwardListener {
                listener,
                guest_port: pf.guest_port,
            });
            bound_forwards.push(BoundPortForward::tcp(actual_port, pf.guest_port));
        }

        let host_dns = discover_host_dns();
        Ok(Self {
            guest_mac: config.guest_mac,
            guest_ip: GUEST_IP,
            listeners,
            bound_forwards,
            host_dns,
        })
    }
}
