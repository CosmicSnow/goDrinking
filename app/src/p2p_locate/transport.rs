//! Tokio transport proof for the private discovery contract.
//!
//! This file is compiled only by unit tests while `p2p_locate` itself is
//! test-only. It is reusable as a bounded transport design, not a production
//! LAN/VPN discovery service. Each query names one unicast candidate and
//! service port. The responder has a shared global reply allowance, fixed
//! datagram/work/time limits, and no peer table.

use super::{
    decode_reply, encode_query, encode_reply, DiscoveredEndpoint, Query, Reply, PACKET_LEN,
    SERVICE_PORT,
};
use crate::private_net::{check_peer_on_link, IngressVerifier, PrivateRoute};
use std::io;
use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4, UdpSocket};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tokio::net::UdpSocket as TokioUdpSocket;
use tokio::sync::watch;
use tokio::time::Instant;

const MAX_QUERY_DATAGRAMS: usize = 16;
const MAX_RESPONDER_DATAGRAMS: usize = 64;
const MAX_GLOBAL_REPLIES: usize = 32;
const QUERY_DEADLINE: Duration = Duration::from_millis(750);
const RESPONDER_LIFETIME: Duration = Duration::from_secs(2);
const MAX_PACKET_BUFFER: usize = PACKET_LEN + 1;

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
struct ResponderStats {
    datagrams: usize,
    invalid: usize,
    replies: usize,
}

/// Fixed-size allowance that may be shared by responder tasks. It stores no
/// per-source state, and atomic decrement prevents concurrent overspending.
#[derive(Debug)]
struct ReplyAllowance {
    remaining: AtomicUsize,
}

impl ReplyAllowance {
    fn new(limit: usize) -> io::Result<Arc<Self>> {
        if limit == 0 || limit > MAX_GLOBAL_REPLIES {
            return Err(invalid_input());
        }
        Ok(Arc::new(Self {
            remaining: AtomicUsize::new(limit),
        }))
    }

    fn take(&self) -> bool {
        self.remaining
            .fetch_update(Ordering::AcqRel, Ordering::Acquire, |n| n.checked_sub(1))
            .is_ok()
    }

    fn remaining(&self) -> usize {
        self.remaining.load(Ordering::Acquire)
    }
}

/// Receive wrapper that retains the optional Windows packet-info ingress
/// verifier returned by `GuardedUdp::into_parts`. The raw socket is never used
/// for receive when that verifier exists.
struct RoutedUdp {
    socket: TokioUdpSocket,
    verifier: Option<IngressVerifier>,
}

impl RoutedUdp {
    fn bind(route: &PrivateRoute, port: u16) -> io::Result<Self> {
        let (socket, verifier) = route.bind_discovery_socket(port)?.into_parts();
        Self::from_parts(socket, verifier)
    }

    fn from_parts(socket: UdpSocket, verifier: Option<IngressVerifier>) -> io::Result<Self> {
        socket.set_nonblocking(true)?;
        Ok(Self {
            socket: TokioUdpSocket::from_std(socket)?,
            verifier,
        })
    }

    async fn recv_from(&self, buffer: &mut [u8]) -> io::Result<Option<(usize, SocketAddr)>> {
        let Some(verifier) = self.verifier.as_ref() else {
            return self.socket.recv_from(buffer).await.map(Some);
        };
        loop {
            self.socket.ready(tokio::io::Interest::READABLE).await?;
            match self.socket.try_io(tokio::io::Interest::READABLE, || {
                verifier(&self.socket, buffer)
            }) {
                Ok(Some((n, from))) if n <= buffer.len() => return Ok(Some((n, from))),
                Ok(Some(_)) => return Err(invalid_data()),
                Ok(None) => continue,
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => continue,
                Err(_) => return Err(invalid_data()),
            }
        }
    }

    async fn send_to(&self, packet: &[u8], destination: SocketAddrV4) -> io::Result<usize> {
        self.socket.send_to(packet, destination).await
    }

    fn local_v4(&self) -> io::Result<SocketAddrV4> {
        match self.socket.local_addr()? {
            SocketAddr::V4(addr) => Ok(addr),
            SocketAddr::V6(_) => Err(invalid_data()),
        }
    }
}

/// Send one query to exactly one configured unicast candidate. Replies are
/// accepted only from that source IP and service port and only with the
/// caller's nonce. Invalid datagrams are bounded by count and deadline.
async fn query_one(
    route: &PrivateRoute,
    candidate: SocketAddrV4,
    query: &Query,
    cancel: &mut watch::Receiver<bool>,
) -> io::Result<Option<DiscoveredEndpoint>> {
    check_candidate_route(route, candidate)?;
    let packet = encode_query(query).map_err(|_| invalid_input())?;
    let socket = RoutedUdp::bind(route, 0)?;
    socket.send_to(&packet, candidate).await?;

    let deadline = Instant::now() + QUERY_DEADLINE;
    let mut datagrams = 0;
    let mut buffer = [0u8; MAX_PACKET_BUFFER];
    loop {
        if *cancel.borrow() {
            return Err(cancelled());
        }
        if datagrams >= MAX_QUERY_DATAGRAMS {
            return Ok(None);
        }
        let receive = tokio::time::timeout_at(deadline, async {
            tokio::select! {
                changed = cancel.changed() => {
                    let _ = changed;
                    Err(cancelled())
                }
                result = socket.recv_from(&mut buffer) => result,
            }
        })
        .await;
        let Some((len, source)) = (match receive {
            Err(_) => return Ok(None),
            Ok(Err(error)) => return Err(error),
            Ok(Ok(packet)) => packet,
        }) else {
            continue;
        };
        datagrams += 1;
        if source != SocketAddr::V4(candidate) {
            continue;
        }
        let Ok(endpoint) = decode_reply(&buffer[..len], query.nonce, *candidate.ip()) else {
            continue;
        };
        let current = PrivateRoute::for_local(route.local_ip())?;
        if !route.same_interface(&current)
            || check_peer_on_link(route.local_ip(), *candidate.ip()).is_err()
        {
            return Err(route_changed());
        }
        return Ok(Some(endpoint));
    }
}

/// Starts one bounded responder on a selected local route and exact port.
/// `bind_port=0` is intended for loopback tests; callers for any future
/// explicit opt-in use [`SERVICE_PORT`]. `expected_peer` is one configured
/// unicast IPv4, not a discovered range. Repliers should share one
/// `ReplyAllowance` across their service lifetime.
async fn serve_bounded(
    route: PrivateRoute,
    bind_port: u16,
    expected_peer: Ipv4Addr,
    room_label: String,
    wss_port: u16,
    allowance: Arc<ReplyAllowance>,
    mut cancel: watch::Receiver<bool>,
    ready: Option<tokio::sync::oneshot::Sender<SocketAddrV4>>,
) -> io::Result<(SocketAddrV4, ResponderStats)> {
    let current = PrivateRoute::for_local(route.local_ip())?;
    if !route.same_interface(&current)
        || check_peer_on_link(route.local_ip(), expected_peer).is_err()
        || expected_peer.is_unspecified()
        || expected_peer.is_multicast()
        || expected_peer == Ipv4Addr::BROADCAST
    {
        return Err(route_changed());
    }
    super::validate_room_label(&room_label).map_err(|_| invalid_input())?;
    if wss_port == 0 {
        return Err(invalid_input());
    }
    let socket = RoutedUdp::bind(&route, bind_port)?;
    let local = socket.local_v4()?;
    if let Some(ready) = ready {
        let _ = ready.send(local);
    }
    let deadline = Instant::now() + RESPONDER_LIFETIME;
    let mut stats = ResponderStats::default();
    let mut buffer = [0u8; MAX_PACKET_BUFFER];
    while stats.datagrams < MAX_RESPONDER_DATAGRAMS && stats.replies < MAX_GLOBAL_REPLIES {
        if *cancel.borrow() {
            break;
        }
        let received = tokio::time::timeout_at(deadline, async {
            tokio::select! {
                changed = cancel.changed() => {
                    let _ = changed;
                    None
                }
                result = socket.recv_from(&mut buffer) => Some(result),
            }
        })
        .await;
        let packet = match received {
            Err(_) | Ok(None) => break,
            Ok(Some(Err(error))) => return Err(error),
            Ok(Some(Ok(None))) => continue,
            Ok(Some(Ok(Some(packet)))) => packet,
        };
        stats.datagrams += 1;
        let (len, source) = packet;
        let SocketAddr::V4(source) = source else {
            stats.invalid += 1;
            continue;
        };
        // Exact configured peer and current route are checked for every
        // request. There is no per-source map and no dynamic route fallback.
        let current = PrivateRoute::for_local(route.local_ip())?;
        let peer_route = PrivateRoute::for_remote(*source.ip())?;
        if *source.ip() != expected_peer
            || source.port() == 0
            || !route.same_interface(&current)
            || !route.same_interface(&peer_route)
            || check_peer_on_link(route.local_ip(), *source.ip()).is_err()
        {
            stats.invalid += 1;
            continue;
        }
        let Ok(query) = super::decode_query(&buffer[..len]) else {
            stats.invalid += 1;
            continue;
        };
        let reply = Reply {
            nonce: query.nonce,
            room_label: room_label.clone(),
            wss_port,
        };
        let Ok(reply_packet) = encode_reply(&query, &reply) else {
            stats.invalid += 1;
            continue;
        };
        if reply_packet.len() > len || !allowance.take() {
            stats.invalid += 1;
            continue;
        }
        let sent = socket.send_to(&reply_packet, source).await?;
        if sent != reply_packet.len() {
            return Err(io::Error::new(
                io::ErrorKind::WriteZero,
                "short discovery reply",
            ));
        }
        stats.replies += 1;
    }
    Ok((local, stats))
}

fn check_candidate_route(route: &PrivateRoute, candidate: SocketAddrV4) -> io::Result<()> {
    if candidate.port() == 0
        || candidate.ip().is_unspecified()
        || candidate.ip().is_multicast()
        || *candidate.ip() == Ipv4Addr::BROADCAST
    {
        return Err(invalid_input());
    }
    let current = PrivateRoute::for_local(route.local_ip())?;
    let peer_route = PrivateRoute::for_remote(*candidate.ip())?;
    if !route.same_interface(&current)
        || !route.same_interface(&peer_route)
        || check_peer_on_link(route.local_ip(), *candidate.ip()).is_err()
    {
        return Err(route_changed());
    }
    Ok(())
}

fn invalid_input() -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidInput,
        "invalid private discovery request",
    )
}

fn invalid_data() -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        "invalid private discovery datagram",
    )
}

fn route_changed() -> io::Error {
    io::Error::new(
        io::ErrorKind::PermissionDenied,
        "private discovery route changed",
    )
}

fn cancelled() -> io::Error {
    io::Error::new(io::ErrorKind::Interrupted, "private discovery cancelled")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::SocketAddr;

    const NONCE: [u8; 8] = *b"tokio001";
    const LABEL: &str = "Local Room";

    #[tokio::test]
    async fn bounded_local_query_ignores_invalid_and_returns_one_correlated_peer() {
        let route = PrivateRoute::for_local(Ipv4Addr::LOCALHOST).unwrap();
        let allowance = ReplyAllowance::new(1).unwrap();
        let (stop_tx, stop_rx) = watch::channel(false);
        let responder_route = route.clone();
        let responder_allowance = Arc::clone(&allowance);
        let (ready_tx, ready_rx) = tokio::sync::oneshot::channel();
        let responder = tokio::spawn(async move {
            serve_bounded(
                responder_route,
                0,
                Ipv4Addr::LOCALHOST,
                LABEL.to_owned(),
                SERVICE_PORT - 1,
                responder_allowance,
                stop_rx,
                Some(ready_tx),
            )
            .await
        });
        let responder_addr = ready_rx.await.unwrap();
        let candidate = responder_addr;

        // Invalid request does not reply or consume the global allowance.
        let invalid_sender = RoutedUdp::bind(&route, 0).unwrap();
        let mut invalid = encode_query(&Query::new(NONCE, Some(LABEL)).unwrap()).unwrap();
        invalid[0] ^= 0xff;
        invalid_sender.send_to(&invalid, candidate).await.unwrap();
        let mut sink = [0u8; MAX_PACKET_BUFFER];
        assert!(
            tokio::time::timeout(
                Duration::from_millis(80),
                invalid_sender.recv_from(&mut sink)
            )
            .await
            .is_err(),
            "malformed query must not receive a reply"
        );
        assert_eq!(
            allowance.remaining(),
            1,
            "invalid query spends no reply budget"
        );

        let (cancel_tx, mut cancel_rx) = watch::channel(false);
        let query = Query::new(NONCE, Some(LABEL)).unwrap();
        let endpoint = query_one(&route, candidate, &query, &mut cancel_rx)
            .await
            .expect("bounded query")
            .expect("expected one matched reply");
        assert_eq!(endpoint.host, Ipv4Addr::LOCALHOST);
        assert_eq!(endpoint.room_label, LABEL);
        assert_eq!(endpoint.wss_port, SERVICE_PORT - 1);
        assert_eq!(allowance.remaining(), 0);

        let _ = stop_tx.send(true);
        let (_, stats) = responder.await.unwrap().unwrap();
        assert_eq!(stats.replies, 1);
        assert_eq!(stats.invalid, 1);
        assert_eq!(stats.datagrams, 2);
        assert!(stats.datagrams <= MAX_RESPONDER_DATAGRAMS);
        assert!(stats.invalid <= stats.datagrams);
        let _ = cancel_tx.send(true);
    }

    #[tokio::test]
    async fn cancellation_ends_idle_responder_without_network_fallback() {
        let route = PrivateRoute::for_local(Ipv4Addr::LOCALHOST).unwrap();
        let allowance = ReplyAllowance::new(1).unwrap();
        let (stop_tx, stop_rx) = watch::channel(false);
        let task = tokio::spawn(serve_bounded(
            route,
            0,
            Ipv4Addr::LOCALHOST,
            LABEL.to_owned(),
            SERVICE_PORT - 1,
            allowance,
            stop_rx,
            None,
        ));
        stop_tx.send(true).unwrap();
        let (_, stats) = tokio::time::timeout(Duration::from_millis(200), task)
            .await
            .expect("stop bounded")
            .unwrap()
            .unwrap();
        assert_eq!(stats, ResponderStats::default());
    }

    #[tokio::test]
    async fn query_cancellation_is_bounded_and_rejects_wrong_source_or_service_port() {
        let route = PrivateRoute::for_local(Ipv4Addr::LOCALHOST).unwrap();
        let service = RoutedUdp::bind(&route, 0).unwrap();
        let rogue = RoutedUdp::bind(&route, 0).unwrap();
        let candidate = service.local_v4().unwrap();
        let query = Query::new(NONCE, None).unwrap();
        let (sent_tx, sent_rx) = tokio::sync::oneshot::channel();
        let service_task = tokio::spawn(async move {
            let mut buffer = [0u8; MAX_PACKET_BUFFER];
            let (len, source) = service.recv_from(&mut buffer).await.unwrap().unwrap();
            let request = super::super::decode_query(&buffer[..len]).unwrap();
            let destination = match source {
                SocketAddr::V4(address) => address,
                SocketAddr::V6(_) => panic!("query source was not IPv4"),
            };
            let matching_nonce = Reply {
                nonce: request.nonce,
                room_label: LABEL.to_owned(),
                wss_port: SERVICE_PORT - 1,
            };
            let mut wrong_nonce_packet =
                encode_reply(&request, &matching_nonce).expect("well-formed reply packet");
            wrong_nonce_packet[6..14].copy_from_slice(b"wrong001");
            service
                .send_to(&wrong_nonce_packet, destination)
                .await
                .unwrap();
            let wrong_source_packet =
                encode_reply(&request, &matching_nonce).expect("matching nonce packet");
            rogue
                .send_to(&wrong_source_packet, destination)
                .await
                .unwrap();
            let _ = sent_tx.send(());
        });
        let (cancel_tx, mut cancel_rx) = watch::channel(false);
        let query_route = route.clone();
        let query_task = tokio::spawn(async move {
            query_one(&query_route, candidate, &query, &mut cancel_rx).await
        });
        sent_rx.await.unwrap();
        let _ = cancel_tx.send(true);
        let result = query_task.await.unwrap();
        service_task.await.unwrap();
        assert_eq!(result.unwrap_err().kind(), io::ErrorKind::Interrupted);
    }

    #[test]
    fn reply_allowance_is_bounded_and_global_without_source_state() {
        assert!(ReplyAllowance::new(0).is_err());
        assert!(ReplyAllowance::new(MAX_GLOBAL_REPLIES + 1).is_err());
        let allowance = ReplyAllowance::new(2).unwrap();
        assert!(allowance.take());
        assert!(allowance.take());
        assert!(!allowance.take());
        assert_eq!(allowance.remaining(), 0);
    }
}
