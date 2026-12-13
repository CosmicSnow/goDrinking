//! Guarded UDP socket for the private ICE path.
//!
//! [`GuardedUdp`] wraps a bound Tokio UDP socket and implements
//! [`webrtc::util::Conn`] with a default-closed allowlist: one expected
//! remote IPv4 bound exactly once, plus up to [`MAX_AUTHORIZED_PORTS`]
//! distinct ports on that IP. Anything else is refused *before* it can
//! affect the wire:
//!
//! * outgoing: the destination is checked under the guard mutex and a wrong
//!   destination returns before any syscall runs, so a wrong `send_to`
//!   emits zero UDP datagrams;
//! * incoming: datagrams from non-authorized sources are dropped inside
//!   `recv_from` and never returned to the caller;
//! * [`GuardedUdp::close`] (the cancel path) unblocks a pending `recv_from`
//!   and rejects every further send.
//!
//! This matches what `webrtc-ice`'s `UDPMuxDefault` worker consumes
//! (`recv_from`, `send_to`, `local_addr`). [`Conn::connect`],
//! [`Conn::send`] and [`Conn::recv`] return `Unsupported`: a connected
//! socket would let `send` bypass the per-datagram destination check, so
//! there is deliberately no connected mode — no `connect` without the guard.
//! Do NOT assume this is wired into any `PeerConnection` yet; it is a
//! standalone socket wrapper, integration is a later lane.
//!
//! All rejections are redacted: fixed messages, never the endpoint, the
//! invite, or any packet bytes.

use std::collections::HashSet;
use std::fmt;
use std::io;
use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4};
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc, Mutex,
};

use async_trait::async_trait;
use tokio::net::UdpSocket;
use tokio::sync::watch;
use webrtc::util::{Conn, Error as UtilError, Result as UtilResult};

/// Maximum distinct authorized remote ports per guard.
pub const MAX_AUTHORIZED_PORTS: usize = 64;

/// Platform native-receive callback shape (mirrors the app lane's
/// `IngressVerifier` alias exactly, so its values plug in directly): one
/// native receive attempt on the guard's socket. Returns `Ok(None)` for a
/// consumed drop and `WouldBlock` only when idle. Must not nest a readiness
/// operation — core owns `ready`/`try_io` around every call.
pub type NativeReceiver = Box<
    dyn Fn(&UdpSocket, &mut [u8]) -> io::Result<Option<(usize, SocketAddr)>>
        + Send
        + Sync
        + 'static,
>;

fn denied() -> UtilError {
    UtilError::from(io::Error::new(
        io::ErrorKind::PermissionDenied,
        "guarded-ice: destination not authorized",
    ))
}

fn closed_err() -> UtilError {
    UtilError::ErrUseClosedNetworkConn
}

fn invalid_endpoint() -> UtilError {
    UtilError::from(io::Error::new(
        io::ErrorKind::InvalidInput,
        "guarded-ice: invalid endpoint",
    ))
}

fn unsupported() -> UtilError {
    UtilError::from(io::Error::new(
        io::ErrorKind::Unsupported,
        "guarded-ice: operation not supported",
    ))
}

fn poisoned() -> UtilError {
    UtilError::from(io::Error::new(
        io::ErrorKind::Other,
        "guarded-ice: internal lock poisoned",
    ))
}

/// Endpoint rule shared with the room-invite sibling: an assigned literal
/// IPv4 unicast, or `127.0.0.1` as the explicit loopback test path. Wildcard,
/// multicast, broadcast, reserved `240/4` and non-test loopback are refused.
fn validate_unicast_ip(ip: Ipv4Addr) -> Result<(), UtilError> {
    if ip.is_unspecified()
        || ip.is_multicast()
        || ip.is_broadcast()
        || ip.octets()[0] >= 240
        || (ip.is_loopback() && ip != Ipv4Addr::LOCALHOST)
    {
        return Err(invalid_endpoint());
    }
    Ok(())
}

struct GuardState {
    expected_ip: Option<Ipv4Addr>,
    authorized_ports: HashSet<u16>,
    closed: bool,
}

/// UDP socket wrapper with a default-closed peer allowlist.
//
// Created from an already-bound [`UdpSocket`] whose local address must be a
// concrete IPv4 (loopback `127.0.0.1` or an assigned address — never the
// wildcard). Starts with no authorized peer: every `send_to` fails and every
// received datagram is dropped until [`Self::authorize_peer`] binds the
// expected remote.
pub struct GuardedUdp {
    socket: UdpSocket,
    state: Mutex<GuardState>,
    /// Close broadcast: a `watch` channel (not a single-permit `Notify`) so
    /// a close racing `recv_from` setup can never be missed, for one waiter
    /// or for all of them. Terminal state, never re-armed.
    closed_tx: watch::Sender<bool>,
    /// One guard serves one peer connection: set once by [`Self::claim_for_mux`],
    /// never reset. Clones claimed elsewhere are rejected at attach time.
    mux_claimed: AtomicBool,
    /// Optional platform native receiver (Windows route verification). When
    /// present, ALL ingress flows through it — there is no unverified
    /// fallback to the raw socket. `None` reuses the standard socket path.
    receiver: Option<NativeReceiver>,
}

// Manual `Debug`: endpoint state only, never packet bytes or keys (there are
// no keys here — and the allowlist prints as counts, not addresses).
impl fmt::Debug for GuardedUdp {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let (local, expected, ports, closed, has_receiver) = match self.state.lock() {
            Ok(s) => (
                self.socket.local_addr().ok(),
                s.expected_ip,
                s.authorized_ports.len(),
                s.closed,
                self.receiver.is_some(),
            ),
            Err(_) => (None, None, 0, true, false),
        };
        f.debug_struct("GuardedUdp")
            .field("local", &local)
            .field("expected_ip", &expected)
            .field("authorized_ports", &ports)
            .field("closed", &closed)
            .field("has_receiver", &has_receiver)
            .finish_non_exhaustive()
    }
}

impl GuardedUdp {
    fn new_inner(socket: UdpSocket, receiver: Option<NativeReceiver>) -> Result<Self, UtilError> {
        match socket.local_addr().map_err(UtilError::from)? {
            SocketAddr::V4(local) => {
                validate_unicast_ip(*local.ip())?;
                if local.port() == 0 {
                    return Err(invalid_endpoint());
                }
            }
            SocketAddr::V6(_) => return Err(invalid_endpoint()),
        }
        Ok(Self {
            socket,
            state: Mutex::new(GuardState {
                expected_ip: None,
                authorized_ports: HashSet::new(),
                closed: false,
            }),
            closed_tx: watch::Sender::new(false),
            mux_claimed: AtomicBool::new(false),
            receiver,
        })
    }

    /// Wrap a bound UDP socket. Rejects wildcard/non-IPv4 local addresses.
    pub fn new(socket: UdpSocket) -> Result<Self, UtilError> {
        Self::new_inner(socket, None)
    }

    /// Wrap an already-bound std socket (e.g. from a native interface
    /// author): the socket is switched to non-blocking and taken over.
    /// Local-address rules are identical to [`Self::new`].
    pub fn from_std(sock: std::net::UdpSocket) -> io::Result<Self> {
        Self::from_std_with_receiver(sock, None)
    }

    /// Wrap an already-bound std socket plus an optional platform native
    /// receiver (e.g. the app lane's `IngressVerifier` from
    /// `into_parts`). The socket is switched to non-blocking and taken
    /// over; local-address rules are identical to [`Self::new`]. When the
    /// receiver is present, ALL ingress flows through it — there is no
    /// unverified fallback to the raw socket. `None` reuses the standard
    /// socket path.
    pub fn from_std_with_receiver(
        sock: std::net::UdpSocket,
        receiver: Option<NativeReceiver>,
    ) -> io::Result<Self> {
        sock.set_nonblocking(true)?;
        let socket = UdpSocket::from_std(sock)?;
        Self::new_inner(socket, receiver).map_err(|_| {
            io::Error::new(io::ErrorKind::InvalidInput, "guarded-ice: invalid endpoint")
        })
    }

    /// Bind + wrap in one step for tests and the loopback fixture path.
    pub fn bind_v4(ip: Ipv4Addr, port: u16) -> io::Result<Self> {
        let sock = std::net::UdpSocket::bind(SocketAddrV4::new(ip, port))?;
        Self::from_std(sock)
    }

    /// Bound local address as IPv4, if the socket still reports one.
    pub fn local_ipv4(&self) -> Option<SocketAddrV4> {
        match self.socket.local_addr().ok()? {
            SocketAddr::V4(v4) => Some(v4),
            SocketAddr::V6(_) => None,
        }
    }

    /// Bind the expected remote IPv4 (exactly once) and authorize one port
    /// on it. The first call fixes the IP; later calls must carry the same
    /// IP and only add ports, up to [`MAX_AUTHORIZED_PORTS`] distinct ports.
    /// A different IP, port 0, a non-unicast address, a full port set, or a
    /// closed guard all fail; none of them changes the stored allowlist.
    ///
    /// Unit tests only. Production binds the IP via [`Self::bind_peer_ip`]
    /// and adopts exact ports through validated trickle (see the media
    /// route); integration tests exercise that path instead.
    #[cfg(test)]
    pub fn authorize_peer(&self, peer: SocketAddrV4) -> Result<(), UtilError> {
        if peer.port() == 0 {
            return Err(invalid_endpoint());
        }
        validate_unicast_ip(*peer.ip())?;
        self.bind_peer_ip(*peer.ip())?;
        self.authorize_port_for(peer)
    }

    /// Bind the expected remote IPv4 exactly once, authorizing no ports.
    /// The template may then be built (inert: no outbound/ingress) and the
    /// exact UDP port adopted later from validated trickle. Same-IP repeats
    /// are idempotent; a different IP, a non-unicast address, or a closed
    /// guard fails — a candidate can never choose the peer IP.
    pub fn bind_peer_ip(&self, ip: Ipv4Addr) -> Result<(), UtilError> {
        validate_unicast_ip(ip)?;
        let mut state = self.state.lock().map_err(|_| poisoned())?;
        if state.closed {
            return Err(closed_err());
        }
        match state.expected_ip {
            None => {
                state.expected_ip = Some(ip);
                Ok(())
            }
            Some(existing) if existing == ip => Ok(()),
            Some(_) => Err(denied()),
        }
    }

    /// Authorize one exact port on the already-bound expected IP, after its
    /// candidate has passed strict grammar validation. Fails closed with no
    /// state change when no peer IP is bound, when the address names a
    /// different IP (the candidate cannot choose the peer), when the port
    /// is 0 or the 64-port bound is reached, or when the guard is closed.
    ///
    /// Crate-internal: the media trickle path is the only production caller
    /// (post-validation, post-PC-accept in the current gate order).
    pub(crate) fn authorize_port_for(&self, peer: SocketAddrV4) -> Result<(), UtilError> {
        if peer.port() == 0 {
            return Err(invalid_endpoint());
        }
        let mut state = self.state.lock().map_err(|_| poisoned())?;
        if state.closed {
            return Err(closed_err());
        }
        match state.expected_ip {
            Some(ip) if ip == *peer.ip() => {}
            _ => return Err(denied()),
        }
        if !state.authorized_ports.contains(&peer.port())
            && state.authorized_ports.len() >= MAX_AUTHORIZED_PORTS
        {
            return Err(denied());
        }
        state.authorized_ports.insert(peer.port());
        Ok(())
    }

    /// Attach this guard to its single peer connection (mux). The first
    /// claim wins; every later one — a clone aimed at a second PC — fails.
    /// Non-reset: closing does not release the claim.
    pub fn claim_for_mux(&self) -> Result<(), UtilError> {
        self.mux_claimed
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .map(|_| ())
            .map_err(|_| {
                UtilError::from(io::Error::new(
                    io::ErrorKind::AlreadyExists,
                    "guarded-ice: guard already attached",
                ))
            })
    }

    /// The bound expected remote IP, if any.
    pub fn expected_ip(&self) -> Option<Ipv4Addr> {
        self.state.lock().ok().and_then(|s| s.expected_ip)
    }

    /// Number of currently authorized remote ports.
    pub fn authorized_port_count(&self) -> usize {
        self.state
            .lock()
            .map(|s| s.authorized_ports.len())
            .unwrap_or(0)
    }

    /// Whether the guard is closed: sends fail and pending reads unblock.
    pub fn is_closed(&self) -> bool {
        self.state.lock().map(|s| s.closed).unwrap_or(true)
    }

    /// Cancel/close the guard: unblocks every pending `recv_from` (they
    /// return a closed error) and rejects every further `send_to` and
    /// port authorization. Idempotent; never touches the underlying socket fd.
    pub async fn close(&self) -> UtilResult<()> {
        self.revoke();
        Ok(())
    }

    /// Synchronously revoke: mark closed and notify all waiters via
    /// `send_replace` (stored version, never missed). Safe to call from
    /// `Drop` (no await, ignores poison) and on `stop()` entry before any
    /// await runs. Idempotent; never touches the socket fd.
    pub(crate) fn revoke(&self) {
        if let Ok(mut state) = self.state.lock() {
            state.closed = true;
        }
        let _ = self.closed_tx.send_replace(true);
    }

    /// One ingress attempt: platform callback when present, raw socket
    /// otherwise. Returns `Ok(None)` for a consumed drop (callback path
    /// only). Stale readiness re-awaits inside (each spin requires a fresh
    /// readiness event, so no tight loop); every other I/O failure is
    /// redacted to a fixed message.
    async fn recv_one(&self, buf: &mut [u8]) -> UtilResult<Option<(usize, SocketAddr)>> {
        let Some(cb) = self.receiver.as_ref() else {
            // Standard path: raw socket receive, no callback involved.
            return self
                .socket
                .recv_from(buf)
                .await
                .map(Some)
                .map_err(UtilError::from);
        };
        // Callback path: core owns readiness; the callback performs exactly
        // one native receive attempt and must not nest a readiness op.
        loop {
            self.socket
                .ready(tokio::io::Interest::READABLE)
                .await
                .map_err(|_| invalid_endpoint())?;
            match self
                .socket
                .try_io(tokio::io::Interest::READABLE, || cb(&self.socket, buf))
            {
                Ok(None) => return Ok(None),
                Ok(Some((n, addr))) => {
                    if n > buf.len() {
                        return Err(invalid_endpoint());
                    }
                    return Ok(Some((n, addr)));
                }
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => continue,
                Err(_) => return Err(invalid_endpoint()),
            }
        }
    }
}

impl Drop for GuardedUdp {
    /// Backstop: a guard dropped without an explicit close still revokes
    /// synchronously, so no borrowed socket path can outlive it unobserved.
    /// Pending `recv_from` waiters wake via the watch broadcast and fail
    /// closed on their next loop check.
    fn drop(&mut self) {
        self.revoke();
    }
}

#[async_trait]
impl Conn for GuardedUdp {
    /// Deliberately unsupported: a connected socket would let `send` bypass
    /// the per-datagram destination guard. There is no connected mode.
    async fn connect(&self, _addr: SocketAddr) -> UtilResult<()> {
        Err(unsupported())
    }

    /// Deliberately unsupported, same reason as [`Conn::connect`]: the mux
    /// path uses [`Conn::recv_from`], which filters by source.
    async fn recv(&self, _buf: &mut [u8]) -> UtilResult<usize> {
        Err(unsupported())
    }

    /// Next datagram from an authorized source only. Unauthorized ingress is
    /// dropped here and never returned; a closed guard unblocks every pending
    /// read with a closed error (watch broadcast: no missed wakeup, one
    /// waiter or all).
    ///
    /// With a platform receiver ([`Self::from_std_with_receiver`]), every
    /// ingress attempt flows through that callback — never the raw socket —
    /// inside core-owned `ready`/`try_io`. `Ok(None)` is a consumed drop:
    /// readiness is deliberately retained, so the worker yields before
    /// looping to avoid starving the runtime under flood.
    async fn recv_from(&self, buf: &mut [u8]) -> UtilResult<(usize, SocketAddr)> {
        let mut closed_rx = self.closed_tx.subscribe();
        loop {
            // Terminal flag first: a guard closed before this call never
            // blocks, even if no datagram ever arrives.
            if *closed_rx.borrow() {
                return Err(closed_err());
            }
            tokio::select! {
                biased;
                // Version bump observed: loop back and take the closed branch.
                // Firing between the borrow above and this select still lands
                // here, so the close can never slip through.
                _ = closed_rx.changed() => continue,
                res = self.recv_one(buf) => {
                    let Some((n, addr)) = res? else {
                        // Consumed drop: readiness retained by `try_io`, so
                        // yield before looping — no tight-loop starvation
                        // under flood, cancellation still observed next turn.
                        tokio::task::yield_now().await;
                        continue;
                    };
                    let allowed = match addr {
                        SocketAddr::V4(from) => self
                            .state
                            .lock()
                            .map(|s| {
                                !s.closed
                                    && s.expected_ip == Some(*from.ip())
                                    && s.authorized_ports.contains(&from.port())
                            })
                            .unwrap_or(false),
                        SocketAddr::V6(_) => false,
                    };
                    if allowed {
                        return Ok((n, addr));
                    }
                    // Wrong ingress: dropped before returning; keep waiting.
                    continue;
                }
            }
        }
    }

    /// Deliberately unsupported, same reason as [`Conn::connect`]: `send`
    /// on a connected socket cannot carry (and therefore cannot check) a
    /// per-datagram destination.
    async fn send(&self, _buf: &[u8]) -> UtilResult<usize> {
        Err(unsupported())
    }

    /// Send to an authorized destination only. The destination is validated
    /// under the guard mutex and a wrong destination returns before any
    /// syscall, emitting zero datagrams. The syscall itself runs without
    /// holding the mutex across an await (`try_send_to` first, async
    /// `send_to` only as a `WouldBlock` fallback for the already-authorized
    /// destination).
    async fn send_to(&self, buf: &[u8], target: SocketAddr) -> UtilResult<usize> {
        let target_v4 = match target {
            SocketAddr::V4(v4) => v4,
            SocketAddr::V6(_) => return Err(denied()),
        };
        // Check and non-blocking send share one critical section with no
        // await inside, so a wrong destination can never reach the syscall.
        let direct: io::Result<usize> = {
            let state = self.state.lock().map_err(|_| poisoned())?;
            if state.closed {
                return Err(closed_err());
            }
            match state.expected_ip {
                Some(ip) if ip == *target_v4.ip() => {}
                _ => return Err(denied()),
            }
            if !state.authorized_ports.contains(&target_v4.port()) {
                return Err(denied());
            }
            self.socket.try_send_to(buf, target)
        };
        match direct {
            Ok(n) => Ok(n),
            // Transmit buffer momentarily full for an already-authorized
            // destination: wait for writability, then re-validate and retry
            // atomically (still no await inside the check+syscall hold).
            // Residual race vs. a concurrent close can emit one in-flight
            // datagram to an authorized peer; it can never emit to a wrong
            // destination, which always fails above before any syscall.
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                self.socket
                    .ready(tokio::io::Interest::WRITABLE)
                    .await
                    .map_err(UtilError::from)?;
                let retry = {
                    let state = self.state.lock().map_err(|_| poisoned())?;
                    if state.closed {
                        return Err(closed_err());
                    }
                    match state.expected_ip {
                        Some(ip) if ip == *target_v4.ip() => {}
                        _ => return Err(denied()),
                    }
                    if !state.authorized_ports.contains(&target_v4.port()) {
                        return Err(denied());
                    }
                    self.socket.try_send_to(buf, target)
                };
                retry.map_err(UtilError::from)
            }
            Err(e) => Err(UtilError::from(e)),
        }
    }

    fn local_addr(&self) -> UtilResult<SocketAddr> {
        self.socket.local_addr().map_err(UtilError::from)
    }

    fn remote_addr(&self) -> Option<SocketAddr> {
        self.expected_ip().map(|ip| {
            // The guard authorizes ports, not one connection: report the IP
            // with port 0 as "no single remote" is unrepresentable here.
            // Callers needing the exact peer port track their authorized set.
            SocketAddr::V4(SocketAddrV4::new(ip, 0))
        })
    }

    async fn close(&self) -> UtilResult<()> {
        Self::close(self).await
    }

    fn as_any(&self) -> &(dyn std::any::Any + Send + Sync) {
        self
    }
}

/// Shared handle into the UDPMux worker: [`UDPMuxParams`] takes its
/// connection by value, so the mux holds a cloneable `Arc` delegate while
/// the caller retains the original [`GuardedUdp`] for late adoption
/// (authorizing an inert template) and teardown. All checks stay atomic
/// inside the single guard mutex.
#[derive(Clone)]
pub(crate) struct SharedGuard(pub Arc<GuardedUdp>);

#[async_trait]
impl Conn for SharedGuard {
    async fn connect(&self, addr: SocketAddr) -> UtilResult<()> {
        self.0.connect(addr).await
    }
    async fn recv(&self, buf: &mut [u8]) -> UtilResult<usize> {
        self.0.recv(buf).await
    }
    async fn recv_from(&self, buf: &mut [u8]) -> UtilResult<(usize, SocketAddr)> {
        self.0.recv_from(buf).await
    }
    async fn send(&self, buf: &[u8]) -> UtilResult<usize> {
        self.0.send(buf).await
    }
    async fn send_to(&self, buf: &[u8], target: SocketAddr) -> UtilResult<usize> {
        self.0.send_to(buf, target).await
    }
    fn local_addr(&self) -> UtilResult<SocketAddr> {
        self.0.local_addr()
    }
    fn remote_addr(&self) -> Option<SocketAddr> {
        self.0.remote_addr()
    }
    async fn close(&self) -> UtilResult<()> {
        self.0.close().await
    }
    fn as_any(&self) -> &(dyn std::any::Any + Send + Sync) {
        self
    }
}

#[cfg(test)]
mod guarded_ice_tests {
    use super::*;
    use std::time::Duration;
    use tokio::time::timeout;

    async fn bind_loopback() -> UdpSocket {
        UdpSocket::bind(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0))
            .await
            .expect("loopback bind")
    }

    fn sock_v4(s: &UdpSocket) -> SocketAddrV4 {
        match s.local_addr().expect("local addr") {
            SocketAddr::V4(v4) => v4,
            SocketAddr::V6(_) => panic!("expected IPv4 loopback"),
        }
    }

    #[tokio::test]
    async fn constructor_rejects_wildcard() {
        let wild = UdpSocket::bind(SocketAddrV4::new(Ipv4Addr::UNSPECIFIED, 0))
            .await
            .expect("wildcard bind");
        assert!(GuardedUdp::new(wild).is_err());
        let good = bind_loopback().await;
        assert!(GuardedUdp::new(good).is_ok());
    }

    #[tokio::test]
    async fn wrong_destination_sends_nothing() {
        let guard = GuardedUdp::new(bind_loopback().await).expect("guard");
        let peer = bind_loopback().await;
        let decoy = bind_loopback().await;
        let peer_addr = sock_v4(&peer);
        let decoy_addr = sock_v4(&decoy);
        guard.authorize_peer(peer_addr).expect("authorize");

        // Wrong port on the right IP: rejected, decoy observes zero datagrams.
        let err = guard
            .send_to(b"nope", SocketAddr::V4(decoy_addr))
            .await
            .expect_err("unauthorized port must fail");
        assert!(matches!(err, UtilError::Io(_)));
        let mut buf = [0u8; 64];
        assert!(
            timeout(Duration::from_millis(200), decoy.recv_from(&mut buf))
                .await
                .is_err(),
            "wrong-destination send emitted a datagram"
        );

        // Wrong IP entirely: rejected before any syscall.
        let elsewhere = SocketAddrV4::new(Ipv4Addr::new(127, 0, 0, 2), decoy_addr.port());
        assert!(guard
            .send_to(b"nope", SocketAddr::V4(elsewhere))
            .await
            .is_err());
        // IPv6 target: rejected without syscall.
        assert!(guard
            .send_to(b"nope", "[::1]:12345".parse().unwrap())
            .await
            .is_err());

        // Positive control: authorized destination flows.
        let n = guard
            .send_to(b"ping", SocketAddr::V4(peer_addr))
            .await
            .expect("authorized send");
        assert_eq!(n, 4);
        let (n, from) = timeout(Duration::from_secs(2), peer.recv_from(&mut buf))
            .await
            .expect("peer recv")
            .expect("peer recv ok");
        assert_eq!(&buf[..n], b"ping");
        assert_eq!(from, guard.local_addr().expect("local"));
    }

    #[tokio::test]
    async fn unauthorized_ingress_filtered_then_allowed() {
        let guard = GuardedUdp::new(bind_loopback().await).expect("guard");
        let peer = bind_loopback().await;
        let intruder = bind_loopback().await;
        let guard_addr = match guard.local_addr().expect("local") {
            SocketAddr::V4(v4) => v4,
            SocketAddr::V6(_) => panic!("expected v4"),
        };

        // Phase 1: nothing authorized yet — intruder packet is dropped, never
        // returned (recv times out instead of delivering it).
        intruder
            .send_to(b"intrude", SocketAddr::V4(guard_addr))
            .await
            .expect("intruder send");
        let mut buf = [0u8; 64];
        assert!(
            timeout(Duration::from_millis(200), guard.recv_from(&mut buf))
                .await
                .is_err(),
            "unauthorized ingress must be filtered"
        );

        // Phase 2: authorize the peer; its packet is delivered…
        let peer_addr = sock_v4(&peer);
        guard.authorize_peer(peer_addr).expect("authorize");
        intruder
            .send_to(b"intrude-again", SocketAddr::V4(guard_addr))
            .await
            .expect("intruder send 2");
        peer.send_to(b"hello", SocketAddr::V4(guard_addr))
            .await
            .expect("peer send");
        let (n, from) = timeout(Duration::from_secs(2), guard.recv_from(&mut buf))
            .await
            .expect("recv")
            .expect("recv ok");
        assert_eq!(&buf[..n], b"hello");
        assert_eq!(from, SocketAddr::V4(peer_addr));

        // …and the intruder's second packet is still being dropped, not queued.
        assert!(
            timeout(Duration::from_millis(200), guard.recv_from(&mut buf))
                .await
                .is_err(),
            "intruder packet must not be queued behind"
        );
    }

    #[tokio::test]
    async fn peer_and_port_validation() {
        let guard = GuardedUdp::new(bind_loopback().await).expect("guard");
        // Port 0, wildcard, multicast, broadcast, reserved, off-test loopback.
        for bad in [
            SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0),
            SocketAddrV4::new(Ipv4Addr::UNSPECIFIED, 1234),
            SocketAddrV4::new(Ipv4Addr::new(224, 0, 0, 1), 1234),
            SocketAddrV4::new(Ipv4Addr::BROADCAST, 1234),
            SocketAddrV4::new(Ipv4Addr::new(240, 0, 0, 1), 1234),
            SocketAddrV4::new(Ipv4Addr::new(127, 0, 0, 2), 1234),
        ] {
            assert!(guard.authorize_peer(bad).is_err(), "must reject {bad}");
        }
        assert_eq!(guard.authorized_port_count(), 0);

        // First bind fixes the IP; a different IP is rejected afterwards.
        guard
            .authorize_peer(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 5000))
            .expect("first authorize");
        assert_eq!(guard.expected_ip(), Some(Ipv4Addr::LOCALHOST));
        assert!(
            guard
                .authorize_peer(SocketAddrV4::new(Ipv4Addr::new(10, 0, 0, 2), 5000))
                .is_err(),
            "IP bound exactly once"
        );
        // Same IP, further ports up to the bound…
        for port in 5001..=(5000 + MAX_AUTHORIZED_PORTS as u16 - 1) {
            guard
                .authorize_peer(SocketAddrV4::new(Ipv4Addr::LOCALHOST, port))
                .expect("port authorize");
        }
        assert_eq!(guard.authorized_port_count(), MAX_AUTHORIZED_PORTS);
        // …the 65th distinct port is refused and changes nothing.
        assert!(
            guard
                .authorize_peer(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 60000))
                .is_err(),
            "64-port bound"
        );
        assert_eq!(guard.authorized_port_count(), MAX_AUTHORIZED_PORTS);
        // Re-authorizing a known port stays idempotent Ok.
        guard
            .authorize_peer(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 5000))
            .expect("idempotent re-authorize");
    }

    #[tokio::test]
    async fn close_unblocks_recv_and_blocks_send() {
        let guard = GuardedUdp::new(bind_loopback().await).expect("guard");
        let peer = bind_loopback().await;
        let peer_addr = sock_v4(&peer);
        guard.authorize_peer(peer_addr).expect("authorize");

        // Pending recv unblocks on close with a closed error.
        let guard = std::sync::Arc::new(guard);
        let g2 = guard.clone();
        let reader = tokio::spawn(async move {
            let mut buf = [0u8; 64];
            g2.recv_from(&mut buf).await
        });
        tokio::task::yield_now().await;
        guard.close().await.expect("close");
        let res = timeout(Duration::from_secs(2), reader)
            .await
            .expect("reader joined")
            .expect("reader task ok");
        assert!(
            matches!(res, Err(UtilError::ErrUseClosedNetworkConn)),
            "pending recv must unblock closed, got {res:?}"
        );

        // Further sends, authorizations, and reads all fail closed.
        assert!(guard
            .send_to(b"x", SocketAddr::V4(peer_addr))
            .await
            .is_err());
        assert!(guard
            .authorize_peer(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 9999))
            .is_err());
        let mut buf = [0u8; 64];
        assert!(guard.recv_from(&mut buf).await.is_err());
        assert!(guard.is_closed());
        // Idempotent.
        guard.close().await.expect("second close ok");
    }

    #[tokio::test]
    async fn close_before_first_reader_returns_immediately() {
        let guard = GuardedUdp::new(bind_loopback().await).expect("guard");
        guard.bind_peer_ip(Ipv4Addr::LOCALHOST).expect("bind");
        guard.close().await.expect("close");
        let mut buf = [0u8; 64];
        // No packet is ever sent and no reader was pending: the closed flag
        // short-circuits the read without blocking.
        let res = timeout(Duration::from_secs(2), guard.recv_from(&mut buf))
            .await
            .expect("must not hang");
        assert!(
            matches!(res, Err(UtilError::ErrUseClosedNetworkConn)),
            "closed read must fail closed, got {res:?}"
        );
    }

    #[tokio::test]
    async fn callback_receiver_selective_drop_and_guard_filter() {
        // Fake platform receiver: reads via a raw nonblocking std clone of
        // the same socket — never nests Tokio socket ops inside `try_io`.
        // Consumes (drops) the intruder's datagrams, delivers the rest.
        let std_sock =
            std::net::UdpSocket::bind(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0)).unwrap();
        let raw = std_sock.try_clone().unwrap();
        raw.set_nonblocking(true).unwrap();
        let intruder = bind_loopback().await;
        let intruder_port = sock_v4(&intruder).port();
        let peer = bind_loopback().await;
        let peer_addr = sock_v4(&peer);
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let calls_cb = Arc::clone(&calls);
        let cb: NativeReceiver = Box::new(move |_sock, buf| {
            calls_cb.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            match raw.recv_from(buf) {
                Ok((_, SocketAddr::V4(from))) if from.port() == intruder_port => {
                    Ok(None) // consumed drop
                }
                Ok((n, addr)) => Ok(Some((n, addr))),
                Err(e) => Err(e),
            }
        });
        let guard = GuardedUdp::from_std_with_receiver(std_sock, Some(cb)).expect("guard");
        guard.bind_peer_ip(Ipv4Addr::LOCALHOST).expect("bind");
        guard.authorize_port_for(peer_addr).expect("auth peer");
        let guard_addr = guard.local_ipv4().expect("addr");
        let stranger = bind_loopback().await;
        // Arrival order: intruder (fake drops) → stranger (fake delivers,
        // guard rejects: port never authorized) → peer (delivered).
        intruder
            .send_to(b"bad", SocketAddr::V4(guard_addr))
            .await
            .unwrap();
        stranger
            .send_to(b"strange", SocketAddr::V4(guard_addr))
            .await
            .unwrap();
        peer.send_to(b"good", SocketAddr::V4(guard_addr))
            .await
            .unwrap();
        let mut buf = [0u8; 64];
        let (n, from) = timeout(Duration::from_secs(2), guard.recv_from(&mut buf))
            .await
            .expect("no hang")
            .expect("recv ok");
        assert_eq!(&buf[..n], b"good");
        assert_eq!(from, SocketAddr::V4(peer_addr));
        assert!(
            calls.load(std::sync::atomic::Ordering::SeqCst) >= 3,
            "drop + guard-reject + deliver all observed"
        );
        assert_eq!(guard.authorized_port_count(), 1);
    }

    #[tokio::test]
    async fn callback_receiver_readiness_and_cancel() {
        // Preproduce Ok(None) twice (drops with nothing consumed), then read
        // for real: readiness is retained, the worker yields, delivery still
        // lands — deterministically, no hang.
        let std_sock =
            std::net::UdpSocket::bind(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0)).unwrap();
        let raw = std_sock.try_clone().unwrap();
        raw.set_nonblocking(true).unwrap();
        let peer = bind_loopback().await;
        let peer_addr = sock_v4(&peer);
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let calls_cb = Arc::clone(&calls);
        let cb: NativeReceiver = Box::new(move |_sock, buf| {
            let n = calls_cb.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1;
            if n <= 2 {
                return Ok(None);
            }
            match raw.recv_from(buf) {
                Ok((n, addr)) => Ok(Some((n, addr))),
                Err(e) => Err(e),
            }
        });
        let guard = GuardedUdp::from_std_with_receiver(std_sock, Some(cb)).expect("guard");
        guard.bind_peer_ip(Ipv4Addr::LOCALHOST).expect("bind");
        guard.authorize_port_for(peer_addr).expect("auth peer");
        peer.send_to(b"ping", SocketAddr::V4(guard.local_ipv4().expect("addr")))
            .await
            .unwrap();
        let mut buf = [0u8; 64];
        let (n, _) = timeout(Duration::from_secs(2), guard.recv_from(&mut buf))
            .await
            .expect("no hang")
            .expect("recv ok");
        assert_eq!(&buf[..n], b"ping");
        assert!(
            calls.load(std::sync::atomic::Ordering::SeqCst) >= 3,
            "preproduced drops then delivery"
        );
        // Cancellation with a callback present: a pending read unblocks on
        // close even though readiness never fires again.
        let guard = Arc::new(guard);
        let g2 = Arc::clone(&guard);
        let reader = tokio::spawn(async move {
            let mut buf = [0u8; 64];
            g2.recv_from(&mut buf).await
        });
        tokio::task::yield_now().await;
        guard.close().await.expect("close");
        let res = timeout(Duration::from_secs(2), reader)
            .await
            .expect("join")
            .expect("task");
        assert!(
            matches!(res, Err(UtilError::ErrUseClosedNetworkConn)),
            "pending callback read must unblock closed, got {res:?}"
        );
    }

    #[tokio::test]
    async fn connected_mode_unsupported() {
        let guard = GuardedUdp::new(bind_loopback().await).expect("guard");
        let target = SocketAddrV4::new(Ipv4Addr::LOCALHOST, 9);
        assert!(
            matches!(
                guard.connect(SocketAddr::V4(target)).await,
                Err(UtilError::Io(_))
            ),
            "no Connect without guard"
        );
        let mut buf = [0u8; 64];
        assert!(guard.recv(&mut buf).await.is_err());
        assert!(guard.send(b"x").await.is_err());
    }

    #[tokio::test]
    async fn local_and_remote_addr() {
        let sock = bind_loopback().await;
        let local = sock_v4(&sock);
        let guard = GuardedUdp::new(sock).expect("guard");
        assert_eq!(guard.local_addr().expect("local"), SocketAddr::V4(local));
        assert_eq!(guard.remote_addr(), None);
        // remote_addr reports the bound IP once authorized (port 0: the
        // guard authorizes ports, not one connection — see docs).
        guard
            .authorize_peer(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 4000))
            .expect("authorize");
        assert_eq!(
            guard.remote_addr(),
            Some(SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0)))
        );
    }

    #[tokio::test]
    async fn bind_peer_ip_is_onetime_same_ip_idempotent() {
        let guard = GuardedUdp::new(bind_loopback().await).expect("guard");
        assert_eq!(guard.expected_ip(), None);
        // First bind fixes the IP and authorizes no ports.
        guard.bind_peer_ip(Ipv4Addr::LOCALHOST).expect("first bind");
        assert_eq!(guard.expected_ip(), Some(Ipv4Addr::LOCALHOST));
        assert_eq!(guard.authorized_port_count(), 0);
        // Same-IP repeats are idempotent.
        guard.bind_peer_ip(Ipv4Addr::LOCALHOST).expect("idempotent");
        assert_eq!(guard.authorized_port_count(), 0);
        // A different IP — or a reused bind for another peer — fails.
        assert!(guard.bind_peer_ip(Ipv4Addr::new(10, 0, 0, 2)).is_err());
        assert_eq!(guard.expected_ip(), Some(Ipv4Addr::LOCALHOST));
        // Non-unicast binds fail without touching state.
        for bad in [
            Ipv4Addr::UNSPECIFIED,
            Ipv4Addr::new(224, 0, 0, 1),
            Ipv4Addr::BROADCAST,
            Ipv4Addr::new(240, 0, 0, 1),
            Ipv4Addr::new(127, 0, 0, 2),
        ] {
            assert!(guard.bind_peer_ip(bad).is_err(), "must reject {bad}");
        }
        assert_eq!(guard.expected_ip(), Some(Ipv4Addr::LOCALHOST));
    }

    #[tokio::test]
    async fn authorize_port_for_needs_bound_ip_and_exact_match() {
        let guard = GuardedUdp::new(bind_loopback().await).expect("guard");
        let port = sock_v4(&bind_loopback().await).port();
        // No peer bound yet: even a well-formed tuple fails, no state change.
        assert!(guard
            .authorize_port_for(SocketAddrV4::new(Ipv4Addr::LOCALHOST, port))
            .is_err());
        assert_eq!(guard.authorized_port_count(), 0);
        guard.bind_peer_ip(Ipv4Addr::LOCALHOST).expect("bind");
        // Port 0 never authorizes.
        assert!(guard
            .authorize_port_for(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0))
            .is_err());
        // The candidate cannot choose the peer IP.
        assert!(guard
            .authorize_port_for(SocketAddrV4::new(Ipv4Addr::new(10, 0, 0, 2), port))
            .is_err());
        assert_eq!(guard.authorized_port_count(), 0);
        // Exact match authorizes exactly that port.
        guard
            .authorize_port_for(SocketAddrV4::new(Ipv4Addr::LOCALHOST, port))
            .expect("authorize");
        assert_eq!(guard.authorized_port_count(), 1);
    }

    #[tokio::test]
    async fn claim_for_mux_rejects_second_attach() {
        let guard = GuardedUdp::new(bind_loopback().await).expect("guard");
        guard.claim_for_mux().expect("first claim wins");
        assert!(guard.claim_for_mux().is_err(), "clone attach rejected");
        // Non-reset: closing does not release the claim.
        guard.close().await.expect("close");
        assert!(guard.claim_for_mux().is_err(), "claim stays spent");
    }
}
