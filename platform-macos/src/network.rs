//! Route-pinned IPv4 socket construction for local VPN/network experiments.
//! No route or firewall state is changed; every created socket is bound to
//! both the selected interface (Darwin IP_BOUND_IF) and its local IPv4.
//! Returned sockets are nonblocking for Tokio `from_std` interoperability.

use std::io;
use std::mem;
use std::net::{Ipv4Addr, SocketAddrV4, TcpListener, TcpStream, UdpSocket};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::time::{Duration, Instant};

/// A currently-up interface that owns an IPv4 address.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Ipv4Route {
    pub local_addr: Ipv4Addr,
    pub interface_index: u32,
    pub interface_name: String,
}

fn io_error(kind: io::ErrorKind, message: &'static str) -> io::Error {
    io::Error::new(kind, message)
}

/// Find the unique up interface assigned `local`. This deliberately accepts
/// any unambiguous IPv4 subnet (including public-looking VPN address ranges).
/// Loopback is not special-cased: 127.0.0.1 resolves through the up lo0 entry.
pub fn route_for_local_ipv4(local: Ipv4Addr) -> io::Result<Ipv4Route> {
    let mut head = std::ptr::null_mut();
    // SAFETY: `head` is a valid out pointer; successful results are released
    // below by the matching freeifaddrs call.
    if unsafe { libc::getifaddrs(&mut head) } != 0 {
        return Err(io::Error::last_os_error());
    }
    struct IfAddrsGuard(*mut libc::ifaddrs);
    impl Drop for IfAddrsGuard {
        fn drop(&mut self) {
            // SAFETY: pointer was returned successfully by getifaddrs.
            unsafe { libc::freeifaddrs(self.0) }
        }
    }
    let _guard = IfAddrsGuard(head);
    let mut selected: Option<Ipv4Route> = None;
    let mut current = head;
    while !current.is_null() {
        // SAFETY: current walks the valid linked list owned by _guard.
        let entry = unsafe { &*current };
        current = entry.ifa_next;
        if entry.ifa_addr.is_null()
            || entry.ifa_name.is_null()
            || (entry.ifa_flags as libc::c_uint & libc::IFF_UP as libc::c_uint) == 0
            || unsafe { (*entry.ifa_addr).sa_family as libc::c_int } != libc::AF_INET
        {
            continue;
        }
        // SAFETY: AF_INET address is a sockaddr_in.
        let sin = unsafe { &*(entry.ifa_addr as *const libc::sockaddr_in) };
        let address = Ipv4Addr::from(u32::from_be(sin.sin_addr.s_addr));
        if address != local {
            continue;
        }
        // Names from getifaddrs are NUL-terminated system-owned strings.
        let name = unsafe { std::ffi::CStr::from_ptr(entry.ifa_name) }
            .to_string_lossy()
            .into_owned();
        let c_name = std::ffi::CString::new(name.as_bytes())
            .map_err(|_| io_error(io::ErrorKind::InvalidData, "invalid interface name"))?;
        // SAFETY: valid NUL-terminated interface name.
        let index = unsafe { libc::if_nametoindex(c_name.as_ptr()) };
        if index == 0 {
            continue;
        }
        let found = Ipv4Route {
            local_addr: local,
            interface_index: index,
            interface_name: name,
        };
        if let Some(previous) = &selected {
            if previous.interface_index != found.interface_index
                || previous.interface_name != found.interface_name
            {
                return Err(io_error(
                    io::ErrorKind::AddrNotAvailable,
                    "IPv4 address is ambiguous across interfaces",
                ));
            }
        } else {
            selected = Some(found);
        }
    }
    selected.ok_or_else(|| {
        io_error(
            io::ErrorKind::AddrNotAvailable,
            "IPv4 address is not assigned to an up interface",
        )
    })
}

/// Ask the kernel which local IPv4 route it would use for a literal remote
/// address. UDP connect only configures the socket; it sends no datagram.
/// The selected source address must map back to one unique up interface.
pub fn route_for_remote_ipv4(remote_addr: Ipv4Addr) -> io::Result<Ipv4Route> {
    if remote_addr.is_unspecified()
        || remote_addr.is_multicast()
        || remote_addr == Ipv4Addr::BROADCAST
    {
        return Err(io_error(
            io::ErrorKind::InvalidInput,
            "invalid remote IPv4 address",
        ));
    }
    let probe = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0))?;
    probe.connect(SocketAddrV4::new(remote_addr, 9))?;
    let local = match probe.local_addr()?.ip() {
        std::net::IpAddr::V4(address) if !address.is_unspecified() => address,
        _ => {
            return Err(io_error(
                io::ErrorKind::AddrNotAvailable,
                "route has no IPv4 source",
            ))
        }
    };
    route_for_local_ipv4(local)
}

fn validate_route(route: &Ipv4Route) -> io::Result<()> {
    let current = route_for_local_ipv4(route.local_addr)?;
    if current.interface_index != route.interface_index
        || current.interface_name != route.interface_name
    {
        return Err(io_error(
            io::ErrorKind::AddrNotAvailable,
            "selected IPv4 route changed",
        ));
    }
    Ok(())
}

fn new_socket(kind: libc::c_int, route: &Ipv4Route) -> io::Result<OwnedFd> {
    validate_route(route)?;
    // Avoid relying on platform-specific SOCK_CLOEXEC support; set and check
    // FD_CLOEXEC before the descriptor can escape.
    let fd = unsafe { libc::socket(libc::AF_INET, kind, 0) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: socket returned a new owned descriptor.
    let owned = unsafe { OwnedFd::from_raw_fd(fd) };
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFD) };
    if flags < 0 || unsafe { libc::fcntl(fd, libc::F_SETFD, flags | libc::FD_CLOEXEC) } < 0 {
        return Err(io::Error::last_os_error());
    }
    let status_flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
    if status_flags < 0
        || unsafe { libc::fcntl(fd, libc::F_SETFL, status_flags | libc::O_NONBLOCK) } < 0
    {
        return Err(io::Error::last_os_error());
    }
    let index: libc::c_uint = route.interface_index;
    // IP_BOUND_IF is Darwin's IPv4 interface-binding socket option.
    if unsafe {
        libc::setsockopt(
            fd,
            libc::IPPROTO_IP,
            libc::IP_BOUND_IF,
            &index as *const _ as *const libc::c_void,
            mem::size_of_val(&index) as libc::socklen_t,
        )
    } != 0
    {
        return Err(io::Error::last_os_error());
    }
    Ok(owned)
}

fn bind_local(fd: libc::c_int, route: &Ipv4Route, port: u16) -> io::Result<()> {
    let address = libc::sockaddr_in {
        sin_len: mem::size_of::<libc::sockaddr_in>() as u8,
        sin_family: libc::AF_INET as libc::sa_family_t,
        sin_port: port.to_be(),
        sin_addr: libc::in_addr {
            s_addr: u32::from_ne_bytes(route.local_addr.octets()),
        },
        sin_zero: [0; 8],
    };
    // SAFETY: address is initialized sockaddr_in with the exact structure size.
    if unsafe {
        libc::bind(
            fd,
            &address as *const _ as *const libc::sockaddr,
            mem::size_of_val(&address) as libc::socklen_t,
        )
    } != 0
    {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// Create a UDP socket bound to the selected local IPv4 and Darwin interface.
pub fn bind_udp(route: &Ipv4Route, port: u16) -> io::Result<UdpSocket> {
    let fd = new_socket(libc::SOCK_DGRAM, route)?;
    bind_local(fd.as_raw_fd(), route, port)?;
    // SAFETY: from_raw_fd takes ownership; fd is released from OwnedFd first.
    Ok(unsafe { UdpSocket::from_raw_fd(std::os::fd::IntoRawFd::into_raw_fd(fd)) })
}

/// Create a TCP listener bound to the selected local IPv4 and Darwin interface.
pub fn bind_tcp_listener(route: &Ipv4Route, port: u16) -> io::Result<TcpListener> {
    let fd = new_socket(libc::SOCK_STREAM, route)?;
    bind_local(fd.as_raw_fd(), route, port)?;
    if unsafe { libc::listen(fd.as_raw_fd(), 128) } != 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: from_raw_fd takes ownership; fd is released from OwnedFd first.
    Ok(unsafe { TcpListener::from_raw_fd(std::os::fd::IntoRawFd::into_raw_fd(fd)) })
}

/// Connect to a literal IPv4 peer through `route`, binding interface and
/// source address before connect. The nonblocking connect is deadline-bounded;
/// the successful stream is returned in blocking mode for tungstenite clients.
pub fn connect_tcp(
    route: &Ipv4Route,
    remote: SocketAddrV4,
    timeout: Duration,
) -> io::Result<TcpStream> {
    if remote.ip().is_unspecified()
        || remote.ip().is_multicast()
        || *remote.ip() == Ipv4Addr::BROADCAST
    {
        return Err(io_error(
            io::ErrorKind::InvalidInput,
            "invalid remote IPv4 address",
        ));
    }
    validate_route(route)?;
    let deadline = Instant::now()
        .checked_add(timeout)
        .ok_or_else(|| io_error(io::ErrorKind::InvalidInput, "connect timeout is too large"))?;
    let fd = new_socket(libc::SOCK_STREAM, route)?;
    bind_local(fd.as_raw_fd(), route, 0)?;
    if timeout.is_zero() || Instant::now() >= deadline {
        return Err(io::Error::new(
            io::ErrorKind::TimedOut,
            "TCP connect timed out",
        ));
    }

    let address = libc::sockaddr_in {
        sin_len: mem::size_of::<libc::sockaddr_in>() as u8,
        sin_family: libc::AF_INET as libc::sa_family_t,
        sin_port: remote.port().to_be(),
        sin_addr: libc::in_addr {
            s_addr: u32::from_ne_bytes(remote.ip().octets()),
        },
        sin_zero: [0; 8],
    };
    // SAFETY: initialized sockaddr_in remains alive through this call.
    let connect_result = unsafe {
        libc::connect(
            fd.as_raw_fd(),
            &address as *const _ as *const libc::sockaddr,
            mem::size_of_val(&address) as libc::socklen_t,
        )
    };
    if connect_result == 0 && Instant::now() >= deadline {
        return Err(io::Error::new(
            io::ErrorKind::TimedOut,
            "TCP connect timed out",
        ));
    }
    if connect_result != 0 {
        let error = io::Error::last_os_error();
        match error.raw_os_error() {
            Some(libc::EINPROGRESS)
            | Some(libc::EALREADY)
            | Some(libc::EINTR)
            | Some(libc::EWOULDBLOCK) => {}
            _ => return Err(error),
        }
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "TCP connect timed out",
                ));
            }
            // poll(2) uses signed milliseconds. Round up so sub-ms budgets
            // aren't accidentally treated as an unbounded zero timeout.
            let millis = remaining
                .as_millis()
                .saturating_add(u128::from(remaining.subsec_nanos() % 1_000_000 != 0))
                .max(1)
                .min(libc::c_int::MAX as u128);
            let poll_timeout = libc::c_int::try_from(millis).map_err(|_| {
                io_error(
                    io::ErrorKind::InvalidInput,
                    "connect timeout conversion failed",
                )
            })?;
            let mut event = libc::pollfd {
                fd: fd.as_raw_fd(),
                events: libc::POLLOUT,
                revents: 0,
            };
            // SAFETY: one writable pollfd; timeout is checked and bounded.
            let polled = unsafe { libc::poll(&mut event, 1, poll_timeout) };
            if polled < 0 {
                let poll_error = io::Error::last_os_error();
                if poll_error.raw_os_error() == Some(libc::EINTR) {
                    continue;
                }
                return Err(poll_error);
            }
            if polled == 0 {
                if Instant::now() >= deadline {
                    return Err(io::Error::new(
                        io::ErrorKind::TimedOut,
                        "TCP connect timed out",
                    ));
                }
                continue;
            }
            let mut socket_error: libc::c_int = 0;
            let mut length = mem::size_of_val(&socket_error) as libc::socklen_t;
            // SAFETY: output value and length are valid writable storage.
            if unsafe {
                libc::getsockopt(
                    fd.as_raw_fd(),
                    libc::SOL_SOCKET,
                    libc::SO_ERROR,
                    &mut socket_error as *mut _ as *mut libc::c_void,
                    &mut length,
                )
            } != 0
            {
                return Err(io::Error::last_os_error());
            }
            if length as usize != mem::size_of_val(&socket_error) {
                return Err(io_error(
                    io::ErrorKind::InvalidData,
                    "invalid socket error result",
                ));
            }
            if socket_error != 0 {
                return Err(io::Error::from_raw_os_error(socket_error));
            }
            if Instant::now() >= deadline {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "TCP connect timed out",
                ));
            }
            break;
        }
    }
    let stream = unsafe { TcpStream::from_raw_fd(std::os::fd::IntoRawFd::into_raw_fd(fd)) };
    // Restore blocking mode only after successful connection for sync clients.
    stream.set_nonblocking(false)?;
    let local_addr = stream.local_addr()?;
    if local_addr.ip() != std::net::IpAddr::V4(route.local_addr) {
        return Err(io_error(
            io::ErrorKind::AddrNotAvailable,
            "TCP source address mismatch",
        ));
    }
    Ok(stream)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::time::Duration;

    fn loopback_route() -> Ipv4Route {
        route_for_local_ipv4(Ipv4Addr::LOCALHOST).expect("up loopback IPv4")
    }

    fn bound_if(fd: libc::c_int) -> u32 {
        let mut index: libc::c_uint = 0;
        let mut len = mem::size_of_val(&index) as libc::socklen_t;
        // SAFETY: valid fd, writable result/length storage.
        let result = unsafe {
            libc::getsockopt(
                fd,
                libc::IPPROTO_IP,
                libc::IP_BOUND_IF,
                &mut index as *mut _ as *mut libc::c_void,
                &mut len,
            )
        };
        assert_eq!(result, 0, "IP_BOUND_IF readback");
        assert_eq!(len as usize, mem::size_of_val(&index));
        index
    }

    #[test]
    fn loopback_udp_is_interface_pinned_and_transfers_data() {
        let route = loopback_route();
        let receiver = bind_udp(&route, 0).unwrap();
        let sender = bind_udp(&route, 0).unwrap();
        assert_eq!(bound_if(receiver.as_raw_fd()), route.interface_index);
        assert_eq!(bound_if(sender.as_raw_fd()), route.interface_index);
        sender
            .send_to(b"route-pinned", receiver.local_addr().unwrap())
            .unwrap();
        let mut buf = [0u8; 32];
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        let (n, from) = loop {
            match receiver.recv_from(&mut buf) {
                Ok(result) => break result,
                Err(e)
                    if e.kind() == io::ErrorKind::WouldBlock
                        && std::time::Instant::now() < deadline =>
                {
                    std::thread::sleep(Duration::from_millis(2));
                }
                Err(e) => panic!("UDP receive failed: {e}"),
            }
        };
        assert_eq!(&buf[..n], b"route-pinned");
        assert_eq!(from.ip(), route.local_addr);
    }

    #[test]
    fn loopback_tcp_listener_is_interface_pinned_and_accepts() {
        let route = loopback_route();
        let listener = bind_tcp_listener(&route, 0).unwrap();
        assert_eq!(bound_if(listener.as_raw_fd()), route.interface_index);
        listener.set_nonblocking(true).unwrap();
        let target = match listener.local_addr().unwrap() {
            std::net::SocketAddr::V4(address) => address,
            _ => panic!("listener unexpectedly bound IPv6"),
        };
        let start = Instant::now();
        let timeout = connect_tcp(&route, target, Duration::ZERO).unwrap_err();
        assert_eq!(timeout.kind(), io::ErrorKind::TimedOut);
        assert!(start.elapsed() < Duration::from_millis(100));

        let mut client = connect_tcp(&route, target, Duration::from_secs(2)).unwrap();
        assert_eq!(
            client.local_addr().unwrap().ip(),
            std::net::IpAddr::V4(route.local_addr)
        );
        assert_eq!(bound_if(client.as_raw_fd()), route.interface_index);
        let (mut accepted, peer) = loop {
            match listener.accept() {
                Ok(pair) => break pair,
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                    std::thread::sleep(Duration::from_millis(5));
                }
                Err(e) => panic!("accept failed: {e}"),
            }
        };
        accepted.set_nonblocking(false).unwrap();
        assert_eq!(peer.ip(), route.local_addr);
        client.write_all(b"tcp-bound").unwrap();
        let mut bytes = [0u8; 16];
        let n = accepted.read(&mut bytes).unwrap();
        assert_eq!(&bytes[..n], b"tcp-bound");
    }

    #[test]
    fn literal_remote_route_discovery_selects_loopback_without_sending() {
        let route = route_for_remote_ipv4(Ipv4Addr::LOCALHOST).unwrap();
        assert_eq!(route.local_addr, Ipv4Addr::LOCALHOST);
        assert_eq!(route, loopback_route());
    }

    #[test]
    fn missing_route_fails_without_fallback() {
        let route = Ipv4Route {
            local_addr: Ipv4Addr::new(203, 0, 113, 254),
            interface_index: u32::MAX,
            interface_name: "missing-test-route".into(),
        };
        let result = bind_udp(&route, 0);
        assert!(matches!(result, Err(e) if e.kind() == io::ErrorKind::AddrNotAvailable));
    }
}
