//! User-mode L2/L3/L4 networking stack for `virtio-net` (subnet `10.0.2.0/24`).
//!
//! Provides:
//! - ARP resolution for gateway (`10.0.2.2`) and DNS (`10.0.2.3`)
//! - Built-in DHCPv4 server assigning `10.0.2.15/24`, router `10.0.2.2`, DNS `10.0.2.3`
//! - ICMPv4 Echo responder for `10.0.2.2` / `10.0.2.3`
//! - UDP DNS relay (`10.0.2.3:53` -> host DNS) and outbound UDP NAT
//! - Outbound TCP NAT via `smoltcp` (`any_ip = true`) + non-blocking host `TcpStream`
//! - Loopback-only (`127.0.0.1`) host-to-guest TCP port forwarding

use std::collections::{HashMap, VecDeque};
use std::io::{self, Read, Write};
use std::net::{Ipv4Addr, Shutdown, SocketAddr, SocketAddrV4, TcpListener, TcpStream, UdpSocket};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::time::{Duration, Instant};

use serde::Serialize;
use smoltcp::iface::{Config as IfaceConfig, Interface, SocketHandle, SocketSet};
use smoltcp::phy::{ChecksumCapabilities, Device, DeviceCapabilities, Medium, RxToken, TxToken};
use smoltcp::socket::tcp::{self, Socket as TcpSocket, SocketBuffer as TcpSocketBuffer};
use smoltcp::time::Instant as SmolInstant;
use smoltcp::wire::{
    ArpOperation, ArpPacket, ArpRepr, EthernetAddress, EthernetFrame, EthernetProtocol,
    EthernetRepr, HardwareAddress, Icmpv4Message, Icmpv4Packet, Icmpv4Repr, IpAddress, IpCidr,
    IpListenEndpoint, IpProtocol, Ipv4Packet, Ipv4Repr, TcpPacket, UdpPacket, UdpRepr,
};

pub const GATEWAY_MAC: [u8; 6] = [0x52, 0x54, 0x00, 0x12, 0x34, 0x02];
pub const DEFAULT_GUEST_MAC: [u8; 6] = [0x52, 0x54, 0x00, 0x12, 0x34, 0x56];
pub const GATEWAY_IP: Ipv4Addr = Ipv4Addr::new(10, 0, 2, 2);
pub const DNS_IP: Ipv4Addr = Ipv4Addr::new(10, 0, 2, 3);
pub const GUEST_IP: Ipv4Addr = Ipv4Addr::new(10, 0, 2, 15);
pub const SUBNET_MASK: Ipv4Addr = Ipv4Addr::new(255, 255, 255, 0);
pub const DHCP_LEASE_SECS: u32 = 86_400;

const ETHERNET_MTU: usize = 1514;
const TCP_SOCKET_BUF_BYTES: usize = 65_536;
const MAX_TCP_CONNS: usize = 128;
const MAX_UDP_FLOWS: usize = 64;
const UDP_IDLE_TIMEOUT: Duration = Duration::from_secs(60);
const TCP_CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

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
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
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
        if part.len() != 2 {
            return Err(format!(
                "invalid --mac {raw:?}: octet {part:?} must be 2 hex digits"
            ));
        }
        mac[idx] =
            u8::from_str_radix(part, 16).map_err(|e| format!("invalid --mac {raw:?}: {e}"))?;
    }
    if (mac[0] & 0x01) != 0 || mac == [0; 6] {
        return Err(format!(
            "invalid --mac {raw:?}: must be a non-zero unicast address"
        ));
    }
    Ok(mac)
}

/// Discovers the host's primary IPv4 DNS server via Windows `GetNetworkParams`,
/// falling back to `1.1.1.1:53` if unavailable.
pub fn discover_host_dns() -> SocketAddrV4 {
    #[cfg(all(windows, target_arch = "x86_64"))]
    {
        if let Some(ip) = discover_windows_dns() {
            return SocketAddrV4::new(ip, 53);
        }
    }
    SocketAddrV4::new(Ipv4Addr::new(1, 1, 1, 1), 53)
}

#[cfg(all(windows, target_arch = "x86_64"))]
fn discover_windows_dns() -> Option<Ipv4Addr> {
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
        let raw = unsafe { &(*node).IpAddress.String };
        let bytes: Vec<u8> = raw
            .iter()
            .take_while(|&&c| c != 0)
            .map(|&c| c as u8)
            .collect();
        if let Ok(s) = std::str::from_utf8(&bytes)
            && let Ok(ip) = s.trim().parse::<Ipv4Addr>()
            && !ip.is_unspecified()
            && !ip.is_broadcast()
        {
            return Some(ip);
        }
        node = unsafe { (*node).Next };
    }
    None
}

/// Builds an ARP Reply Ethernet frame if `frame` is an ARP Request targeting `10.0.2.2` or `10.0.2.3`.
pub fn build_arp_reply(frame: &[u8]) -> Option<Vec<u8>> {
    let eth = EthernetFrame::new_checked(frame).ok()?;
    if eth.ethertype() != EthernetProtocol::Arp {
        return None;
    }
    let arp_pkt = ArpPacket::new_checked(eth.payload()).ok()?;
    let ArpRepr::EthernetIpv4 {
        operation: ArpOperation::Request,
        source_hardware_addr,
        source_protocol_addr,
        target_protocol_addr,
        ..
    } = ArpRepr::parse(&arp_pkt).ok()?
    else {
        return None;
    };

    if target_protocol_addr != GATEWAY_IP && target_protocol_addr != DNS_IP {
        return None;
    }

    let reply_arp = ArpRepr::EthernetIpv4 {
        operation: ArpOperation::Reply,
        source_hardware_addr: EthernetAddress(GATEWAY_MAC),
        source_protocol_addr: target_protocol_addr,
        target_hardware_addr: source_hardware_addr,
        target_protocol_addr: source_protocol_addr,
    };
    let eth_repr = EthernetRepr {
        src_addr: EthernetAddress(GATEWAY_MAC),
        dst_addr: source_hardware_addr,
        ethertype: EthernetProtocol::Arp,
    };
    let mut out = vec![0u8; eth_repr.buffer_len() + reply_arp.buffer_len()];
    let mut out_eth = EthernetFrame::new_unchecked(&mut out);
    eth_repr.emit(&mut out_eth);
    let mut out_arp = ArpPacket::new_unchecked(out_eth.payload_mut());
    reply_arp.emit(&mut out_arp);
    Some(out)
}

/// Builds an ICMPv4 Echo Reply Ethernet frame if `frame` is an Echo Request to `10.0.2.2` or `10.0.2.3`.
pub fn build_icmp_echo_reply(frame: &[u8]) -> Option<Vec<u8>> {
    let eth = EthernetFrame::new_checked(frame).ok()?;
    if eth.ethertype() != EthernetProtocol::Ipv4 {
        return None;
    }
    let ip_pkt = Ipv4Packet::new_checked(eth.payload()).ok()?;
    if ip_pkt.next_header() != IpProtocol::Icmp {
        return None;
    }
    let dst = ip_pkt.dst_addr();
    if dst != GATEWAY_IP && dst != DNS_IP {
        return None;
    }
    let icmp_pkt = Icmpv4Packet::new_checked(ip_pkt.payload()).ok()?;
    if icmp_pkt.msg_type() != Icmpv4Message::EchoRequest || icmp_pkt.msg_code() != 0 {
        return None;
    }
    let icmp_repr = Icmpv4Repr::parse(&icmp_pkt, &ChecksumCapabilities::default()).ok()?;
    let Icmpv4Repr::EchoRequest {
        ident,
        seq_no,
        data,
    } = icmp_repr
    else {
        return None;
    };

    let reply_icmp = Icmpv4Repr::EchoReply {
        ident,
        seq_no,
        data,
    };
    let reply_ip = Ipv4Repr {
        src_addr: ip_pkt.dst_addr(),
        dst_addr: ip_pkt.src_addr(),
        next_header: IpProtocol::Icmp,
        payload_len: reply_icmp.buffer_len(),
        hop_limit: 64,
    };
    let reply_eth = EthernetRepr {
        src_addr: EthernetAddress(GATEWAY_MAC),
        dst_addr: eth.src_addr(),
        ethertype: EthernetProtocol::Ipv4,
    };

    let total = reply_eth.buffer_len() + reply_ip.buffer_len() + reply_icmp.buffer_len();
    let mut out = vec![0u8; total];
    let mut out_eth = EthernetFrame::new_unchecked(&mut out);
    reply_eth.emit(&mut out_eth);
    let mut out_ip = Ipv4Packet::new_unchecked(out_eth.payload_mut());
    reply_ip.emit(&mut out_ip, &ChecksumCapabilities::default());
    let mut out_icmp = Icmpv4Packet::new_unchecked(out_ip.payload_mut());
    reply_icmp.emit(&mut out_icmp, &ChecksumCapabilities::default());
    Some(out)
}

/// Wraps a UDP payload into a complete Ethernet + IPv4 + UDP frame with valid checksums.
pub fn build_udp_ipv4_frame(
    src_mac: [u8; 6],
    dst_mac: [u8; 6],
    src_ip: Ipv4Addr,
    src_port: u16,
    dst_ip: Ipv4Addr,
    dst_port: u16,
    payload: &[u8],
) -> Vec<u8> {
    let udp_repr = UdpRepr { src_port, dst_port };
    let udp_len = udp_repr.header_len() + payload.len();
    let ip_repr = Ipv4Repr {
        src_addr: src_ip,
        dst_addr: dst_ip,
        next_header: IpProtocol::Udp,
        payload_len: udp_len,
        hop_limit: 64,
    };
    let eth_repr = EthernetRepr {
        src_addr: EthernetAddress(src_mac),
        dst_addr: EthernetAddress(dst_mac),
        ethertype: EthernetProtocol::Ipv4,
    };

    let total = eth_repr.buffer_len() + ip_repr.buffer_len() + udp_len;
    let mut out = vec![0u8; total];
    let mut out_eth = EthernetFrame::new_unchecked(&mut out);
    eth_repr.emit(&mut out_eth);
    let mut out_ip = Ipv4Packet::new_unchecked(out_eth.payload_mut());
    ip_repr.emit(&mut out_ip, &ChecksumCapabilities::default());
    let mut out_udp = UdpPacket::new_unchecked(out_ip.payload_mut());
    udp_repr.emit(
        &mut out_udp,
        &IpAddress::Ipv4(ip_repr.src_addr),
        &IpAddress::Ipv4(ip_repr.dst_addr),
        payload.len(),
        |buf| buf.copy_from_slice(payload),
        &ChecksumCapabilities::default(),
    );
    out
}

/// Processes a guest DHCPv4 request (`DHCPDISCOVER` -> `DHCPOFFER`, `DHCPREQUEST` -> `DHCPACK`)
/// and returns the complete reply Ethernet frame if applicable.
pub fn build_dhcp_reply(frame: &[u8]) -> Option<Vec<u8>> {
    const DHCP_MAGIC: [u8; 4] = [99, 130, 83, 99];
    const DHCP_DISCOVER: u8 = 1;
    const DHCP_OFFER: u8 = 2;
    const DHCP_REQUEST: u8 = 3;
    const DHCP_ACK: u8 = 5;

    let eth = EthernetFrame::new_checked(frame).ok()?;
    if eth.ethertype() != EthernetProtocol::Ipv4 {
        return None;
    }
    let ip_pkt = Ipv4Packet::new_checked(eth.payload()).ok()?;
    if ip_pkt.next_header() != IpProtocol::Udp {
        return None;
    }
    let udp_pkt = UdpPacket::new_checked(ip_pkt.payload()).ok()?;
    if udp_pkt.src_port() != 68 || udp_pkt.dst_port() != 67 {
        return None;
    }
    let req = udp_pkt.payload();
    if req.len() < 240 || req[0] != 1 || req[1] != 1 || req[2] != 6 || req[236..240] != DHCP_MAGIC {
        return None;
    }

    // Parse Option 53 (DHCP Message Type).
    let mut msg_type = None;
    let mut pos = 240usize;
    while pos < req.len() {
        let opt = req[pos];
        if opt == 255 {
            break;
        }
        if opt == 0 {
            pos += 1;
            continue;
        }
        if pos + 1 >= req.len() {
            break;
        }
        let len = usize::from(req[pos + 1]);
        if pos + 2 + len > req.len() {
            break;
        }
        if opt == 53 && len == 1 {
            msg_type = Some(req[pos + 2]);
        }
        pos += 2 + len;
    }

    let reply_type = match msg_type {
        Some(DHCP_DISCOVER) => DHCP_OFFER,
        Some(DHCP_REQUEST) => DHCP_ACK,
        _ => return None,
    };

    let flags = u16::from_be_bytes([req[10], req[11]]);
    let broadcast = (flags & 0x8000) != 0;
    let mut chaddr = [0u8; 6];
    chaddr.copy_from_slice(&req[28..34]);

    let mut reply = vec![0u8; 300];
    reply[0] = 2; // BOOTREPLY
    reply[1] = 1; // Ethernet
    reply[2] = 6; // MAC len
    reply[3] = 0; // hops
    reply[4..8].copy_from_slice(&req[4..8]); // xid
    reply[10..12].copy_from_slice(&req[10..12]); // flags
    reply[16..20].copy_from_slice(&GUEST_IP.octets()); // yiaddr
    reply[20..24].copy_from_slice(&GATEWAY_IP.octets()); // siaddr
    reply[28..44].copy_from_slice(&req[28..44]); // chaddr
    reply[236..240].copy_from_slice(&DHCP_MAGIC);

    let mut w = 240usize;
    // Option 53: DHCP Message Type
    reply[w..w + 3].copy_from_slice(&[53, 1, reply_type]);
    w += 3;
    // Option 54: Server Identifier
    reply[w..w + 2].copy_from_slice(&[54, 4]);
    reply[w + 2..w + 6].copy_from_slice(&GATEWAY_IP.octets());
    w += 6;
    // Option 51: Lease Time
    reply[w..w + 2].copy_from_slice(&[51, 4]);
    reply[w + 2..w + 6].copy_from_slice(&DHCP_LEASE_SECS.to_be_bytes());
    w += 6;
    // Option 1: Subnet Mask
    reply[w..w + 2].copy_from_slice(&[1, 4]);
    reply[w + 2..w + 6].copy_from_slice(&SUBNET_MASK.octets());
    w += 6;
    // Option 3: Router
    reply[w..w + 2].copy_from_slice(&[3, 4]);
    reply[w + 2..w + 6].copy_from_slice(&GATEWAY_IP.octets());
    w += 6;
    // Option 6: DNS Server
    reply[w..w + 2].copy_from_slice(&[6, 4]);
    reply[w + 2..w + 6].copy_from_slice(&DNS_IP.octets());
    w += 6;
    // End option
    reply[w] = 255;

    let (dst_mac, dst_ip) = if broadcast {
        ([0xFF; 6], Ipv4Addr::BROADCAST)
    } else {
        (chaddr, GUEST_IP)
    };

    Some(build_udp_ipv4_frame(
        GATEWAY_MAC,
        dst_mac,
        GATEWAY_IP,
        67,
        dst_ip,
        68,
        &reply,
    ))
}

/// Virtual Ethernet PHY bridging `smoltcp` to in-memory RX/TX frame queues.
struct VirtualPhy {
    rx_queue: VecDeque<Vec<u8>>,
    tx_queue: VecDeque<Vec<u8>>,
}

impl VirtualPhy {
    fn new() -> Self {
        Self {
            rx_queue: VecDeque::new(),
            tx_queue: VecDeque::new(),
        }
    }
}

struct VirtualRxToken(Vec<u8>);

impl RxToken for VirtualRxToken {
    fn consume<R, F>(self, f: F) -> R
    where
        F: FnOnce(&[u8]) -> R,
    {
        f(&self.0)
    }
}

struct VirtualTxToken<'a>(&'a mut VecDeque<Vec<u8>>);

impl TxToken for VirtualTxToken<'_> {
    fn consume<R, F>(self, len: usize, f: F) -> R
    where
        F: FnOnce(&mut [u8]) -> R,
    {
        let mut buf = vec![0u8; len];
        let res = f(&mut buf);
        self.0.push_back(buf);
        res
    }
}

impl Device for VirtualPhy {
    type RxToken<'a>
        = VirtualRxToken
    where
        Self: 'a;
    type TxToken<'a>
        = VirtualTxToken<'a>
    where
        Self: 'a;

    fn receive(
        &mut self,
        _timestamp: SmolInstant,
    ) -> Option<(Self::RxToken<'_>, Self::TxToken<'_>)> {
        let frame = self.rx_queue.pop_front()?;
        Some((VirtualRxToken(frame), VirtualTxToken(&mut self.tx_queue)))
    }

    fn transmit(&mut self, _timestamp: SmolInstant) -> Option<Self::TxToken<'_>> {
        Some(VirtualTxToken(&mut self.tx_queue))
    }

    fn capabilities(&self) -> DeviceCapabilities {
        let mut caps = DeviceCapabilities::default();
        caps.medium = Medium::Ethernet;
        caps.max_transmission_unit = ETHERNET_MTU;
        caps.checksum = ChecksumCapabilities::default();
        caps
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
struct TcpFlowKey {
    guest_ip: Ipv4Addr,
    guest_port: u16,
    remote_ip: Ipv4Addr,
    remote_port: u16,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
struct UdpFlowKey {
    guest_ip: Ipv4Addr,
    guest_port: u16,
    remote_ip: Ipv4Addr,
    remote_port: u16,
}

struct UdpFlow {
    socket: UdpSocket,
    last_active: Instant,
}

struct TcpProxyConn {
    handle: SocketHandle,
    host: TcpStream,
    outbound_key: Option<TcpFlowKey>,
    to_host: VecDeque<u8>,
    to_guest: VecDeque<u8>,
    host_eof: bool,
    host_shutdown_write: bool,
    guest_closed: bool,
    dead: bool,
}

type ConnectResult = (TcpFlowKey, io::Result<TcpStream>);

struct PendingConnect {
    syn_frame: Vec<u8>,
}

struct ForwardListener {
    listener: TcpListener,
    guest_port: u16,
}

/// Pre-bound networking resources ready to spawn the user-mode network worker thread.
pub struct PreparedNetStack {
    guest_mac: [u8; 6],
    listeners: Vec<ForwardListener>,
    pub bound_forwards: Vec<BoundPortForward>,
    host_dns: SocketAddrV4,
}

impl PreparedNetStack {
    /// Binds all configured `--port-forward` listeners on `127.0.0.1` immediately so
    /// ephemeral (`0`) host ports are known before emitting the control plane `ready` event.
    pub fn bind(config: &NetConfig) -> Result<Self, String> {
        let mut listeners = Vec::with_capacity(config.port_forwards.len());
        let mut bound_forwards = Vec::with_capacity(config.port_forwards.len());

        for pf in &config.port_forwards {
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
            listeners,
            bound_forwards,
            host_dns,
        })
    }

    /// Runs the user-mode network worker loop until `stop` becomes `true`.
    ///
    /// Receives guest TX frames from `tx_rx` and delivers host-to-guest RX frames via `send_rx`.
    pub fn run_worker<F>(self, tx_rx: Receiver<Vec<u8>>, mut send_rx: F, stop: Arc<AtomicBool>)
    where
        F: FnMut(Vec<u8>),
    {
        let start = Instant::now();
        let now_smol = |t: Instant| -> SmolInstant {
            let ms = t.saturating_duration_since(start).as_millis();
            SmolInstant::from_millis(i64::try_from(ms).unwrap_or(i64::MAX))
        };

        let mut phy = VirtualPhy::new();
        let mut iface_cfg =
            IfaceConfig::new(HardwareAddress::Ethernet(EthernetAddress(GATEWAY_MAC)));
        iface_cfg.random_seed = 0x5245_494D_5356_4D4D ^ u64::from(std::process::id());
        let mut iface = Interface::new(iface_cfg, &mut phy, now_smol(start));
        iface.set_any_ip(true);
        iface.update_ip_addrs(|addrs| {
            let _ = addrs.push(IpCidr::new(IpAddress::Ipv4(GATEWAY_IP), 24));
            let _ = addrs.push(IpCidr::new(IpAddress::Ipv4(DNS_IP), 24));
        });

        let mut sockets = SocketSet::new(Vec::new());
        let mut tcp_conns: Vec<TcpProxyConn> = Vec::new();
        let mut active_outbound: HashMap<TcpFlowKey, SocketHandle> = HashMap::new();
        let mut pending_connects: HashMap<TcpFlowKey, PendingConnect> = HashMap::new();
        let (connect_tx, connect_rx): (Sender<ConnectResult>, Receiver<ConnectResult>) =
            mpsc::channel();
        let mut udp_flows: HashMap<UdpFlowKey, UdpFlow> = HashMap::new();
        let mut guest_mac = self.guest_mac;
        let mut next_ephemeral: u16 = 49_152;
        let mut scratch_buf = vec![0u8; 16_384];
        let mut udp_buf = vec![0u8; 2048];
        let mut last_udp_gc = start;

        while !stop.load(Ordering::Acquire) {
            let wait_dur =
                if !tcp_conns.is_empty() || !pending_connects.is_empty() || !udp_flows.is_empty() {
                    Duration::from_millis(1)
                } else {
                    Duration::from_millis(5)
                };

            // 1. Drain guest TX frames (blocking briefly on first frame so idle CPU stays near 0).
            let mut guest_frames = Vec::new();
            match tx_rx.recv_timeout(wait_dur) {
                Ok(frame) => {
                    guest_frames.push(frame);
                    while let Ok(more) = tx_rx.try_recv() {
                        guest_frames.push(more);
                        if guest_frames.len() >= 64 {
                            break;
                        }
                    }
                }
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => break,
            }

            let now = Instant::now();
            let smol_now = now_smol(now);

            for frame in guest_frames {
                if let Ok(eth) = EthernetFrame::new_checked(&frame) {
                    let src = eth.src_addr().0;
                    if (src[0] & 1) == 0 && src != [0; 6] {
                        guest_mac = src;
                    }
                }
                let total_tcp = tcp_conns.len() + pending_connects.len();
                process_guest_frame(
                    frame,
                    &mut phy,
                    &mut send_rx,
                    &mut udp_flows,
                    &active_outbound,
                    &mut pending_connects,
                    &connect_tx,
                    self.host_dns,
                    now,
                    total_tcp,
                );
            }

            // 2. Complete asynchronous outbound TCP connects.
            while let Ok((key, res)) = connect_rx.try_recv() {
                let Some(pending) = pending_connects.remove(&key) else {
                    continue;
                };
                match res {
                    Ok(stream) => {
                        let _ = stream.set_nonblocking(true);
                        let _ = stream.set_nodelay(true);
                        let mut sock = TcpSocket::new(
                            TcpSocketBuffer::new(vec![0u8; TCP_SOCKET_BUF_BYTES]),
                            TcpSocketBuffer::new(vec![0u8; TCP_SOCKET_BUF_BYTES]),
                        );
                        let listen_ep = IpListenEndpoint {
                            addr: Some(IpAddress::Ipv4(key.remote_ip)),
                            port: key.remote_port,
                        };
                        if sock.listen(listen_ep).is_ok() {
                            let handle = sockets.add(sock);
                            active_outbound.insert(key, handle);
                            tcp_conns.push(TcpProxyConn {
                                handle,
                                host: stream,
                                outbound_key: Some(key),
                                to_host: VecDeque::new(),
                                to_guest: VecDeque::new(),
                                host_eof: false,
                                host_shutdown_write: false,
                                guest_closed: false,
                                dead: false,
                            });
                            // Replay saved SYN immediately so THIS listening socket transitions
                            // into SynReceived before any subsequent connect for the same target.
                            phy.rx_queue.push_back(pending.syn_frame);
                            iface.poll(smol_now, &mut phy, &mut sockets);
                        } else {
                            phy.rx_queue.push_back(pending.syn_frame);
                        }
                    }
                    Err(_) => {
                        // Replay SYN without a listening socket -> smoltcp emits TCP RST.
                        phy.rx_queue.push_back(pending.syn_frame);
                    }
                }
            }

            // 3. Accept incoming host-to-guest port-forward connections on 127.0.0.1.
            for fl in &self.listeners {
                loop {
                    match fl.listener.accept() {
                        Ok((stream, _peer)) => {
                            if tcp_conns.len() + pending_connects.len() >= MAX_TCP_CONNS {
                                drop(stream);
                                break;
                            }
                            let _ = stream.set_nonblocking(true);
                            let _ = stream.set_nodelay(true);
                            let local_port = next_ephemeral;
                            next_ephemeral = if next_ephemeral >= 64_999 {
                                49_152
                            } else {
                                next_ephemeral + 1
                            };
                            let mut sock = TcpSocket::new(
                                TcpSocketBuffer::new(vec![0u8; TCP_SOCKET_BUF_BYTES]),
                                TcpSocketBuffer::new(vec![0u8; TCP_SOCKET_BUF_BYTES]),
                            );
                            let remote_ep = (GUEST_IP, fl.guest_port);
                            let local_ep = (GATEWAY_IP, local_port);
                            if sock.connect(iface.context(), remote_ep, local_ep).is_ok() {
                                let handle = sockets.add(sock);
                                tcp_conns.push(TcpProxyConn {
                                    handle,
                                    host: stream,
                                    outbound_key: None,
                                    to_host: VecDeque::new(),
                                    to_guest: VecDeque::new(),
                                    host_eof: false,
                                    host_shutdown_write: false,
                                    guest_closed: false,
                                    dead: false,
                                });
                            }
                        }
                        Err(ref e) if e.kind() == io::ErrorKind::WouldBlock => break,
                        Err(_) => break,
                    }
                }
            }

            // 4. Poll smoltcp ingress/egress once before pumping sockets.
            iface.poll(smol_now, &mut phy, &mut sockets);

            // 5. Pump TCP bytes bidirectionally between host TcpStreams and smoltcp sockets.
            let mut idx = 0;
            while idx < tcp_conns.len() {
                let remove = {
                    let conn = &mut tcp_conns[idx];
                    let sock = sockets.get_mut::<TcpSocket>(conn.handle);
                    pump_tcp_conn(conn, sock, &mut scratch_buf)
                };
                if remove {
                    let conn = tcp_conns.swap_remove(idx);
                    if let Some(key) = conn.outbound_key {
                        active_outbound.remove(&key);
                    }
                    sockets.remove(conn.handle);
                } else {
                    idx += 1;
                }
            }

            // 6. Poll smoltcp again to emit any newly queued segments/FINs/RSTs.
            iface.poll(smol_now, &mut phy, &mut sockets);

            // 7. Deliver all smoltcp TX frames into guest RX.
            while let Some(frame) = phy.tx_queue.pop_front() {
                send_rx(frame);
            }

            // 8. Poll UDP NAT sockets for host replies and expire idle flows.
            for (&key, flow) in &mut udp_flows {
                loop {
                    match flow.socket.recv(&mut udp_buf) {
                        Ok(n) => {
                            flow.last_active = now;
                            let reply = build_udp_ipv4_frame(
                                GATEWAY_MAC,
                                guest_mac,
                                key.remote_ip,
                                key.remote_port,
                                key.guest_ip,
                                key.guest_port,
                                &udp_buf[..n],
                            );
                            send_rx(reply);
                        }
                        Err(ref e) if e.kind() == io::ErrorKind::WouldBlock => break,
                        Err(_) => break,
                    }
                }
            }
            if now.saturating_duration_since(last_udp_gc) >= Duration::from_secs(10) {
                udp_flows
                    .retain(|_, f| now.saturating_duration_since(f.last_active) < UDP_IDLE_TIMEOUT);
                last_udp_gc = now;
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn process_guest_frame<F>(
    frame: Vec<u8>,
    phy: &mut VirtualPhy,
    send_rx: &mut F,
    udp_flows: &mut HashMap<UdpFlowKey, UdpFlow>,
    active_outbound: &HashMap<TcpFlowKey, SocketHandle>,
    pending_connects: &mut HashMap<TcpFlowKey, PendingConnect>,
    connect_tx: &Sender<ConnectResult>,
    host_dns: SocketAddrV4,
    now: Instant,
    total_tcp_count: usize,
) where
    F: FnMut(Vec<u8>),
{
    let Ok(eth) = EthernetFrame::new_checked(&frame) else {
        return;
    };
    match eth.ethertype() {
        EthernetProtocol::Arp => {
            // Answer ARP requests for gateway (10.0.2.2) / DNS (10.0.2.3) directly and
            // forward only ARP replies targeting our IPs into smoltcp so `any_ip = true`
            // NEVER spoofs ARP replies for the guest's own IP (10.0.2.15).
            if let Some(reply) = build_arp_reply(&frame) {
                send_rx(reply);
                // Convert request into an ARP Reply frame for smoltcp's neighbor_cache
                // without triggering a duplicate reply on the wire.
                let mut cache_frame = frame;
                if let Ok(mut eth_mut) = EthernetFrame::new_checked(&mut cache_frame)
                    && let Ok(mut arp_mut) = ArpPacket::new_checked(eth_mut.payload_mut())
                {
                    arp_mut.set_operation(ArpOperation::Reply);
                    phy.rx_queue.push_back(cache_frame);
                }
            } else if let Ok(arp_pkt) = ArpPacket::new_checked(eth.payload())
                && let Ok(ArpRepr::EthernetIpv4 {
                    operation: ArpOperation::Reply,
                    target_protocol_addr,
                    ..
                }) = ArpRepr::parse(&arp_pkt)
                && (target_protocol_addr == GATEWAY_IP || target_protocol_addr == DNS_IP)
            {
                phy.rx_queue.push_back(frame);
            }
        }
        EthernetProtocol::Ipv4 => {
            let Ok(ip_pkt) = Ipv4Packet::new_checked(eth.payload()) else {
                return;
            };
            let src_ip = ip_pkt.src_addr();
            let dst_ip = ip_pkt.dst_addr();
            match ip_pkt.next_header() {
                IpProtocol::Icmp => {
                    if let Some(reply) = build_icmp_echo_reply(&frame) {
                        send_rx(reply);
                    }
                }
                IpProtocol::Udp => {
                    if let Some(dhcp_reply) = build_dhcp_reply(&frame) {
                        send_rx(dhcp_reply);
                        return;
                    }
                    let Ok(udp_pkt) = UdpPacket::new_checked(ip_pkt.payload()) else {
                        return;
                    };
                    if dst_ip.is_broadcast() || dst_ip.is_multicast() || dst_ip == GUEST_IP {
                        return;
                    }
                    let key = UdpFlowKey {
                        guest_ip: src_ip,
                        guest_port: udp_pkt.src_port(),
                        remote_ip: dst_ip,
                        remote_port: udp_pkt.dst_port(),
                    };
                    let host_target = if dst_ip == DNS_IP && key.remote_port == 53 {
                        host_dns
                    } else if dst_ip == GATEWAY_IP {
                        SocketAddrV4::new(Ipv4Addr::LOCALHOST, key.remote_port)
                    } else {
                        SocketAddrV4::new(dst_ip, key.remote_port)
                    };
                    let payload = udp_pkt.payload();
                    if let Some(flow) = udp_flows.get_mut(&key) {
                        flow.last_active = now;
                        let _ = flow.socket.send(payload);
                    } else if udp_flows.len() < MAX_UDP_FLOWS
                        && let Ok(sock) = UdpSocket::bind("0.0.0.0:0")
                        && sock.set_nonblocking(true).is_ok()
                        && sock.connect(host_target).is_ok()
                    {
                        let _ = sock.send(payload);
                        udp_flows.insert(
                            key,
                            UdpFlow {
                                socket: sock,
                                last_active: now,
                            },
                        );
                    }
                }
                IpProtocol::Tcp => {
                    let Ok(tcp_pkt) = TcpPacket::new_checked(ip_pkt.payload()) else {
                        return;
                    };
                    if tcp_pkt.syn() && !tcp_pkt.ack() {
                        let key = TcpFlowKey {
                            guest_ip: src_ip,
                            guest_port: tcp_pkt.src_port(),
                            remote_ip: dst_ip,
                            remote_port: tcp_pkt.dst_port(),
                        };
                        if active_outbound.contains_key(&key) {
                            phy.rx_queue.push_back(frame);
                            return;
                        }
                        if pending_connects.contains_key(&key) {
                            // Retransmitted SYN while host connect is still in flight.
                            return;
                        }
                        if dst_ip == GUEST_IP
                            || dst_ip.is_broadcast()
                            || dst_ip.is_multicast()
                            || total_tcp_count >= MAX_TCP_CONNS
                        {
                            // Let smoltcp emit TCP RST.
                            phy.rx_queue.push_back(frame);
                            return;
                        }
                        let target = if dst_ip == GATEWAY_IP {
                            SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::LOCALHOST, key.remote_port))
                        } else if dst_ip == DNS_IP && key.remote_port == 53 {
                            SocketAddr::V4(host_dns)
                        } else {
                            SocketAddr::V4(SocketAddrV4::new(dst_ip, key.remote_port))
                        };
                        pending_connects.insert(key, PendingConnect { syn_frame: frame });
                        let tx = connect_tx.clone();
                        let _ = std::thread::Builder::new()
                            .name("reims-net-dial".to_owned())
                            .spawn(move || {
                                let res = TcpStream::connect_timeout(&target, TCP_CONNECT_TIMEOUT);
                                let _ = tx.send((key, res));
                            });
                        return;
                    }
                    // Non-SYN TCP packets (ACK, PSH, FIN, RST, SYN-ACK for port forwards) go to smoltcp.
                    phy.rx_queue.push_back(frame);
                }
                _ => {}
            }
        }
        _ => {}
    }
}

/// Pumps data in both directions between a `smoltcp` TCP socket and a host non-blocking `TcpStream`.
/// Returns `true` when the connection is fully closed/dead and should be removed.
fn pump_tcp_conn(conn: &mut TcpProxyConn, sock: &mut TcpSocket<'_>, scratch: &mut [u8]) -> bool {
    // 1. Guest -> Host: read from smoltcp into `to_host` buffer.
    if sock.can_recv() && conn.to_host.len() < 32_768 {
        let cap = (32_768 - conn.to_host.len()).min(scratch.len());
        if let Ok(n) = sock.recv_slice(&mut scratch[..cap])
            && n > 0
        {
            conn.to_host.extend(&scratch[..n]);
        }
    }

    // Flush `to_host` to host TcpStream.
    while !conn.to_host.is_empty() {
        let (front, _) = conn.to_host.as_slices();
        match conn.host.write(front) {
            Ok(0) => {
                sock.abort();
                conn.dead = true;
                return true;
            }
            Ok(n) => {
                conn.to_host.drain(..n);
            }
            Err(ref e) if e.kind() == io::ErrorKind::WouldBlock => break,
            Err(_) => {
                sock.abort();
                conn.dead = true;
                return true;
            }
        }
    }

    // Propagate guest FIN -> host Shutdown::Write once all buffered guest bytes are flushed.
    if !conn.host_shutdown_write
        && conn.to_host.is_empty()
        && matches!(
            sock.state(),
            tcp::State::CloseWait | tcp::State::LastAck | tcp::State::Closed
        )
    {
        let _ = conn.host.shutdown(Shutdown::Write);
        conn.host_shutdown_write = true;
    }

    // 2. Host -> Guest: read from host TcpStream into `to_guest` buffer.
    if !conn.host_eof && conn.to_guest.len() < 32_768 {
        let cap = (32_768 - conn.to_guest.len()).min(scratch.len());
        match conn.host.read(&mut scratch[..cap]) {
            Ok(0) => conn.host_eof = true,
            Ok(n) => conn.to_guest.extend(&scratch[..n]),
            Err(ref e) if e.kind() == io::ErrorKind::WouldBlock => {}
            Err(_) => {
                sock.abort();
                conn.dead = true;
                return true;
            }
        }
    }

    // Flush `to_guest` into smoltcp socket.
    while !conn.to_guest.is_empty() && sock.can_send() {
        let (front, _) = conn.to_guest.as_slices();
        match sock.send_slice(front) {
            Ok(0) => break,
            Ok(n) => {
                conn.to_guest.drain(..n);
            }
            Err(_) => {
                sock.abort();
                conn.dead = true;
                return true;
            }
        }
    }

    // Propagate host EOF -> guest FIN once all buffered host bytes are queued into smoltcp.
    if conn.host_eof && conn.to_guest.is_empty() && !conn.guest_closed && sock.is_open() {
        sock.close();
        conn.guest_closed = true;
    }

    if conn.dead || sock.state() == tcp::State::Closed {
        return true;
    }
    if sock.state() == tcp::State::TimeWait && conn.to_host.is_empty() && conn.to_guest.is_empty() {
        return true;
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_port_forward_and_enforces_loopback_only() {
        assert_eq!(
            PortForwardSpec::parse("8080:80").unwrap(),
            PortForwardSpec {
                host_port: 8080,
                guest_port: 80
            }
        );
        assert_eq!(
            PortForwardSpec::parse("127.0.0.1:0:8080").unwrap(),
            PortForwardSpec {
                host_port: 0,
                guest_port: 8080
            }
        );
        assert!(PortForwardSpec::parse("0.0.0.0:8080:80").is_err());
        assert!(PortForwardSpec::parse("192.168.1.10:8080:80").is_err());
        assert!(PortForwardSpec::parse("127.0.0.1:8080:0").is_err());
        assert!(PortForwardSpec::parse("bad").is_err());
    }

    #[test]
    fn parses_valid_unicast_mac_and_rejects_multicast() {
        assert_eq!(
            parse_mac("52:54:00:aa:bb:cc").unwrap(),
            [0x52, 0x54, 0x00, 0xAA, 0xBB, 0xCC]
        );
        assert!(parse_mac("01:00:5e:00:00:01").is_err()); // multicast
        assert!(parse_mac("00:00:00:00:00:00").is_err()); // zero
        assert!(parse_mac("52:54:00:aa:bb").is_err());
    }

    #[test]
    fn arp_responder_replies_for_gateway_and_dns_only() {
        let make_arp_req = |target: Ipv4Addr| {
            let req = ArpRepr::EthernetIpv4 {
                operation: ArpOperation::Request,
                source_hardware_addr: EthernetAddress(DEFAULT_GUEST_MAC),
                source_protocol_addr: GUEST_IP,
                target_hardware_addr: EthernetAddress([0; 6]),
                target_protocol_addr: target,
            };
            let eth = EthernetRepr {
                src_addr: EthernetAddress(DEFAULT_GUEST_MAC),
                dst_addr: EthernetAddress([0xFF; 6]),
                ethertype: EthernetProtocol::Arp,
            };
            let mut buf = vec![0u8; eth.buffer_len() + req.buffer_len()];
            let mut f = EthernetFrame::new_unchecked(&mut buf);
            eth.emit(&mut f);
            let mut a = ArpPacket::new_unchecked(f.payload_mut());
            req.emit(&mut a);
            buf
        };

        let reply_gw = build_arp_reply(&make_arp_req(GATEWAY_IP)).expect("expected ARP reply");
        let eth = EthernetFrame::new_checked(&reply_gw).unwrap();
        assert_eq!(eth.src_addr().0, GATEWAY_MAC);
        assert_eq!(eth.dst_addr().0, DEFAULT_GUEST_MAC);
        let arp = ArpRepr::parse(&ArpPacket::new_checked(eth.payload()).unwrap()).unwrap();
        match arp {
            ArpRepr::EthernetIpv4 {
                operation,
                source_hardware_addr,
                source_protocol_addr,
                target_hardware_addr,
                target_protocol_addr,
            } => {
                assert_eq!(operation, ArpOperation::Reply);
                assert_eq!(source_hardware_addr.0, GATEWAY_MAC);
                assert_eq!(source_protocol_addr, GATEWAY_IP);
                assert_eq!(target_hardware_addr.0, DEFAULT_GUEST_MAC);
                assert_eq!(target_protocol_addr, GUEST_IP);
            }
            _ => panic!("unexpected ARP representation"),
        }

        assert!(build_arp_reply(&make_arp_req(DNS_IP)).is_some());
        // Must NOT spoof ARP for guest's own IP (DAD).
        assert!(build_arp_reply(&make_arp_req(GUEST_IP)).is_none());
    }

    #[test]
    fn dhcp_server_builds_offer_and_ack() {
        let build_req = |msg_type: u8| {
            let mut bootp = vec![0u8; 300];
            bootp[0] = 1; // BOOTREQUEST
            bootp[1] = 1;
            bootp[2] = 6;
            bootp[4..8].copy_from_slice(&0x1234_5678u32.to_be_bytes());
            bootp[28..34].copy_from_slice(&DEFAULT_GUEST_MAC);
            bootp[236..240].copy_from_slice(&[99, 130, 83, 99]);
            bootp[240..244].copy_from_slice(&[53, 1, msg_type, 255]);
            build_udp_ipv4_frame(
                DEFAULT_GUEST_MAC,
                [0xFF; 6],
                Ipv4Addr::UNSPECIFIED,
                68,
                Ipv4Addr::BROADCAST,
                67,
                &bootp,
            )
        };

        for (req_type, exp_reply) in [(1u8, 2u8), (3u8, 5u8)] {
            let reply_frame = build_dhcp_reply(&build_req(req_type)).expect("expected DHCP reply");
            let eth = EthernetFrame::new_checked(&reply_frame).unwrap();
            let ip = Ipv4Packet::new_checked(eth.payload()).unwrap();
            assert_eq!(ip.src_addr(), GATEWAY_IP);
            assert!(ip.verify_checksum());
            let udp = UdpPacket::new_checked(ip.payload()).unwrap();
            assert_eq!(udp.src_port(), 67);
            assert_eq!(udp.dst_port(), 68);
            let p = udp.payload();
            assert_eq!(p[0], 2); // BOOTREPLY
            assert_eq!(&p[4..8], &0x1234_5678u32.to_be_bytes());
            assert_eq!(&p[16..20], &GUEST_IP.octets());
            assert_eq!(&p[240..243], &[53, 1, exp_reply]);
        }
    }

    #[test]
    fn icmp_responder_answers_echo_request_to_gateway() {
        let payload = b"reims-ping";
        let req_icmp = Icmpv4Repr::EchoRequest {
            ident: 0x1337,
            seq_no: 7,
            data: payload,
        };
        let req_ip = Ipv4Repr {
            src_addr: GUEST_IP,
            dst_addr: GATEWAY_IP,
            next_header: IpProtocol::Icmp,
            payload_len: req_icmp.buffer_len(),
            hop_limit: 64,
        };
        let req_eth = EthernetRepr {
            src_addr: EthernetAddress(DEFAULT_GUEST_MAC),
            dst_addr: EthernetAddress(GATEWAY_MAC),
            ethertype: EthernetProtocol::Ipv4,
        };
        let mut frame =
            vec![0u8; req_eth.buffer_len() + req_ip.buffer_len() + req_icmp.buffer_len()];
        let mut e = EthernetFrame::new_unchecked(&mut frame);
        req_eth.emit(&mut e);
        let mut ip = Ipv4Packet::new_unchecked(e.payload_mut());
        req_ip.emit(&mut ip, &ChecksumCapabilities::default());
        let mut icmp = Icmpv4Packet::new_unchecked(ip.payload_mut());
        req_icmp.emit(&mut icmp, &ChecksumCapabilities::default());

        let reply = build_icmp_echo_reply(&frame).expect("expected ICMP echo reply");
        let reth = EthernetFrame::new_checked(&reply).unwrap();
        let rip = Ipv4Packet::new_checked(reth.payload()).unwrap();
        assert_eq!(rip.src_addr(), GATEWAY_IP);
        assert_eq!(rip.dst_addr(), GUEST_IP);
        let ricmp = Icmpv4Packet::new_checked(rip.payload()).unwrap();
        let parsed = Icmpv4Repr::parse(&ricmp, &ChecksumCapabilities::default()).unwrap();
        assert_eq!(
            parsed,
            Icmpv4Repr::EchoReply {
                ident: 0x1337,
                seq_no: 7,
                data: payload
            }
        );
    }
}
