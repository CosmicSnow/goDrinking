//! Bounded selected-interface outbound affinity for private-room owned IPv4.
//!
//! Windows counterpart of the macOS selected-interface lane: given one owned
//! literal IPv4 address — a VPN/virtual-adapter address (Hamachi, Radmin, …),
//! a LAN address, or loopback for tests — resolve the exact adapter that owns
//! it and hand back sockets pinned to that adapter:
//!
//! - [`route_for_local_ipv4`] enumerates adapters with `GetAdaptersAddresses`
//!   and keeps only interfaces whose `OperStatus` is `Up`.
//! - [`bind_udp`] / [`bind_tcp_listener`] exactly bind `(route.local, port)`
//!   and set Winsock `IP_UNICAST_IF` to the route's interface index in
//!   **network byte order** (`index.to_be_bytes()`). `bind_udp` additionally
//!   enables `IP_PKTINFO` receive-side so every datagram carries its
//!   destination address + ingress interface index.
//! - [`connect_tcp`] source-binds `(route.local, 0)`, applies the same option,
//!   and connects with a caller-supplied timeout. [`connect_tcp_blocking`]
//!   is the same handshake with a blocking return for sync clients.
//! - [`try_recv_from`] receives one datagram with the socket's real
//!   per-provider `WSARecvMsg` extension function and keeps it only when the
//!   `IP_PKTINFO` proves it arrived on `route.index` addressed to
//!   `route.local` — the UDP ingress counterpart to the `IP_UNICAST_IF`
//!   egress pin. It takes the Tokio socket's `BorrowedSocket`
//!   (`tokio_socket.as_socket()`), so the app calls it as
//!   `tokio_socket.try_io(Interest::READABLE, || try_recv_from(tokio_socket.as_socket(), &route, &mut buf))`
//!   with no tokio dependency here: `Ok(Some((n, from)))` is a verified
//!   datagram, `Ok(None)` is a consumed-but-unverifiable one (dropped without
//!   clearing Tokio readiness, so queued valid packets are still polled),
//!   and `WouldBlock` strictly means the socket itself would block.
//! - [`route_for_remote_ipv4`] resolves the local route the system would use
//!   toward a remote IPv4 (facade over `GetBestInterfaceEx`).
//!
//! # Scope — what this does and does NOT do
//!
//! - `IP_UNICAST_IF` only steers **outbound unicast** packets emitted on the
//!   socket. It does NOT change ingress: inbound datagrams still arrive per
//!   the system routing table, and because every socket here is exactly bound
//!   to `route.local`, it only ever receives traffic addressed to that local
//!   address.
//! - UDP ingress is enforced per datagram instead: `try_recv_from` returns
//!   `Ok(Some(..))` only when `IP_PKTINFO` proves the datagram arrived on
//!   `route.index` addressed to `route.local`; anything else (wrong
//!   interface, wrong destination, truncated/missing ancillary data,
//!   oversized payload) is consumed and dropped as `Ok(None)` — never
//!   misdelivered, never clearing Tokio readiness that may guard further
//!   queued packets. `WouldBlock` is reserved for the socket itself having
//!   nothing to give.
//! - UDP pktinfo enforcement is NOT proof of Windows TCP ingress: the WSS peer
//!   is authenticated by the invite plus the local bind, never by interface
//!   observations.
//! - It does NOT change the TCP path: handshake, retransmission and accept
//!   routing still follow the routing table plus the exact source bind. The
//!   option is applied for uniformity and revalidated, but the pin that
//!   matters for TCP is the source bind.
//! - This is affinity, never strict: no routes are edited, no firewall rules
//!   are touched, no adapters are enabled or disabled, and nothing is
//!   persisted. Dropping the socket drops the affinity.
//!
//! # Kernel validation (Windows)
//!
//! - `setsockopt(IPPROTO_IP, IP_UNICAST_IF)` failures (`WSAGetLastError`) fail
//!   the bind — never silently ignored.
//! - The value is read back with `getsockopt` and must round-trip exactly;
//!   any mismatch fails the bind.
//! - `IP_PKTINFO` is enabled the same fail-closed way on `bind_udp`; without
//!   it `try_recv_from` cannot see ancillary data and drops everything.
//! - `try_recv_from` uses the actual per-provider `WSARecvMsg` retrieved for
//!   the socket via `WSAIoctl(SIO_GET_EXTENSION_FUNCTION_POINTER)` on every
//!   call — no retained function table, no second socket, no locks. `PSTR`
//!   handles are borrowed from the live `&UdpSocket` owner only.
//! - Ancillary parsing uses checked exact `CMSG` boundaries, and Winsock
//!   errors use `WSAGetLastError` semantics directly: `WSAEWOULDBLOCK` (idle
//!   socket) is the only `WouldBlock`; truncated headers, length overruns,
//!   `MSG_CTRUNC`, missing or non-matching pktinfo, `MSG_TRUNC` payload
//!   truncation and `WSAEMSGSIZE` all drop the datagram as `Ok(None)` without
//!   poisoning the receiver. No endpoint is ever logged.
//!
//! No new network/driver dependencies (`std` + the already-pinned `windows`
//! crate only). Nothing here edits routes or the firewall, installs anything,
//! or needs elevation.

use std::io;
use std::net::{Ipv4Addr, SocketAddrV4, TcpListener, TcpStream, UdpSocket};
use std::time::Duration;

/// Adapter pin for one owned literal IPv4 address.
///
/// `index` is the adapter's IPv4 interface index (`IfIndex`, the value placed
/// in `IP_UNICAST_IF`); `name` is the adapter friendly name for diagnostics
/// only — never used for matching.
#[derive(Clone, Debug)]
pub struct Ipv4Route {
    local: Ipv4Addr,
    index: u32,
    name: String,
}

impl Ipv4Route {
    /// The owned local address every socket here is exactly bound to.
    pub fn local(&self) -> Ipv4Addr {
        self.local
    }

    /// Adapter interface index (`IfIndex`) used for `IP_UNICAST_IF`.
    pub fn index(&self) -> u32 {
        self.index
    }

    /// Adapter friendly name (diagnostics only).
    pub fn name(&self) -> &str {
        &self.name
    }
}

/// One ownership sighting from adapter enumeration: `(address, ifindex, name,
/// oper-up)`. Pure data so selection stays unit-testable without Windows.
#[derive(Clone, Debug)]
struct Sighting {
    addr: Ipv4Addr,
    index: u32,
    name: String,
    up: bool,
}

/// Reject the wildcard address. Every other literal IPv4 is passed through to
/// enumeration — there is intentionally no RFC1918-only gate, so Hamachi /
/// Radmin / other virtual-adapter ranges and loopback are accepted exactly
/// like LAN addresses.
fn reject_wildcard(ip: Ipv4Addr) -> io::Result<()> {
    if ip.is_unspecified() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "wildcard 0.0.0.0 owns no single interface; pass the owned literal IPv4",
        ));
    }
    Ok(())
}

/// Pure owner selection over pre-filtered sightings.
///
/// - Zero sightings on an **up** interface → the address is missing (or only
///   present on down interfaces) → error.
/// - Sightings on two or more **distinct up** interface indexes → ambiguous →
///   error. Duplicate sightings for the same index collapse to one route.
/// - Otherwise the single owning `(index, name)` wins.
fn pick_owner(local: Ipv4Addr, sightings: &[Sighting]) -> io::Result<Ipv4Route> {
    let mut index: Option<(u32, String)> = None;
    for s in sightings.iter().filter(|s| s.addr == local && s.up) {
        match &index {
            Some((owned, _)) if *owned == s.index => {}
            Some(_) => {
                return Err(io::Error::new(
                    io::ErrorKind::Other,
                    format!("{local} is owned by more than one up interface; refusing to guess"),
                ));
            }
            None => index = Some((s.index, s.name.clone())),
        }
    }
    match index {
        Some((index, name)) => Ok(Ipv4Route { local, index, name }),
        None => Err(io::Error::new(
            io::ErrorKind::AddrNotAvailable,
            format!("no up interface owns {local} (missing, or only on a down interface)"),
        )),
    }
}

/// Resolve the up adapter that owns `ip`.
///
/// Rejects the wildcard address, unknown addresses, addresses present only on
/// down interfaces, and addresses owned by more than one up interface.
#[cfg(windows)]
pub fn route_for_local_ipv4(ip: Ipv4Addr) -> io::Result<Ipv4Route> {
    reject_wildcard(ip)?;
    pick_owner(ip, &enumerate_unicast_ipv4()?)
}

/// Non-Windows stub: wildcard validation still applies, but there is no
/// `GetAdaptersAddresses` lookup here — this lane is Windows-only.
#[cfg(not(windows))]
pub fn route_for_local_ipv4(ip: Ipv4Addr) -> io::Result<Ipv4Route> {
    reject_wildcard(ip)?;
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "selected-interface lookup needs Windows (GetAdaptersAddresses); \
         no live lookup performed on this host",
    ))
}

/// UDP socket exactly bound to `(route.local, port)` with outbound unicast
/// pinned to the route's interface via `IP_UNICAST_IF` and `IP_PKTINFO`
/// enabled receive-side so [`try_recv_from`] can verify every datagram.
///
/// Returned nonblocking so it can go straight into
/// `tokio::net::UdpSocket::from_std`. Fails if either option cannot be set
/// or revalidated.
#[cfg(windows)]
pub fn bind_udp(route: &Ipv4Route, port: u16) -> io::Result<UdpSocket> {
    use std::os::windows::io::AsRawSocket;
    let sock = UdpSocket::bind(SocketAddrV4::new(route.local, port))?;
    if let Err(e) = (|| -> io::Result<()> {
        apply_unicast_if(sock.as_raw_socket(), route.index)?;
        enable_pktinfo(sock.as_raw_socket())?;
        Ok(())
    })() {
        drop(sock);
        return Err(e);
    }
    sock.set_nonblocking(true)?;
    Ok(sock)
}

/// Non-Windows stub (kept so call sites compile on every host).
#[cfg(not(windows))]
pub fn bind_udp(route: &Ipv4Route, port: u16) -> io::Result<UdpSocket> {
    let _ = (route, port);
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "IP_UNICAST_IF bind needs Windows; no socket created on this host",
    ))
}

/// TCP listener exactly bound to `(route.local, port)` with outbound unicast
/// pinned the same way as [`bind_udp`].
///
/// Returned nonblocking so it can go straight into
/// `tokio::net::TcpListener::from_std`. Fails if the option cannot be set or
/// revalidated.
#[cfg(windows)]
pub fn bind_tcp_listener(route: &Ipv4Route, port: u16) -> io::Result<TcpListener> {
    use std::os::windows::io::AsRawSocket;
    let sock = TcpListener::bind(SocketAddrV4::new(route.local, port))?;
    if let Err(e) = apply_unicast_if(sock.as_raw_socket(), route.index) {
        drop(sock);
        return Err(e);
    }
    sock.set_nonblocking(true)?;
    Ok(sock)
}

/// Non-Windows stub (kept so call sites compile on every host).
#[cfg(not(windows))]
pub fn bind_tcp_listener(route: &Ipv4Route, port: u16) -> io::Result<TcpListener> {
    let _ = (route, port);
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "IP_UNICAST_IF bind needs Windows; no socket created on this host",
    ))
}

/// Outbound TCP stream from `(route.local, 0)` to `remote`, waiting at most
/// `timeout` for the handshake.
///
/// The egress interface is pinned by the exact source bind (plus
/// `IP_UNICAST_IF` for uniformity, revalidated like the bound sockets).
/// Returned nonblocking so it can go straight into
/// `tokio::net::TcpStream::from_std`.
#[cfg(windows)]
pub fn connect_tcp(route: &Ipv4Route, remote: SocketAddrV4, timeout: Duration) -> io::Result<TcpStream> {
    connect_tcp_inner(route, remote, timeout)
}

/// Same handshake as [`connect_tcp`] but returned in blocking mode, for sync
/// clients that do not go through Tokio.
#[cfg(windows)]
pub fn connect_tcp_blocking(
    route: &Ipv4Route,
    remote: SocketAddrV4,
    timeout: Duration,
) -> io::Result<TcpStream> {
    let stream = connect_tcp_inner(route, remote, timeout)?;
    stream.set_nonblocking(false)?;
    Ok(stream)
}
#[cfg(windows)]
fn connect_tcp_inner(
    route: &Ipv4Route,
    remote: SocketAddrV4,
    timeout: Duration,
) -> io::Result<TcpStream> {
    use std::os::windows::io::{AsRawSocket, FromRawSocket};
    use windows::Win32::Networking::WinSock::{
        AF_INET, IPPROTO_TCP, SOCK_STREAM, SOCKADDR, SOCKADDR_IN, SOCKET, SOCKET_ERROR,
        WSAEWOULDBLOCK, WSAGetLastError, bind, connect, socket,
    };

    // Raw handle first so bind-before-connect keeps one safe owner from birth:
    // ownership moves into the TcpStream immediately, FFI only borrows it.
    let raw = unsafe { socket(AF_INET.0 as i32, SOCK_STREAM, IPPROTO_TCP.0) }
        .map_err(|_| io::Error::last_os_error())?;
    // SAFETY: `socket()` just returned a valid owned handle; it is wrapped
    // exactly once and never duplicated.
    let stream = unsafe { TcpStream::from_raw_socket(raw.0 as _) };
    let sock = SOCKET(stream.as_raw_socket() as usize);

    let bind_to = |f: unsafe fn(SOCKET, *const SOCKADDR, i32) -> i32, sa: &SOCKADDR_IN| -> io::Result<()> {
        let rc = unsafe {
            f(
                sock,
                sa as *const SOCKADDR_IN as *const SOCKADDR,
                std::mem::size_of::<SOCKADDR_IN>() as i32,
            )
        };
        if rc == SOCKET_ERROR {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    };
    if let Err(e) = (|| -> io::Result<()> {
        bind_to(bind, &sockaddr_in(route.local, 0))?;
        apply_unicast_if(stream.as_raw_socket(), route.index)?;
        stream.set_nonblocking(true)?;
        let target = sockaddr_in(*remote.ip(), remote.port());
        let rc = unsafe {
            connect(
                sock,
                &target as *const SOCKADDR_IN as *const SOCKADDR,
                std::mem::size_of::<SOCKADDR_IN>() as i32,
            )
        };
        if rc == SOCKET_ERROR {
            // SAFETY: pure Winsock status read.
            let wsa = unsafe { WSAGetLastError() };
            if wsa != WSAEWOULDBLOCK {
                return Err(io::Error::from_raw_os_error(wsa.0));
            }
            wait_writable(sock, timeout)?;
        }
        let code = get_so_error(sock)?;
        if code != 0 {
            return Err(io::Error::from_raw_os_error(code));
        }
        Ok(())
    })() {
        drop(stream);
        return Err(e);
    }
    Ok(stream)
}

/// Non-Windows stub (kept so call sites compile on every host).
#[cfg(not(windows))]
pub fn connect_tcp(route: &Ipv4Route, remote: SocketAddrV4, timeout: Duration) -> io::Result<TcpStream> {
    let _ = (route, remote, timeout);
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "source-bound connect needs Windows; no socket created on this host",
    ))
}

/// Non-Windows stub (kept so call sites compile on every host).
#[cfg(not(windows))]
pub fn connect_tcp_blocking(
    route: &Ipv4Route,
    remote: SocketAddrV4,
    timeout: Duration,
) -> io::Result<TcpStream> {
    let _ = (route, remote, timeout);
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "source-bound connect needs Windows; no socket created on this host",
    ))
}

/// Receive one datagram on a [`bind_udp`] socket, keeping it only when the
/// `IP_PKTINFO` ancillary data proves it arrived on `route.index` addressed
/// to `route.local`.
///
/// Contract:
/// - Takes the socket's `BorrowedSocket` only — a safe borrow of whoever
///   currently owns the socket (Tokio: `tokio_socket.as_socket()` inside
///   `try_io(Interest::READABLE, || ...)`, whose closure takes no socket
///   argument, which is why `&std::net::UdpSocket` cannot work here). The
///   raw handle is borrowed for the `WSARecvMsg` call and never duplicated,
///   retained, closed, or rebuilt into a `std` socket; no tokio dependency,
///   no locks. On non-Windows hosts the stub takes `&std::net::UdpSocket`
///   instead and always reports `Unsupported`.
/// - Uses the actual per-provider `WSARecvMsg` retrieved for this socket via
///   `WSAIoctl(SIO_GET_EXTENSION_FUNCTION_POINTER)` on each call. Pointer
///   correctness outranks caching: one extra ioctl per datagram, and no
///   retained table that could go stale across provider changes.
/// - `Ok(Some((payload_len, sender)))` — verified datagram, exact
///   `SocketAddrV4` sender.
/// - `Ok(None)` — a datagram was consumed but cannot be verified (wrong
///   interface/destination, `MSG_CTRUNC`, malformed ancillary, `MSG_TRUNC`
///   payload truncation, `WSAEMSGSIZE`). The receiver is unpoisoned and
///   Tokio readiness is NOT cleared, so queued valid packets are still
///   polled; the app should bound consecutive-`None` spins, not treat
///   `None` as idle.
/// - `Err(WouldBlock)` — and only then — the socket itself would block
///   (`WSAEWOULDBLOCK` via `WSAGetLastError`). Other errors pass through
///   with their Winsock code.
///
/// No endpoint (local or sender) is ever logged.
#[cfg(windows)]
pub fn try_recv_from(
    sock: std::os::windows::io::BorrowedSocket<'_>,
    route: &Ipv4Route,
    buf: &mut [u8],
) -> io::Result<Option<(usize, SocketAddrV4)>> {
    use std::os::windows::io::{AsRawSocket as _, BorrowedSocket};
    use windows::Win32::Networking::WinSock::{
        AF_INET, MSG_CTRUNC, MSG_TRUNC, SOCKADDR, SOCKADDR_IN, SOCKET, SOCKET_ERROR, WSABUF,
        WSAMSG, WSAEMSGSIZE, WSAEWOULDBLOCK, WSAGetLastError,
    };
    use windows::core::PSTR;

    let data_len = u32::try_from(buf.len()).map_err(|_| {
        io::Error::new(io::ErrorKind::InvalidInput, "receive buffer exceeds u32::MAX")
    })?;
    if data_len == 0 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "receive buffer must be non-empty",
        ));
    }
    // BorrowedSocket is the live owner's witness; the integer is used for
    // this call only and never stored, duplicated, or closed.
    let handle = SOCKET(BorrowedSocket::as_raw_socket(&sock) as usize);
    let recvmsg = wsa_recvmsg_fn(handle)?;

    let mut data = WSABUF {
        len: data_len,
        buf: PSTR(buf.as_mut_ptr()),
    };
    // 8-aligned ancillary backing (64 bytes >> one IN_PKTINFO cmsg); the
    // kernel overwrites it, nothing is read before the call.
    let mut ctrl_store = [0usize; 8];
    let ctrl_cap = ctrl_store.len() * size_of::<usize>();
    let mut from: SOCKADDR_IN = unsafe { std::mem::zeroed() };
    let mut msg = WSAMSG {
        name: &mut from as *mut SOCKADDR_IN as *mut SOCKADDR,
        namelen: size_of::<SOCKADDR_IN>() as i32,
        lpBuffers: &mut data,
        dwBufferCount: 1,
        Control: WSABUF {
            len: ctrl_cap as u32,
            buf: PSTR(ctrl_store.as_mut_ptr() as *mut u8),
        },
        dwFlags: 0,
    };
    let mut got = 0u32;
    // SAFETY: all pointers borrow live locals; the socket handle is borrowed
    // from the caller's `BorrowedSocket`, whose owner outlives the call.
    let rc = unsafe { recvmsg(handle, &mut msg, &mut got, std::ptr::null_mut(), None) };
    if rc == SOCKET_ERROR {
        // Winsock semantics straight from the source: only WSAEWOULDBLOCK
        // means "nothing to give". WSAEMSGSIZE (payload didn't fit) drops
        // the datagram without poisoning the receiver.
        let code = unsafe { WSAGetLastError() };
        if code == WSAEWOULDBLOCK {
            return Err(io::Error::from_raw_os_error(code.0));
        }
        if code == WSAEMSGSIZE {
            return Ok(None);
        }
        return Err(io::Error::from_raw_os_error(code.0));
    }
    if msg.dwFlags & (MSG_CTRUNC | MSG_TRUNC) != 0 {
        return Ok(None);
    }
    if (got as usize) > buf.len() {
        return Ok(None);
    }
    let used = msg.Control.len as usize;
    if used > ctrl_cap {
        return Ok(None);
    }
    // SAFETY: the kernel just stored `used` bytes here, within the backing.
    let ctrl = unsafe { std::slice::from_raw_parts(ctrl_store.as_ptr() as *const u8, used) };
    if !verify_datagram(ctrl, route) {
        return Ok(None);
    }
    if (msg.namelen as usize) < size_of::<SOCKADDR_IN>() || from.sin_family != AF_INET {
        return Ok(None);
    }
    // SAFETY: family just verified as AF_INET, so the union holds an address.
    let octets = unsafe { from.sin_addr.S_un.S_un_b };
    Ok(Some((
        got as usize,
        SocketAddrV4::new(
            Ipv4Addr::new(octets.s_b1, octets.s_b2, octets.s_b3, octets.s_b4),
            u16::from_be(from.sin_port),
        ),
    )))
}

/// Non-Windows stub (kept so call sites compile on every host). The first
/// parameter differs by platform on purpose: real callers pass a Tokio
/// socket's `BorrowedSocket`, which only exists on Windows.
#[cfg(not(windows))]
pub fn try_recv_from(
    sock: &UdpSocket,
    route: &Ipv4Route,
    buf: &mut [u8],
) -> io::Result<Option<(usize, SocketAddrV4)>> {
    let _ = (sock, route, buf);
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "IP_PKTINFO receive needs Windows; no datagram read on this host",
    ))
}

/// Resolve the local route the system would use toward `remote`.
///
/// Facade over `GetBestInterfaceEx`: takes the winning interface index and
/// pins the first up local unicast address owned by it. Rejects wildcard
/// remotes, unroutable destinations, and best interfaces with no up IPv4.
#[cfg(windows)]
pub fn route_for_remote_ipv4(remote: Ipv4Addr) -> io::Result<Ipv4Route> {
    use windows::Win32::Foundation::NO_ERROR;
    use windows::Win32::NetworkManagement::IpHelper::GetBestInterfaceEx;
    use windows::Win32::Networking::WinSock::{SOCKADDR, SOCKADDR_IN};

    reject_wildcard(remote)?;
    let dest = sockaddr_in(remote, 0);
    let mut index = 0u32;
    // SAFETY: `dest` and `index` are live locals; iphlpapi needs no Winsock
    // init of its own.
    let rc = unsafe {
        GetBestInterfaceEx(&dest as *const SOCKADDR_IN as *const SOCKADDR, &mut index)
    };
    if rc != NO_ERROR.0 {
        return Err(io::Error::from_raw_os_error(rc as i32));
    }
    if index == 0 {
        return Err(io::Error::new(
            io::ErrorKind::AddrNotAvailable,
            "system reports no interface toward that remote",
        ));
    }
    enumerate_unicast_ipv4()?
        .into_iter()
        .find(|s| s.index == index && s.up)
        .map(|s| Ipv4Route {
            local: s.addr,
            index: s.index,
            name: s.name,
        })
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::AddrNotAvailable,
                "best interface toward that remote has no up IPv4 address",
            )
        })
}

/// Non-Windows stub (kept so call sites compile on every host).
#[cfg(not(windows))]
pub fn route_for_remote_ipv4(remote: Ipv4Addr) -> io::Result<Ipv4Route> {
    reject_wildcard(remote)?;
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "best-interface lookup needs Windows (GetBestInterfaceEx); \
         no live lookup performed on this host",
    ))
}

// ---------------------------------------------------------------------------
// UDP ingress verification detail (pure parser + Windows FFI).
// ---------------------------------------------------------------------------

/// One decoded `IP_PKTINFO`: the interface index a datagram arrived on and
/// the local destination address it was sent to.
#[cfg_attr(not(windows), allow(dead_code))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct PktInfo {
    ifindex: u32,
    addr: Ipv4Addr,
}

// `CMSG` wire layout, kept literal so the parser stays dependency-free and
// unit-testable on any host. Must equal the Winsock ABI — pinned by the
// `win_abi_layouts_agree` test on Windows:
// - header = cmsg_len (usize) + cmsg_level (i32) + cmsg_type (i32),
// - data alignment = size_of::<usize>(),
// - level IPPROTO_IP = 0, type IP_PKTINFO = 19,
// - payload IN_PKTINFO = IN_ADDR (4) + ifindex (u32) = 8 bytes.
#[cfg_attr(not(windows), allow(dead_code))]
const CMSG_HEADER_LEN: usize = size_of::<usize>() + 8;
#[cfg_attr(not(windows), allow(dead_code))]
const CMSG_ALIGN: usize = size_of::<usize>();
#[cfg_attr(not(windows), allow(dead_code))]
const PKTINFO_LEVEL_IP: i32 = 0;
#[cfg_attr(not(windows), allow(dead_code))]
const PKTINFO_TYPE: i32 = 19;
#[cfg_attr(not(windows), allow(dead_code))]
const PKTINFO_LEN: usize = 8;
#[cfg_attr(not(windows), allow(dead_code))]
const MAX_CMSGS: usize = 8;

/// Parse raw ancillary bytes into every `IP_PKTINFO` entry, with checked
/// exact `CMSG` boundaries.
///
/// Returns `None` (malformed) on a truncated header, a `cmsg_len` smaller
/// than the header or overrunning the buffer, a short pktinfo payload, or
/// trailing bytes that form no complete header. Foreign
/// level/type entries are skipped, not errors.
#[cfg_attr(not(windows), allow(dead_code))]
fn parse_pktinfos(ctrl: &[u8]) -> Option<Vec<PktInfo>> {
    fn take_u32(b: &[u8]) -> Option<u32> {
        b.get(..4)?.try_into().ok().map(u32::from_ne_bytes)
    }
    fn take_i32(b: &[u8]) -> Option<i32> {
        b.get(..4)?.try_into().ok().map(i32::from_ne_bytes)
    }
    fn take_usize(b: &[u8]) -> Option<usize> {
        b.get(..size_of::<usize>())?
            .try_into()
            .ok()
            .map(usize::from_ne_bytes)
    }

    let mut out = Vec::new();
    let mut off = 0usize;
    for _ in 0..MAX_CMSGS {
        if off == ctrl.len() {
            return Some(out);
        }
        let hdr = ctrl.get(off..off.checked_add(CMSG_HEADER_LEN)?)?;
        let len = take_usize(&hdr[..size_of::<usize>()])?;
        let level = take_i32(&hdr[size_of::<usize>()..])?;
        let ctype = take_i32(&hdr[size_of::<usize>() + 4..])?;
        if len < CMSG_HEADER_LEN {
            return None;
        }
        let end = off.checked_add(len)?;
        if end > ctrl.len() {
            return None;
        }
        if level == PKTINFO_LEVEL_IP && ctype == PKTINFO_TYPE {
            let data = off.checked_add(CMSG_HEADER_LEN)?;
            let data_end = data.checked_add(PKTINFO_LEN)?;
            if data_end > end || data_end > ctrl.len() {
                return None;
            }
            let payload = &ctrl[data..data_end];
            out.push(PktInfo {
                addr: Ipv4Addr::new(payload[0], payload[1], payload[2], payload[3]),
                ifindex: take_u32(&payload[4..])?,
            });
        }
        let step = len
            .checked_add(CMSG_ALIGN - 1)
            .map(|v| v & !(CMSG_ALIGN - 1))?;
        if step == 0 {
            return None;
        }
        off = off.checked_add(step)?;
    }
    if off == ctrl.len() {
        Some(out)
    } else {
        None
    }
}

/// Pure ingress verdict over raw ancillary bytes: true only when at least
/// one well-formed `IP_PKTINFO` names exactly `(route.index, route.local)`.
/// Malformed chains, foreign-only entries, and empty ancillary all read as
/// false (drop), so the fallible FFI body stays a thin shell around this.
#[cfg_attr(not(windows), allow(dead_code))]
fn verify_datagram(ctrl: &[u8], route: &Ipv4Route) -> bool {
    parse_pktinfos(ctrl).is_some_and(|infos| {
        infos
            .iter()
            .any(|p| p.ifindex == route.index && p.addr == route.local)
    })
}

/// Enable `IP_PKTINFO` receive-side (boolean opt) and revalidate it reads
/// back set; any failure fails the bind — without it `try_recv_from` is blind.
#[cfg(windows)]
fn enable_pktinfo(raw: std::os::windows::io::RawSocket) -> io::Result<()> {
    use windows::Win32::Networking::WinSock::{IPPROTO_IP, IP_PKTINFO, SOCKET, SOCKET_ERROR};
    use windows::core::PSTR;
    let sock = SOCKET(raw as usize);
    let want = 1u32.to_ne_bytes();
    // SAFETY: `sock` is borrowed from a live owned socket; `want` outlives
    // the call; no handle is duplicated or closed here.
    let rc = unsafe {
        windows::Win32::Networking::WinSock::setsockopt(sock, IPPROTO_IP.0, IP_PKTINFO, Some(&want))
    };
    if rc == SOCKET_ERROR {
        return Err(io::Error::last_os_error());
    }
    let mut back = [0u8; 4];
    let mut len = 4i32;
    // SAFETY: same borrow; `back`/`len` outlive the call.
    let rc = unsafe {
        windows::Win32::Networking::WinSock::getsockopt(
            sock,
            IPPROTO_IP.0,
            IP_PKTINFO,
            PSTR(back.as_mut_ptr()),
            &mut len,
        )
    };
    if rc == SOCKET_ERROR {
        return Err(io::Error::last_os_error());
    }
    if len != 4 || back != want {
        return Err(io::Error::new(
            io::ErrorKind::Other,
            "IP_PKTINFO revalidation mismatch; refusing blind socket",
        ));
    }
    Ok(())
}

/// The real `WSARecvMsg` signature, retrieved per socket (provider-specific).
#[cfg(windows)]
type RecvMsgFn = unsafe extern "system" fn(
    windows::Win32::Networking::WinSock::SOCKET,
    *mut windows::Win32::Networking::WinSock::WSAMSG,
    *mut u32,
    *mut windows::Win32::System::IO::OVERLAPPED,
    windows::Win32::Networking::WinSock::LPWSAOVERLAPPED_COMPLETION_ROUTINE,
) -> i32;

/// Retrieve the socket's own `WSARecvMsg` provider function. Called on every
/// receive — no retained table, no second socket, no locks.
#[cfg(windows)]
fn wsa_recvmsg_fn(sock: windows::Win32::Networking::WinSock::SOCKET) -> io::Result<RecvMsgFn> {
    use windows::Win32::Networking::WinSock::{
        LPFN_WSARECVMSG, SIO_GET_EXTENSION_FUNCTION_POINTER, SOCKET_ERROR, WSAID_WSARECVMSG,
        WSAIoctl,
    };

    let mut f: LPFN_WSARECVMSG = None;
    let mut got = 0u32;
    // SAFETY: `f`/`got` are live locals; the GUID is a plain value read.
    // iphlpapi/Winsock need no manual WSAStartup here — the socket comes
    // from `std`, which owns provider init.
    let rc = unsafe {
        WSAIoctl(
            sock,
            SIO_GET_EXTENSION_FUNCTION_POINTER,
            Some(&WSAID_WSARECVMSG as *const _ as *const std::ffi::c_void),
            std::mem::size_of::<windows::core::GUID>() as u32,
            Some(&mut f as *mut _ as *mut std::ffi::c_void),
            std::mem::size_of::<LPFN_WSARECVMSG>() as u32,
            &mut got,
            None,
            None,
        )
    };
    if rc == SOCKET_ERROR {
        return Err(io::Error::last_os_error());
    }
    f.ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::Other,
            "socket provider exposes no WSARecvMsg; refusing blind receive",
        )
    })
}

// ---------------------------------------------------------------------------
// Windows-only FFI detail.
// ---------------------------------------------------------------------------

/// Build an IPv4 `SOCKADDR_IN`; the port is stored in network byte order
/// (`to_be` is a no-op for the `0` used in source binds).
#[cfg(windows)]
fn sockaddr_in(ip: Ipv4Addr, port: u16) -> windows::Win32::Networking::WinSock::SOCKADDR_IN {
    use windows::Win32::Networking::WinSock::{AF_INET, IN_ADDR, IN_ADDR_0, IN_ADDR_0_0, SOCKADDR_IN};
    let o = ip.octets();
    SOCKADDR_IN {
        sin_family: AF_INET,
        sin_port: port.to_be(),
        sin_addr: IN_ADDR {
            S_un: IN_ADDR_0 {
                S_un_b: IN_ADDR_0_0 {
                    s_b1: o[0],
                    s_b2: o[1],
                    s_b3: o[2],
                    s_b4: o[3],
                },
            },
        },
        sin_zero: [0; 8],
    }
}

/// Validate a `getsockopt(IPPROTO_IP, IP_UNICAST_IF)` readback: the stack
/// returns the interface index in **host byte order** (only the setsockopt
/// side takes network order), so decode with native endianness and require
/// the full 4-byte length. Anything else fails closed. Never compare the
/// raw bytes against the big-endian set payload: on little-endian hosts
/// every valid readback would be refused as a mismatch.
#[cfg_attr(not(windows), allow(dead_code))]
fn unicast_if_readback_matches(back: &[u8; 4], len: i32, index: u32) -> bool {
    len == 4 && u32::from_ne_bytes(*back) == index
}

/// Apply `IP_UNICAST_IF` (interface index in **network byte order**) and read
/// it back; any set or revalidation failure is an error, never silent.
#[cfg(windows)]
fn apply_unicast_if(
    raw: std::os::windows::io::RawSocket,
    index: u32,
) -> io::Result<()> {
    use windows::Win32::Networking::WinSock::{IPPROTO_IP, IP_UNICAST_IF, SOCKET, SOCKET_ERROR};
    use windows::core::PSTR;
    let sock = SOCKET(raw as usize);
    let want = index.to_be_bytes();
    // SAFETY: `sock` is borrowed from a live owned socket; `want` outlives
    // the call; no handle is duplicated or closed here.
    let rc = unsafe {
        windows::Win32::Networking::WinSock::setsockopt(sock, IPPROTO_IP.0, IP_UNICAST_IF, Some(&want))
    };
    if rc == SOCKET_ERROR {
        return Err(io::Error::last_os_error());
    }
    let mut back = [0u8; 4];
    let mut len = 4i32;
    // SAFETY: same borrow; `back`/`len` outlive the call.
    let rc = unsafe {
        windows::Win32::Networking::WinSock::getsockopt(
            sock,
            IPPROTO_IP.0,
            IP_UNICAST_IF,
            PSTR(back.as_mut_ptr()),
            &mut len,
        )
    };
    if rc == SOCKET_ERROR {
        return Err(io::Error::last_os_error());
    }
    if !unicast_if_readback_matches(&back, len, index) {
        return Err(io::Error::new(
            io::ErrorKind::Other,
            "IP_UNICAST_IF revalidation mismatch; refusing unpinned socket",
        ));
    }
    Ok(())
}

/// Block (via `select`) until a nonblocking `connect` completes or `timeout`
/// elapses.
#[cfg(windows)]
fn wait_writable(
    sock: windows::Win32::Networking::WinSock::SOCKET,
    timeout: Duration,
) -> io::Result<()> {
    use windows::Win32::Networking::WinSock::{FD_SET, SOCKET_ERROR, TIMEVAL, select};
    // SAFETY: all-zero FD_SET is valid (empty set); only slot 0 is filled.
    let mut set: FD_SET = unsafe { std::mem::zeroed() };
    set.fd_count = 1;
    set.fd_array[0] = sock;
    let tv = TIMEVAL {
        tv_sec: timeout.as_secs().min(i32::MAX as u64) as i32,
        tv_usec: timeout.subsec_micros().min(999_999) as i32,
    };
    // SAFETY: `set`/`tv` outlive the call; nfds is ignored on Windows.
    let n = unsafe {
        select(
            0,
            None,
            Some(&mut set as *mut FD_SET),
            None,
            Some(&tv as *const TIMEVAL),
        )
    };
    if n == SOCKET_ERROR {
        return Err(io::Error::last_os_error());
    }
    if n == 0 {
        return Err(io::Error::new(
            io::ErrorKind::TimedOut,
            "connect timed out on the selected interface",
        ));
    }
    Ok(())
}

/// Read back pending `connect` status via `SO_ERROR`.
#[cfg(windows)]
fn get_so_error(sock: windows::Win32::Networking::WinSock::SOCKET) -> io::Result<i32> {
    use windows::Win32::Networking::WinSock::{SOCKET_ERROR, SOL_SOCKET, SO_ERROR, getsockopt};
    use windows::core::PSTR;
    let mut buf = [0u8; 4];
    let mut len = 4i32;
    // SAFETY: `buf`/`len` outlive the call; `sock` is borrowed, not consumed.
    let rc = unsafe {
        getsockopt(
            sock,
            SOL_SOCKET,
            SO_ERROR,
            PSTR(buf.as_mut_ptr()),
            &mut len,
        )
    };
    if rc == SOCKET_ERROR {
        return Err(io::Error::last_os_error());
    }
    if len != 4 {
        return Err(io::Error::new(
            io::ErrorKind::Other,
            "SO_ERROR returned an unexpected length",
        ));
    }
    Ok(i32::from_ne_bytes(buf))
}

/// Enumerate `(address, ifindex, name, oper-up)` for every IPv4 unicast
/// address on the system via `GetAdaptersAddresses(AF_INET)`.
///
/// Down interfaces are reported with `up == false` so the selector — not the
/// enumeration — owns the down-rejection. Loopback adapters are included:
/// `127.x` must resolve for the explicit loopback test.
#[cfg(windows)]
fn enumerate_unicast_ipv4() -> io::Result<Vec<Sighting>> {
    use windows::Win32::Foundation::{ERROR_BUFFER_OVERFLOW, NO_ERROR};
    use windows::Win32::NetworkManagement::IpHelper::{
        GAA_FLAG_SKIP_ANYCAST, GAA_FLAG_SKIP_DNS_SERVER, GAA_FLAG_SKIP_MULTICAST,
        GetAdaptersAddresses, IP_ADAPTER_ADDRESSES_LH,
    };
    use windows::Win32::NetworkManagement::Ndis::IfOperStatusUp;
    use windows::Win32::Networking::WinSock::AF_INET;

    let flags = GAA_FLAG_SKIP_ANYCAST | GAA_FLAG_SKIP_MULTICAST | GAA_FLAG_SKIP_DNS_SERVER;
    let mut size: u32 = 0;
    // Sizing call: expected to answer ERROR_BUFFER_OVERFLOW with the size.
    // SAFETY: null buffer with a valid size out-pointer.
    let rc = unsafe { GetAdaptersAddresses(AF_INET.0 as u32, flags, None, None, &mut size) };
    if rc != ERROR_BUFFER_OVERFLOW.0 && rc != NO_ERROR.0 {
        return Err(io::Error::from_raw_os_error(rc as i32));
    }
    // Bounded retries: the adapter set can change between the two calls.
    for _ in 0..3u8 {
        let mut buf = vec![0u8; size.max(1) as usize];
        let head = buf.as_mut_ptr() as *mut IP_ADAPTER_ADDRESSES_LH;
        let mut len = size;
        // SAFETY: `head` points at `len` (≥1) bytes of live `buf`.
        let rc = unsafe { GetAdaptersAddresses(AF_INET.0 as u32, flags, None, Some(head), &mut len) };
        if rc == ERROR_BUFFER_OVERFLOW.0 {
            size = len;
            continue;
        }
        if rc != NO_ERROR.0 {
            return Err(io::Error::from_raw_os_error(rc as i32));
        }
        let mut out = Vec::new();
        let mut cur = head;
        // SAFETY: on success the buffer holds a linked adapter list owned by
        // `buf`, which outlives this walk.
        while !cur.is_null() {
            let a = unsafe { &*cur };
            let up = a.OperStatus == IfOperStatusUp;
            // SAFETY: plain u32 read from the header union.
            let index = unsafe { a.Anonymous1.Anonymous.IfIndex };
            let name = adapter_display_name(a);
            let mut u = a.FirstUnicastAddress;
            while !u.is_null() {
                let ua = unsafe { &*u };
                if let Some(ip) = sockaddr_to_ipv4(&ua.Address) {
                    out.push(Sighting {
                        addr: ip,
                        index,
                        name: name.clone(),
                        up,
                    });
                }
                u = ua.Next;
            }
            cur = a.Next;
        }
        return Ok(out);
    }
    Err(io::Error::new(
        io::ErrorKind::WouldBlock,
        "adapter list kept changing; retry the lookup",
    ))
}

/// Read one `SOCKET_ADDRESS` as IPv4; anything else (IPv6, empty) is skipped.
#[cfg(windows)]
fn sockaddr_to_ipv4(
    sa: &windows::Win32::Networking::WinSock::SOCKET_ADDRESS,
) -> Option<Ipv4Addr> {
    use windows::Win32::Networking::WinSock::{AF_INET, SOCKADDR_IN};
    if sa.lpSockaddr.is_null() {
        return None;
    }
    // SAFETY: length-checked by the caller contract of GetAdaptersAddresses;
    // family is verified before the union is read.
    let sin = unsafe { &*(sa.lpSockaddr as *const SOCKADDR_IN) };
    if sin.sin_family != AF_INET {
        return None;
    }
    let b = unsafe { sin.sin_addr.S_un.S_un_b };
    Some(Ipv4Addr::new(b.s_b1, b.s_b2, b.s_b3, b.s_b4))
}

/// Adapter friendly name for diagnostics (never for matching), with ASCII and
/// `if<index>` fallbacks. Titles/addresses never reach logs beyond this name.
#[cfg(windows)]
fn adapter_display_name(
    a: &windows::Win32::NetworkManagement::IpHelper::IP_ADAPTER_ADDRESSES_LH,
) -> String {
    if !a.FriendlyName.is_null() {
        let s = read_pwstr(a.FriendlyName);
        if !s.is_empty() {
            return s;
        }
    }
    if !a.AdapterName.is_null() {
        let s = read_pstr(a.AdapterName);
        if !s.is_empty() {
            return s;
        }
    }
    // SAFETY: plain u32 read from the header union.
    let index = unsafe { a.Anonymous1.Anonymous.IfIndex };
    format!("if{index}")
}

/// Bounded NUL-terminated UTF-16 read for `FriendlyName`.
#[cfg(windows)]
fn read_pwstr(p: windows::core::PWSTR) -> String {
    if p.is_null() {
        return String::new();
    }
    let mut len = 0usize;
    while len < 256 {
        // SAFETY: NUL-terminated by API contract; probe is bounded.
        if unsafe { *p.0.add(len) } == 0 {
            break;
        }
        len += 1;
    }
    // SAFETY: `len` u16 units of live adapter memory, NUL excluded.
    let slice = unsafe { std::slice::from_raw_parts(p.0, len) };
    String::from_utf16_lossy(slice)
}

/// Bounded NUL-terminated byte read for `AdapterName`.
#[cfg(windows)]
fn read_pstr(p: windows::core::PSTR) -> String {
    if p.is_null() {
        return String::new();
    }
    let mut len = 0usize;
    while len < 256 {
        // SAFETY: NUL-terminated by API contract; probe is bounded.
        if unsafe { *p.0.add(len) } == 0 {
            break;
        }
        len += 1;
    }
    // SAFETY: `len` bytes of live adapter memory, NUL excluded.
    let slice = unsafe { std::slice::from_raw_parts(p.0 as *const u8, len) };
    String::from_utf8_lossy(slice).into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sight(addr: &str, index: u32, up: bool) -> Sighting {
        Sighting {
            addr: addr.parse().unwrap(),
            index,
            name: format!("eth{index}"),
            up,
        }
    }

    #[test]
    fn wildcard_is_rejected_before_lookup() {
        let err = reject_wildcard(Ipv4Addr::UNSPECIFIED).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
        assert!(reject_wildcard(Ipv4Addr::LOCALHOST).is_ok());
        assert!(reject_wildcard("25.1.2.3".parse().unwrap()).is_ok());
    }

    /// No RFC1918-only gate: ordinary literals from any range — Hamachi-style
    /// 25/8, Radmin-style, LAN, and loopback — all pass selection alike.
    #[test]
    fn ordinary_literals_from_any_range_resolve() {
        for (addr, index) in [
            ("25.1.2.3", 11u32),     // Hamachi-style virtual adapter
            ("26.12.34.56", 12u32),  // Radmin-style virtual adapter
            ("192.168.7.21", 7u32),  // LAN
            ("10.200.0.9", 9u32),    // LAN
            ("127.0.0.1", 1u32),     // explicit loopback
        ] {
            let want: Ipv4Addr = addr.parse().unwrap();
            let table = vec![sight(addr, index, true)];
            let route = pick_owner(want, &table).unwrap();
            assert_eq!(route.local(), want);
            assert_eq!(route.index(), index);
        }
    }

    #[test]
    fn missing_and_down_are_errors_not_guesses() {
        let table = vec![sight("192.168.1.2", 7, true)];
        let err = pick_owner("192.168.1.99".parse().unwrap(), &table).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::AddrNotAvailable);
        // Present only on a down interface: still an error.
        let table = vec![sight("10.0.0.5", 9, false)];
        let err = pick_owner("10.0.0.5".parse().unwrap(), &table).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::AddrNotAvailable);
    }

    #[test]
    fn ambiguity_across_up_interfaces_is_an_error() {
        let table = vec![sight("25.9.9.9", 11, true), sight("25.9.9.9", 12, true)];
        let err = pick_owner("25.9.9.9".parse().unwrap(), &table).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::Other);
        // Same index sighted twice (duplicate unicast entries) collapses.
        let table = vec![sight("25.9.9.9", 11, true), sight("25.9.9.9", 11, true)];
        assert_eq!(
            pick_owner("25.9.9.9".parse().unwrap(), &table).unwrap().index(),
            11
        );
        // A down duplicate does not create ambiguity.
        let table = vec![sight("25.9.9.9", 11, true), sight("25.9.9.9", 12, false)];
        assert_eq!(
            pick_owner("25.9.9.9".parse().unwrap(), &table).unwrap().index(),
            11
        );
    }

    /// `IP_UNICAST_IF` takes the index in network byte order: index 1 must hit
    /// the wire as `[0, 0, 0, 1]`, not native-endian.
    #[test]
    fn unicast_if_index_is_network_byte_order() {
        assert_eq!(1u32.to_be_bytes(), [0, 0, 0, 1]);
        assert_eq!(u32::from_be_bytes([0, 0, 0, 1]), 1);
    }

    /// `getsockopt(IP_UNICAST_IF)` returns the index in **host byte order**
    /// while `setsockopt` takes it in network order: the revalidation must
    /// decode natively, never compare raw bytes against the BE set payload
    /// (on little-endian hosts that refuses every valid readback, which
    /// surfaces as room creation failing with "porta indisponível").
    #[test]
    fn unicast_if_readback_is_decoded_native_not_compared_to_wire() {
        // Fake host-order DWORD readbacks, as the stack returns them.
        assert!(unicast_if_readback_matches(&1u32.to_ne_bytes(), 4, 1));
        assert!(unicast_if_readback_matches(
            &0x01020304u32.to_ne_bytes(),
            4,
            0x01020304
        ));
        // Wrong value is refused (fail closed), on any host.
        assert!(!unicast_if_readback_matches(&2u32.to_ne_bytes(), 4, 1));
        assert!(!unicast_if_readback_matches(
            &0x01020304u32.to_ne_bytes(),
            4,
            1
        ));
        assert!(!unicast_if_readback_matches(&[0u8; 4], 4, 1));
        // Truncated or overlong reads are refused (fail closed).
        assert!(!unicast_if_readback_matches(&1u32.to_ne_bytes(), 3, 1));
        assert!(!unicast_if_readback_matches(&1u32.to_ne_bytes(), 5, 1));
        // On little-endian hosts (every supported target) the raw readback
        // differs from the BE set payload — the old byte-compare provably
        // refused these exact readbacks.
        #[cfg(target_endian = "little")]
        {
            assert_ne!(1u32.to_ne_bytes(), 1u32.to_be_bytes());
            assert_ne!(0x01020304u32.to_ne_bytes(), 0x01020304u32.to_be_bytes());
            assert!(!unicast_if_readback_matches(&1u32.to_be_bytes(), 4, 1));
            assert!(!unicast_if_readback_matches(
                &0x01020304u32.to_be_bytes(),
                4,
                0x01020304
            ));
        }
    }

    /// Build one ancillary entry exactly like the kernel lays it out.
    #[cfg(test)]
    fn push_cmsg(buf: &mut Vec<u8>, level: i32, ctype: i32, payload: &[u8]) {
        let len = CMSG_HEADER_LEN + payload.len();
        buf.extend_from_slice(&len.to_ne_bytes());
        buf.extend_from_slice(&level.to_ne_bytes());
        buf.extend_from_slice(&ctype.to_ne_bytes());
        buf.extend_from_slice(payload);
        while buf.len() % CMSG_ALIGN != 0 {
            buf.push(0);
        }
    }

    #[cfg(test)]
    fn pktinfo_payload(addr: Ipv4Addr, ifindex: u32) -> [u8; PKTINFO_LEN] {
        let o = addr.octets();
        let mut p = [0u8; PKTINFO_LEN];
        p[..4].copy_from_slice(&o);
        p[4..].copy_from_slice(&ifindex.to_ne_bytes());
        p
    }

    #[test]
    fn pktinfo_match_reports_index_and_destination() {
        let addr: Ipv4Addr = "25.1.2.3".parse().unwrap();
        let mut ctrl = Vec::new();
        push_cmsg(&mut ctrl, PKTINFO_LEVEL_IP, PKTINFO_TYPE, &pktinfo_payload(addr, 11));
        let infos = parse_pktinfos(&ctrl).expect("well-formed ancillary parses");
        assert_eq!(
            infos,
            vec![PktInfo {
                ifindex: 11,
                addr
            }]
        );
        // The try_recv_from verdict: exact (index, addr) match only.
        assert!(infos.iter().any(|p| p.ifindex == 11 && p.addr == addr));
        assert!(!infos.iter().any(|p| p.ifindex == 12 && p.addr == addr));
        assert!(!infos
            .iter()
            .any(|p| p.ifindex == 11 && p.addr == Ipv4Addr::new(25, 1, 2, 4)));
    }

    #[test]
    fn pktinfo_foreign_entries_skipped_not_errors() {
        let addr: Ipv4Addr = "127.0.0.1".parse().unwrap();
        let mut ctrl = Vec::new();
        push_cmsg(&mut ctrl, 41, 19, &[9u8; 8]); // wrong level
        push_cmsg(&mut ctrl, 0, 7, &[9u8; 8]); // wrong type
        push_cmsg(&mut ctrl, PKTINFO_LEVEL_IP, PKTINFO_TYPE, &pktinfo_payload(addr, 1));
        let infos = parse_pktinfos(&ctrl).expect("foreign entries skipped");
        assert_eq!(infos.len(), 1);
        assert_eq!(infos[0].ifindex, 1);
        assert_eq!(infos[0].addr, addr);
    }

    #[test]
    fn pktinfo_empty_means_no_match_not_malformed() {
        let infos = parse_pktinfos(&[]).expect("empty ancillary is well-formed");
        assert!(infos.is_empty());
    }

    fn test_route(local: &str, index: u32) -> Ipv4Route {
        Ipv4Route {
            local: local.parse().unwrap(),
            index,
            name: format!("eth{index}"),
        }
    }

    #[test]
    fn verify_datagram_accepts_only_exact_route() {
        let route = test_route("25.1.2.3", 11);
        let mut ctrl = Vec::new();
        push_cmsg(
            &mut ctrl,
            PKTINFO_LEVEL_IP,
            PKTINFO_TYPE,
            &pktinfo_payload(route.local, route.index),
        );
        assert!(verify_datagram(&ctrl, &route));
        // Wrong index, same address.
        assert!(!verify_datagram(&ctrl, &test_route("25.1.2.3", 12)));
        // Same index, wrong destination.
        assert!(!verify_datagram(&ctrl, &test_route("25.1.2.4", 11)));
    }

    #[test]
    fn verify_datagram_rejects_malformed_and_empty() {
        let route = test_route("25.1.2.3", 11);
        assert!(!verify_datagram(&[], &route));
        // Truncated header.
        assert!(!verify_datagram(&[0u8; CMSG_HEADER_LEN - 1], &route));
        // Foreign entry only: well-formed but no pktinfo.
        let mut ctrl = Vec::new();
        push_cmsg(&mut ctrl, 41, PKTINFO_TYPE, &[9u8; PKTINFO_LEN]);
        assert!(!verify_datagram(&ctrl, &route));
        // Pktinfo present but trailing garbage after it.
        let mut trail = Vec::new();
        push_cmsg(
            &mut trail,
            PKTINFO_LEVEL_IP,
            PKTINFO_TYPE,
            &pktinfo_payload(route.local, route.index),
        );
        trail.push(0xFF);
        assert!(!verify_datagram(&trail, &route));
    }

    #[test]
    fn pktinfo_length_boundaries_reject() {
        // Truncated header.
        assert!(parse_pktinfos(&[0u8; CMSG_HEADER_LEN - 1]).is_none());
        // cmsg_len smaller than the header.
        let mut bad = vec![0u8; CMSG_HEADER_LEN];
        bad[..size_of::<usize>()].copy_from_slice(&(CMSG_HEADER_LEN - 1).to_ne_bytes());
        assert!(parse_pktinfos(&bad).is_none());
        // cmsg_len overrunning the buffer.
        let mut over = Vec::new();
        push_cmsg(&mut over, PKTINFO_LEVEL_IP, PKTINFO_TYPE, &[1u8; 4]);
        over.truncate(over.len() - 1);
        assert!(parse_pktinfos(&over).is_none());
        // pktinfo payload shorter than 8 bytes.
        let mut short = Vec::new();
        push_cmsg(&mut short, PKTINFO_LEVEL_IP, PKTINFO_TYPE, &[1u8; 4]);
        assert!(parse_pktinfos(&short).is_none());
        // Trailing byte that forms no header.
        let addr: Ipv4Addr = "10.0.0.5".parse().unwrap();
        let mut trail = Vec::new();
        push_cmsg(&mut trail, PKTINFO_LEVEL_IP, PKTINFO_TYPE, &pktinfo_payload(addr, 9));
        trail.push(0xFF);
        assert!(parse_pktinfos(&trail).is_none());
    }

    /// Live Windows-only check: loopback must resolve to a real up adapter.
    /// Never runs on Darwin/Linux hosts (no live Windows test is claimed).
    /// `try_recv_from` needs genuinely arriving traffic, so it is NOT
    /// exercised live here — no test traffic is generated.
    #[cfg(windows)]
    #[test]
    fn live_loopback_resolves_on_windows() {
        let route = route_for_local_ipv4(Ipv4Addr::LOCALHOST).unwrap();
        assert_eq!(route.local(), Ipv4Addr::LOCALHOST);
        assert_ne!(route.index(), 0);
        assert!(!route.name().is_empty());
        // A wildcard lookup must fail even on Windows.
        assert!(route_for_local_ipv4(Ipv4Addr::UNSPECIFIED).is_err());
    }

    /// Pin the pure parser's literals to the real Winsock ABI. If the
    /// `windows` crate ever renames values, this fails loudly instead of the
    /// parser silently disagreeing with the kernel.
    #[cfg(windows)]
    #[test]
    fn win_abi_layouts_agree() {
        use windows::Win32::Networking::WinSock::{
            CMSGHDR, IN_PKTINFO, IPPROTO_IP, IP_PKTINFO,
        };
        assert_eq!(IPPROTO_IP.0, PKTINFO_LEVEL_IP);
        assert_eq!(IP_PKTINFO, PKTINFO_TYPE);
        assert_eq!(std::mem::size_of::<CMSGHDR>(), CMSG_HEADER_LEN);
        assert_eq!(std::mem::size_of::<IN_PKTINFO>(), PKTINFO_LEN);
        // IN_PKTINFO field order the parser assumes: addr bytes, then ifindex.
        assert_eq!(std::mem::offset_of!(IN_PKTINFO, ipi_addr), 0);
        assert_eq!(std::mem::offset_of!(IN_PKTINFO, ipi_ifindex), 4);
    }
}
