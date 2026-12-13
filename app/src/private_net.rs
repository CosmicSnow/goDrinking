//! Tiny OS adapter for sockets bound to an explicitly selected local IPv4.
//!
//! This module is intentionally standalone until the WSS owner wires it into
//! the app. It never resolves hostnames, changes routes/firewall state, or
//! falls back to ordinary wildcard/default-route sockets.

use std::io;
use std::net::{Ipv4Addr, SocketAddrV4, TcpListener, TcpStream, UdpSocket};
use std::time::Duration;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RouteCapability {
    /// Darwin IP_BOUND_IF applied to a socket, plus an exact local bind.
    DarwinInterfaceBound,
    /// Windows IP_UNICAST_IF egress affinity and exact source bind.
    /// Ingress verification is not included; do not treat this as strict VPN
    /// isolation until the Windows packet-info verifier is integrated.
    WindowsOutboundAffinityOnly,
}

#[cfg(target_os = "macos")]
type NativeRoute = golive_platform_macos::network::Ipv4Route;
#[cfg(target_os = "windows")]
type NativeRoute = golive_platform_windows::Ipv4Route;

/// Explicit local route selection. Construct only from a literal local or
/// remote IPv4; interface identity remains private and cannot be forged.
#[derive(Clone, Debug)]
pub struct PrivateRoute {
    local_ip: Ipv4Addr,
    #[cfg(any(target_os = "macos", target_os = "windows"))]
    native: NativeRoute,
}

impl PrivateRoute {
    /// Select the unique up interface that currently owns this local address.
    pub fn for_local(ip: Ipv4Addr) -> io::Result<Self> {
        #[cfg(target_os = "macos")]
        {
            let native = golive_platform_macos::network::route_for_local_ipv4(ip)?;
            return Ok(Self {
                local_ip: native.local_addr,
                native,
            });
        }
        #[cfg(target_os = "windows")]
        {
            let native = golive_platform_windows::route_for_local_ipv4(ip)?;
            return Ok(Self {
                local_ip: native.local(),
                native,
            });
        }
        #[cfg(not(any(target_os = "macos", target_os = "windows")))]
        {
            let _ = ip;
            Err(unsupported())
        }
    }

    /// Suggest the source route for a literal remote IP without sending data.
    /// The implementation uses a UDP route-selection connect to a dummy port;
    /// no DNS lookup or external packet is performed.
    pub fn for_remote(ip: Ipv4Addr) -> io::Result<Self> {
        #[cfg(target_os = "macos")]
        {
            let native = golive_platform_macos::network::route_for_remote_ipv4(ip)?;
            return Ok(Self {
                local_ip: native.local_addr,
                native,
            });
        }
        #[cfg(target_os = "windows")]
        {
            let native = golive_platform_windows::route_for_remote_ipv4(ip)?;
            return Ok(Self {
                local_ip: native.local(),
                native,
            });
        }
        #[cfg(not(any(target_os = "macos", target_os = "windows")))]
        {
            let _ = ip;
            Err(unsupported())
        }
    }

    pub fn local_ip(&self) -> Ipv4Addr {
        self.local_ip
    }

    /// OS interface identity behind this route (index + name), for
    /// revalidation: a guard must only ever serve the interface it was
    /// selected on — never an implicit route switch.
    pub fn interface_index(&self) -> u32 {
        #[cfg(target_os = "macos")]
        {
            return self.native.interface_index;
        }
        #[cfg(target_os = "windows")]
        {
            return self.native.index();
        }
        #[cfg(not(any(target_os = "macos", target_os = "windows")))]
        {
            unreachable!("unsupported platforms cannot construct a PrivateRoute")
        }
    }

    pub fn interface_name(&self) -> &str {
        #[cfg(target_os = "macos")]
        {
            return self.native.interface_name.as_str();
        }
        #[cfg(target_os = "windows")]
        {
            return self.native.name();
        }
        #[cfg(not(any(target_os = "macos", target_os = "windows")))]
        {
            unreachable!("unsupported platforms cannot construct a PrivateRoute")
        }
    }

    /// Revalidate that a freshly selected route is the SAME interface and
    /// local address as the retained one (no implicit switch after DHCP
    /// renumbering, interface flaps, or VPN changes). Fails closed.
    pub fn same_interface(&self, other: &PrivateRoute) -> bool {
        self.local_ip == other.local_ip
            && self.interface_index() == other.interface_index()
            && self.interface_name() == other.interface_name()
    }

    /// Describes the strongest property currently applied by the platform
    /// helper. Neither capability claims a packet-level ingress verifier.
    pub fn capability(&self) -> RouteCapability {
        #[cfg(target_os = "macos")]
        {
            RouteCapability::DarwinInterfaceBound
        }
        #[cfg(target_os = "windows")]
        {
            RouteCapability::WindowsOutboundAffinityOnly
        }
        #[cfg(not(any(target_os = "macos", target_os = "windows")))]
        {
            unreachable!("unsupported platforms cannot construct a PrivateRoute")
        }
    }

    /// Bind a WSS listener to the exact selected local IPv4 and interface.
    pub fn listen(&self, port: u16) -> io::Result<TcpListener> {
        #[cfg(target_os = "macos")]
        {
            return golive_platform_macos::network::bind_tcp_listener(&self.native, port);
        }
        #[cfg(target_os = "windows")]
        {
            // Keep nonblocking for Tokio::net::TcpListener::from_std.
            return golive_platform_windows::bind_tcp_listener(&self.native, port);
        }
        #[cfg(not(any(target_os = "macos", target_os = "windows")))]
        {
            let _ = port;
            Err(unsupported())
        }
    }

    /// Connect to a literal IPv4 peer with a bounded timeout, source-bound to
    /// this route. WSS callers can pass the returned blocking stream to their
    /// synchronous client; this method performs no hostname resolution.
    pub fn connect(&self, peer: SocketAddrV4, timeout: Duration) -> io::Result<TcpStream> {
        if peer.ip().is_unspecified()
            || peer.ip().is_multicast()
            || *peer.ip() == Ipv4Addr::BROADCAST
            || peer.port() == 0
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "invalid literal TCP peer",
            ));
        }
        #[cfg(target_os = "macos")]
        {
            return golive_platform_macos::network::connect_tcp(&self.native, peer, timeout);
        }
        #[cfg(target_os = "windows")]
        {
            return golive_platform_windows::connect_tcp_blocking(&self.native, peer, timeout);
        }
        #[cfg(not(any(target_os = "macos", target_os = "windows")))]
        {
            let _ = (peer, timeout);
            Err(unsupported())
        }
    }

    /// Create an exactly-bound media UDP socket. Windows currently reports
    /// outbound affinity only; callers requiring strict ingress isolation
    /// must await integration of its packet-info verification worker.
    pub fn bind_media_socket(&self) -> io::Result<GuardedUdp> {
        let socket = self.bind_udp_port(0)?;
        Ok(self.guard_udp(socket))
    }

    /// Exact-source selected-interface bind shared by media and the private
    /// discovery transport. This method never binds a wildcard address.
    fn bind_udp_port(&self, port: u16) -> io::Result<UdpSocket> {
        #[cfg(target_os = "macos")]
        {
            return golive_platform_macos::network::bind_udp(&self.native, port);
        }
        #[cfg(target_os = "windows")]
        {
            return golive_platform_windows::bind_udp(&self.native, port);
        }
        #[cfg(not(any(target_os = "macos", target_os = "windows")))]
        {
            let _ = port;
            Err(unsupported())
        }
    }

    fn guard_udp(&self, socket: UdpSocket) -> GuardedUdp {
        #[cfg(target_os = "macos")]
        {
            GuardedUdp {
                socket,
                capability: self.capability(),
            }
        }
        #[cfg(target_os = "windows")]
        {
            GuardedUdp {
                socket,
                capability: self.capability(),
                native: self.native.clone(),
            }
        }
        #[cfg(not(any(target_os = "macos", target_os = "windows")))]
        {
            let _ = socket;
            unreachable!("unsupported platforms cannot construct a GuardedUdp")
        }
    }

    /// Bind a private exact-port UDP socket for discovery. `into_parts()`
    /// preserves the Windows packet-info receive verifier; callers must not
    /// unwrap the raw socket for receive.
    #[cfg(all(test, any(target_os = "macos", target_os = "windows")))]
    pub(crate) fn bind_discovery_socket(&self, port: u16) -> io::Result<GuardedUdp> {
        Ok(self.guard_udp(self.bind_udp_port(port)?))
    }
}

/// On-link policy for a directly-routed IPv4 peer: the peer must share the
/// local interface's subnet (netmask from the existing `if_addrs` v4
/// entries — never hardcoded ranges, so Hamachi `25/8`, Radmin `26/8` and
/// arbitrary overlays pass exactly like LAN subnets).
///
/// - Loopback-to-loopback is explicitly allowed (local fixture path).
/// - Missing netmask, `/0`, ambiguous local entries, and off-link peers
///   are refused.
/// - A `/32` interface mask names no on-link set (only the local address
///   itself): distinct peers via such interfaces are rejected — routed /32
///   is unsupported in this phase (documented, not silently allowed).
/// - Initial policy is same-interface only: no ordinary fallback and no
///   implicit route switch; callers re-check after any interface change
///   (see `PrivateRoute::same_interface`).
/// - Error strings are fixed (never addresses).
pub fn check_peer_on_link(local: Ipv4Addr, peer: Ipv4Addr) -> io::Result<()> {
    if local.is_loopback() && peer.is_loopback() {
        return Ok(());
    }
    let mask = interface_mask_for(local)?;
    check_prefix_policy(mask, local, peer)
}

/// Pure subnet policy core (no OS contact): shared by [`check_peer_on_link`]
/// and unit tests. `mask` is the interface netmask of `local`.
fn check_prefix_policy(mask: Ipv4Addr, local: Ipv4Addr, peer: Ipv4Addr) -> io::Result<()> {
    if mask == Ipv4Addr::UNSPECIFIED {
        return Err(io_error(
            io::ErrorKind::InvalidInput,
            "máscara ausente ou /0",
        ));
    }
    let prefix = mask.octets().iter().map(|b| b.count_ones()).sum::<u32>();
    if prefix == 0 {
        return Err(io_error(
            io::ErrorKind::InvalidInput,
            "máscara ausente ou /0",
        ));
    }
    if prefix >= 32 {
        return Err(io_error(
            io::ErrorKind::InvalidInput,
            "rota /32 sem vizinhos diretos (não suportado)",
        ));
    }
    let m = u32::from_be_bytes(mask.octets());
    let on_link =
        (u32::from_be_bytes(local.octets()) & m) == (u32::from_be_bytes(peer.octets()) & m);
    if !on_link {
        return Err(io_error(
            io::ErrorKind::InvalidInput,
            "par fora da sub-rede local",
        ));
    }
    Ok(())
}

/// Netmask of the up interface owning `local` (exactly one entry, else
/// missing/ambiguous). Pure lookup — the policy decision lives in
/// [`check_peer_on_link`].
fn interface_mask_for(local: Ipv4Addr) -> io::Result<Ipv4Addr> {
    let mut found: Option<Ipv4Addr> = None;
    let mut ambiguous = false;
    let interfaces = if_addrs::get_if_addrs()
        .map_err(|_| io_error(io::ErrorKind::AddrNotAvailable, "sem interfaces locais"))?;
    for interface in interfaces {
        let if_addrs::IfAddr::V4(v4) = interface.addr else {
            continue;
        };
        if v4.ip != local {
            continue;
        }
        match found {
            None => found = Some(v4.netmask),
            Some(previous) if previous == v4.netmask => {}
            Some(_) => ambiguous = true,
        }
    }
    if ambiguous {
        return Err(io_error(
            io::ErrorKind::InvalidInput,
            "interface ambígua para o endereço local",
        ));
    }
    found.ok_or_else(|| {
        io_error(
            io::ErrorKind::AddrNotAvailable,
            "endereço local sem interface",
        )
    })
}

/// UDP socket produced by the selected-platform route helper. The typed
/// capability explicitly distinguishes Windows egress affinity from Darwin
/// interface binding; it does not imply Windows ingress verification.
pub struct GuardedUdp {
    socket: UdpSocket,
    capability: RouteCapability,
    #[cfg(target_os = "windows")]
    native: NativeRoute,
}

/// Native ingress verifier callback shape consumed by core GuardedUdp.
/// Core owns Tokio readiness/`try_io`; this callback performs one native
/// receive attempt only and must not nest a readiness operation.
pub type IngressVerifier = Box<
    dyn Fn(&tokio::net::UdpSocket, &mut [u8]) -> io::Result<Option<(usize, std::net::SocketAddr)>>
        + Send
        + Sync
        + 'static,
>;

impl GuardedUdp {
    pub fn capability(&self) -> RouteCapability {
        self.capability
    }

    pub fn local_addr(&self) -> io::Result<std::net::SocketAddr> {
        self.socket.local_addr()
    }

    pub fn as_socket(&self) -> &UdpSocket {
        &self.socket
    }

    /// Extract only the bound std socket. On Windows this discards the
    /// ingress verifier; callers must not use it for strict media receive.
    pub fn into_inner(self) -> UdpSocket {
        self.socket
    }

    /// Split into the std socket and optional platform ingress verifier.
    /// On Windows, the closure captures a cloned selected route and calls
    /// only native `try_recv_from`; the core owns `try_io(READABLE, ...)`.
    /// On macOS no packet-info verifier is needed by the existing path.
    pub fn into_parts(self) -> (UdpSocket, Option<IngressVerifier>) {
        #[cfg(target_os = "windows")]
        {
            use std::os::windows::io::AsSocket;
            let route = self.native.clone();
            let verifier: IngressVerifier = Box::new(move |socket, buffer| {
                let borrowed = socket.as_socket();
                golive_platform_windows::try_recv_from(borrowed, &route, buffer)
                    .map(|packet| packet.map(|(size, from)| (size, std::net::SocketAddr::V4(from))))
            });
            return (self.socket, Some(verifier));
        }
        #[cfg(not(target_os = "windows"))]
        {
            (self.socket, None)
        }
    }
}

fn io_error(kind: io::ErrorKind, message: &'static str) -> io::Error {
    io::Error::new(kind, message)
}

fn unsupported() -> io::Error {
    io::Error::new(
        io::ErrorKind::Unsupported,
        "private route sockets are supported only on macOS and Windows",
    )
}

/// Platform-independent on-link policy tests (pure prefix math — no OS
/// contact, so they run everywhere the crate compiles).
#[cfg(test)]
mod on_link_tests {
    use super::{check_prefix_policy, Ipv4Addr};

    fn ip(a: u8, b: u8, c: u8, d: u8) -> Ipv4Addr {
        Ipv4Addr::new(a, b, c, d)
    }

    #[test]
    fn overlay_slash8_ranges_pass() {
        // Hamachi-style 25/8 and Radmin-style 26/8: ordinary unicast, policy
        // is netmask-driven, never a hardcoded range list.
        let m8 = ip(255, 0, 0, 0);
        assert!(check_prefix_policy(m8, ip(25, 10, 0, 5), ip(25, 99, 1, 2)).is_ok());
        assert!(check_prefix_policy(m8, ip(26, 0, 0, 7), ip(26, 200, 3, 4)).is_ok());
        assert!(check_prefix_policy(m8, ip(25, 10, 0, 5), ip(26, 0, 0, 1)).is_err());
    }

    #[test]
    fn lan_slash24_matches() {
        let m24 = ip(255, 255, 255, 0);
        assert!(check_prefix_policy(m24, ip(192, 168, 1, 20), ip(192, 168, 1, 7)).is_ok());
        assert!(check_prefix_policy(m24, ip(192, 168, 1, 20), ip(192, 168, 2, 7)).is_err());
    }

    #[test]
    fn zero_and_slash32_masks_refused() {
        let local = ip(10, 0, 0, 5);
        let peer = ip(10, 0, 0, 6);
        assert!(check_prefix_policy(Ipv4Addr::UNSPECIFIED, local, peer).is_err());
        assert!(check_prefix_policy(ip(0, 0, 0, 0), local, peer).is_err());
        // /32 names no on-link set: routed /32 is unsupported (documented).
        assert!(check_prefix_policy(ip(255, 255, 255, 255), local, local).is_err());
        assert!(check_prefix_policy(ip(255, 255, 255, 255), local, peer).is_err());
    }
}

#[cfg(all(test, target_os = "macos"))]
mod tests {
    use super::*;
    use std::io::{Read, Write};

    #[test]
    fn loopback_peer_is_on_link() {
        // Explicit loopback allowance (local fixture path).
        assert!(check_peer_on_link(Ipv4Addr::LOCALHOST, Ipv4Addr::LOCALHOST).is_ok());
        // Off-link documentation range never passes on loopback.
        assert!(check_peer_on_link(Ipv4Addr::LOCALHOST, Ipv4Addr::new(192, 0, 2, 1)).is_err());
    }

    #[test]
    fn loopback_tcp_udp_bind_and_literal_connect() {
        let route = PrivateRoute::for_local(Ipv4Addr::LOCALHOST).unwrap();
        assert_eq!(route.local_ip(), Ipv4Addr::LOCALHOST);
        assert_eq!(route.capability(), RouteCapability::DarwinInterfaceBound);
        let listener = route.listen(0).unwrap();
        assert_eq!(
            listener.local_addr().unwrap().ip(),
            std::net::IpAddr::V4(route.local_ip())
        );
        listener.set_nonblocking(true).unwrap();
        let peer = match listener.local_addr().unwrap() {
            std::net::SocketAddr::V4(peer) => peer,
            _ => panic!("expected IPv4 listener"),
        };
        let mut client = route.connect(peer, Duration::from_secs(2)).unwrap();
        assert_eq!(
            client.local_addr().unwrap().ip(),
            std::net::IpAddr::V4(route.local_ip())
        );
        let (mut accepted, _) = loop {
            match listener.accept() {
                Ok(pair) => break pair,
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                    std::thread::yield_now();
                }
                Err(error) => panic!("accept failed: {error}"),
            }
        };
        accepted.set_nonblocking(false).unwrap();
        client.write_all(b"private-net").unwrap();
        let mut data = [0u8; 32];
        let count = accepted.read(&mut data).unwrap();
        assert_eq!(&data[..count], b"private-net");

        let udp = route.bind_media_socket().unwrap();
        let udp_sender = route.bind_media_socket().unwrap();
        assert_eq!(
            udp.local_addr().unwrap().ip(),
            std::net::IpAddr::V4(route.local_ip())
        );
        udp_sender
            .as_socket()
            .send_to(b"bound-udp", udp.local_addr().unwrap())
            .unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        let mut datagram = [0u8; 32];
        loop {
            match udp.as_socket().recv_from(&mut datagram) {
                Ok((count, from)) => {
                    assert_eq!(&datagram[..count], b"bound-udp");
                    assert_eq!(from.ip(), std::net::IpAddr::V4(route.local_ip()));
                    break;
                }
                Err(error)
                    if error.kind() == io::ErrorKind::WouldBlock
                        && std::time::Instant::now() < deadline =>
                {
                    std::thread::sleep(Duration::from_millis(2));
                }
                Err(error) => panic!("UDP receive failed: {error}"),
            }
        }
    }

    #[test]
    fn remote_hint_uses_loopback_without_network_send() {
        let route = PrivateRoute::for_remote(Ipv4Addr::LOCALHOST).unwrap();
        assert_eq!(route.local_ip(), Ipv4Addr::LOCALHOST);
        assert_eq!(route.capability(), RouteCapability::DarwinInterfaceBound);
    }

    #[test]
    fn rejects_invalid_route_and_peer_without_fallback() {
        assert!(PrivateRoute::for_local(Ipv4Addr::UNSPECIFIED).is_err());
        let route = PrivateRoute::for_local(Ipv4Addr::LOCALHOST).unwrap();
        assert_eq!(
            route
                .connect(
                    SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0),
                    Duration::from_millis(50),
                )
                .unwrap_err()
                .kind(),
            io::ErrorKind::InvalidInput,
        );
        assert!(route.bind_media_socket().is_ok());
    }
}
