use crate::IpcAddress;
use std::net::Ipv4Addr;
use vmm_contracts::VmmError;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum NetMode {
    #[default]
    Nat,
    /// Join an existing hub. The hub must advertise the requested NAT policy.
    Switch {
        address: IpcAddress,
        uplink_nat: bool,
    },
    /// A provisioned Linux TAP name or TAP-Windows adapter GUID.
    Bridge { interface: String },
}

#[derive(Clone, Debug)]
pub struct HostNetConfig {
    pub mode: NetMode,
    pub guest_mac: [u8; 6],
    pub port_forwards: Vec<PortForwardSpec>,
}

impl Default for HostNetConfig {
    fn default() -> Self {
        Self::from(&NetConfig::default())
    }
}

impl From<&NetConfig> for HostNetConfig {
    fn from(config: &NetConfig) -> Self {
        Self {
            mode: NetMode::Nat,
            guest_mac: config.guest_mac,
            port_forwards: config.port_forwards.clone(),
        }
    }
}

impl From<&HostNetConfig> for HostNetConfig {
    fn from(config: &HostNetConfig) -> Self {
        config.clone()
    }
}

impl HostNetConfig {
    pub fn validate(&self) -> Result<(), VmmError> {
        if !valid_mac(self.guest_mac) {
            return Err(VmmError::InvalidConfig(
                "expected a non-zero unicast guest MAC".into(),
            ));
        }
        if self.mode != NetMode::Nat && !self.port_forwards.is_empty() {
            return Err(VmmError::InvalidConfig(
                "port forwards require standalone NAT".into(),
            ));
        }
        if self.port_forwards.iter().any(|pf| pf.guest_port == 0) {
            return Err(VmmError::InvalidConfig("zero guest port".into()));
        }
        match &self.mode {
            NetMode::Nat => Ok(()),
            NetMode::Switch {
                address,
                uplink_nat,
            } => {
                if *uplink_nat && self.guest_mac == GATEWAY_MAC {
                    return Err(VmmError::InvalidConfig("reserved gateway MAC".into()));
                }
                super::switch::validate(address)
            }
            NetMode::Bridge { interface } => super::bridge::validate(interface),
        }
    }
}

pub const GATEWAY_MAC: [u8; 6] = [0x52, 0x54, 0x00, 0x12, 0x34, 0x02];
pub const DEFAULT_GUEST_MAC: [u8; 6] = [0x52, 0x54, 0x00, 0x12, 0x34, 0x56];
pub const GATEWAY_IP: Ipv4Addr = Ipv4Addr::new(10, 0, 2, 2);
pub const DNS_IP: Ipv4Addr = Ipv4Addr::new(10, 0, 2, 3);
pub const GUEST_IP: Ipv4Addr = Ipv4Addr::new(10, 0, 2, 15);
pub const SUBNET_MASK: Ipv4Addr = Ipv4Addr::new(255, 255, 255, 0);
pub const DHCP_LEASE_SECS: u32 = 86_400;

/// User-specified `--port-forward <[127.0.0.1:]host_port:guest_port>`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PortForwardSpec {
    pub host_port: u16,
    pub guest_port: u16,
}

impl PortForwardSpec {
    /// Parses `[127.0.0.1:]<host_port>:<guest_port>` and enforces loopback-only binding.
    pub fn parse(raw: &str) -> Result<Self, String> {
        let parts: Vec<&str> = raw.split(':').collect();
        let (host_str, guest_str) = match parts.as_slice() {
            [h, g] => (*h, *g),
            [ip, h, g] => {
                if *ip != "127.0.0.1" {
                    return Err(format!(
                        "invalid --port-forward {raw:?}: only 127.0.0.1 loopback binding is allowed"
                    ));
                }
                (*h, *g)
            }
            _ => {
                return Err(format!(
                    "invalid --port-forward {raw:?}: expected [127.0.0.1:]<host_port>:<guest_port>"
                ));
            }
        };
        let host_port: u16 = host_str
            .parse()
            .map_err(|e| format!("invalid host port in --port-forward {raw:?}: {e}"))?;
        let guest_port: u16 = guest_str
            .parse()
            .map_err(|e| format!("invalid guest port in --port-forward {raw:?}: {e}"))?;
        if guest_port == 0 {
            return Err(format!(
                "invalid --port-forward {raw:?}: guest port must be in 1..=65535"
            ));
        }
        Ok(Self {
            host_port,
            guest_port,
        })
    }
}

/// Active loopback port forward after OS socket binding (resolving `host_port=0`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BoundPortForward {
    pub proto: &'static str,
    pub host: String,
    pub guest: u16,
}

impl BoundPortForward {
    pub fn tcp(host_port: u16, guest_port: u16) -> Self {
        Self {
            proto: "tcp",
            host: format!("127.0.0.1:{host_port}"),
            guest: guest_port,
        }
    }
}

/// Configuration for `virtio-net` user-mode networking.
#[derive(Debug, Clone)]
pub struct NetConfig {
    pub guest_mac: [u8; 6],
    pub port_forwards: Vec<PortForwardSpec>,
}

impl Default for NetConfig {
    fn default() -> Self {
        Self {
            guest_mac: DEFAULT_GUEST_MAC,
            port_forwards: Vec::new(),
        }
    }
}

/// Parses a unicast Ethernet MAC address formatted as `xx:xx:xx:xx:xx:xx`.
pub fn parse_mac(raw: &str) -> Result<[u8; 6], String> {
    let parts: Vec<&str> = raw.split(':').collect();
    if parts.len() != 6 {
        return Err(format!(
            "invalid --mac {raw:?}: expected 6 colon-separated hex octets"
        ));
    }
    let mut mac = [0u8; 6];
    for (idx, part) in parts.iter().enumerate() {
        if part.len() != 2 || !part.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(format!(
                "invalid --mac {raw:?}: octet {part:?} must be 2 hex digits"
            ));
        }
        mac[idx] =
            u8::from_str_radix(part, 16).map_err(|e| format!("invalid --mac {raw:?}: {e}"))?;
    }
    if !valid_mac(mac) {
        return Err(format!(
            "invalid --mac {raw:?}: must be a non-zero unicast address"
        ));
    }
    Ok(mac)
}

pub(super) fn valid_mac(mac: [u8; 6]) -> bool {
    mac != [0; 6] && mac[0] & 1 == 0
}
