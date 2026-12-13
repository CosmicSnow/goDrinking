//! P2P room discovery over the LAN (ZeroTier included).
//!
//! The host announces its room with a UDP broadcast every [`BEACON_INTERVAL`]
//! on [`BEACON_PORT`]; guests listen on the same port and keep a pruned peer
//! cache ([`PeerCache`], entries expire after [`PEER_TTL`]).
//!
//! Guarantees, stated honestly:
//! - ZeroTier gives us L3 unicast only. Broadcast delivery across a ZT
//!   network is best-effort (it depends on the network's broadcast/multicast
//!   settings), so **manual `IP:porta` entry is the guaranteed path** and
//!   discovery is opportunistic.
//! - mDNS is NOT implemented: `mdns-sd` would add a responder + Continuous
//!   queries for a marginal gain over the UDP beacon on the same L2. If
//!   broadcast proves insufficient on some network, mDNS (`_golive._tcp`)
//!   is the documented next step — the beacon payload already carries
//!   everything a TXT record would (`room`, `port`).
//!
//! Beacon wire (JSON/UTF-8, one datagram):
//! `{"v":1,"room":"<name>","port":18790}`. The sender IP is the host
//! address; no names, passwords, or tokens ever go out.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// UDP port for beacons (announce + listen). Distinct from the signaling
/// port so discovery never collides with a room server.
pub const BEACON_PORT: u16 = 18791;
/// Announce cadence while hosting.
pub const BEACON_INTERVAL: Duration = Duration::from_secs(2);
/// Peer entries older than this are pruned on read (matches the frontend's
/// 10 s visual staleness in `views.tsx` `isPeerStale`).
pub const PEER_TTL: Duration = Duration::from_secs(10);
/// Beacon datagrams larger than this are ignored (defense: one small JSON).
pub const MAX_BEACON_BYTES: usize = 1024;

/// Beacon payload. `v` pins the schema; unknown versions and unknown keys
/// are ignored.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Beacon {
    pub v: u32,
    pub room: String,
    pub port: u16,
}

impl Beacon {
    pub fn new(room: &str, port: u16) -> Self {
        Self {
            v: 1,
            room: room.to_owned(),
            port,
        }
    }

    /// Encodes one beacon datagram. `None` when the room/port is invalid
    /// (never emits a malformed beacon).
    pub fn encode(&self) -> Option<Vec<u8>> {
        if self.v != 1 || self.port == 0 {
            return None;
        }
        let room = self.room.trim();
        if room.is_empty() || room.len() > 64 {
            return None;
        }
        serde_json::to_vec(&Beacon {
            v: 1,
            room: room.to_owned(),
            port: self.port,
        })
        .ok()
    }

    /// Decodes + validates one received datagram. `None` for anything
    /// malformed, unknown-version, or out of range — never panics, never
    /// allocates beyond the small bound.
    pub fn decode(bytes: &[u8]) -> Option<Self> {
        if bytes.is_empty() || bytes.len() > MAX_BEACON_BYTES {
            return None;
        }
        let beacon: Beacon = serde_json::from_slice(bytes).ok()?;
        if beacon.v != 1 || beacon.port == 0 {
            return None;
        }
        let room = beacon.room.trim();
        if room.is_empty() || room.len() > 64 {
            return None;
        }
        Some(Beacon {
            v: 1,
            room: room.to_owned(),
            port: beacon.port,
        })
    }
}

/// One discovered room. Serializes with BOTH `last_seen_ms` (Rust-side
/// contract) and `seenAt` (the `api.ts` `P2pPeer` field the visual staleness
/// reads) carrying the same value.
#[derive(Clone, Debug, serde::Serialize)]
pub struct DiscoveredPeer {
    pub room: String,
    pub host: String,
    pub port: u16,
    pub addrs: Vec<String>,
    pub last_seen_ms: u64,
    #[serde(rename = "seenAt")]
    pub seen_at: u64,
}

impl DiscoveredPeer {
    fn from_beacon(beacon: &Beacon, host: &str, now_ms: u64) -> Self {
        Self {
            room: beacon.room.clone(),
            host: host.to_owned(),
            port: beacon.port,
            // The beacon carries no NIC list; the sender address IS the
            // reachable host (unicast-guaranteed even where broadcast
            // itself only arrived best-effort).
            addrs: vec![host.to_owned()],
            last_seen_ms: now_ms,
            seen_at: now_ms,
        }
    }
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// Discovered-room cache: insert on beacon, prune on read. Keyed by
/// `room@host:port` so two hosts announcing the same room name stay
/// distinct entries.
#[derive(Clone, Default, Debug)]
pub struct PeerCache {
    entries: HashMap<String, DiscoveredPeer>,
}

impl PeerCache {
    pub fn key(room: &str, host: &str, port: u16) -> String {
        format!("{room}@{host}:{port}")
    }

    /// Records one beacon (`now_ms` injectable for tests).
    pub fn insert_beacon_at(&mut self, beacon: &Beacon, host: &str, now_ms: u64) {
        let host = host.trim();
        if host.is_empty() {
            return;
        }
        let key = Self::key(&beacon.room, host, beacon.port);
        self.entries
            .insert(key, DiscoveredPeer::from_beacon(beacon, host, now_ms));
    }

    /// Records one beacon with the wall clock.
    pub fn insert_beacon(&mut self, beacon: &Beacon, host: &str) {
        self.insert_beacon_at(beacon, host, now_ms());
    }

    /// Drops entries older than `ttl_ms` (`now_ms` injectable for tests).
    pub fn prune_at(&mut self, now_ms: u64, ttl_ms: u64) {
        self.entries
            .retain(|_, peer| now_ms.saturating_sub(peer.last_seen_ms) <= ttl_ms);
    }

    /// Pruned snapshot, oldest-first, for `p2p_list_peers`.
    pub fn list_at(&mut self, now_ms: u64, ttl_ms: u64) -> Vec<DiscoveredPeer> {
        self.prune_at(now_ms, ttl_ms);
        let mut peers: Vec<DiscoveredPeer> = self.entries.values().cloned().collect();
        peers.sort_by(|a, b| {
            a.last_seen_ms
                .cmp(&b.last_seen_ms)
                .then(a.room.cmp(&b.room))
                .then(a.host.cmp(&b.host))
        });
        peers
    }

    /// Pruned snapshot with the wall clock + [`PEER_TTL`].
    pub fn list(&mut self) -> Vec<DiscoveredPeer> {
        let ttl_ms = PEER_TTL.as_millis() as u64;
        self.list_at(now_ms(), ttl_ms)
    }
}

/// Broadcast destinations for the announcer: the limited broadcast plus
/// every local interface's directed broadcast (when known). ZeroTier
/// interfaces usually have no broadcast address — the limited broadcast
/// still goes out on the default route; manual IP remains the guarantee.
pub fn broadcast_targets() -> Vec<String> {
    let mut targets = vec![format!("255.255.255.255:{BEACON_PORT}")];
    if let Ok(interfaces) = if_addrs::get_if_addrs() {
        for interface in interfaces {
            if let if_addrs::IfAddr::V4(v4) = interface.addr {
                if let Some(broadcast) = v4.broadcast {
                    let target = format!("{broadcast}:{BEACON_PORT}");
                    if !targets.contains(&target) {
                        targets.push(target);
                    }
                }
            }
        }
    }
    targets
}

/// Host announcer: broadcasts the beacon every [`BEACON_INTERVAL`] until
/// `stop` fires (or the task is aborted). Best-effort UDP (send errors are
/// ignored — the next tick retries).
pub fn spawn_announcer(
    room: String,
    port: u16,
    stop: Arc<std::sync::atomic::AtomicBool>,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let Some(payload) = Beacon::new(&room, port).encode() else {
            return;
        };
        let socket = match tokio::net::UdpSocket::bind("0.0.0.0:0").await {
            Ok(socket) => socket,
            Err(_) => return,
        };
        if socket.set_broadcast(true).is_err() {
            return;
        }
        let mut interval = tokio::time::interval(BEACON_INTERVAL);
        loop {
            interval.tick().await;
            if stop.load(std::sync::atomic::Ordering::Acquire) {
                break;
            }
            for target in broadcast_targets() {
                let _ = socket.send_to(&payload, &target).await;
            }
        }
    })
}

/// Guest listener: binds [`BEACON_PORT`] and records every valid beacon
/// into `cache`. Runs until the task is aborted (process-lifetime; never
/// tied to room membership). When the port is already bound (e.g. a second
/// local instance), it exits quietly — manual IP still works.
pub fn spawn_listener(cache: Arc<Mutex<PeerCache>>) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let socket = match tokio::net::UdpSocket::bind(format!("0.0.0.0:{BEACON_PORT}")).await {
            Ok(socket) => socket,
            Err(_) => return,
        };
        let mut buf = [0u8; MAX_BEACON_BYTES + 1];
        loop {
            match socket.recv_from(&mut buf).await {
                Ok((len, sender)) => {
                    if let Some(beacon) = Beacon::decode(&buf[..len]) {
                        if let Ok(mut cache) = cache.lock() {
                            cache.insert_beacon(&beacon, &sender.ip().to_string());
                        }
                    }
                }
                Err(_) => break,
            }
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn beacon_round_trips_and_rejects_garbage() {
        let beacon = Beacon::new("sala", 18790);
        let bytes = beacon.encode().expect("valid encodes");
        assert_eq!(Beacon::decode(&bytes), Some(beacon));
        // Garbage, empty, oversize, wrong version, bad port/room: all None.
        assert!(Beacon::decode(&[]).is_none());
        assert!(Beacon::decode(b"not json").is_none());
        assert!(Beacon::decode(&vec![0u8; MAX_BEACON_BYTES + 1]).is_none());
        assert!(Beacon::decode(br#"{"v":2,"room":"sala","port":18790}"#).is_none());
        assert!(Beacon::decode(br#"{"v":1,"room":"sala","port":0}"#).is_none());
        assert!(Beacon::decode(br#"{"v":1,"room":"","port":18790}"#).is_none());
        assert!(Beacon::decode(br#"{"v":1,"room":"sala","port":18790,"extra":1}"#).is_none());
        assert!(Beacon::new("", 18790).encode().is_none());
        assert!(Beacon::new("sala", 0).encode().is_none());
    }

    #[test]
    fn peer_cache_expires_after_ttl() {
        let mut cache = PeerCache::default();
        let beacon = Beacon::new("sala", 18790);
        cache.insert_beacon_at(&beacon, "10.0.0.5", 1_000);
        // Fresh: listed. Same room from another host: distinct entry.
        cache.insert_beacon_at(&beacon, "10.0.0.6", 2_000);
        let peers = cache.list_at(5_000, 10_000);
        assert_eq!(peers.len(), 2);
        assert!(peers[0].last_seen_ms <= peers[1].last_seen_ms);
        // After the TTL both expire; a re-announce revives one.
        assert!(cache.list_at(20_000, 10_000).is_empty());
        cache.insert_beacon_at(&beacon, "10.0.0.5", 21_000);
        let peers = cache.list_at(22_000, 10_000);
        assert_eq!(peers.len(), 1);
        let peer = &peers[0];
        assert_eq!(
            (peer.room.as_str(), peer.host.as_str(), peer.port),
            ("sala", "10.0.0.5", 18790)
        );
        assert_eq!(peer.addrs, vec!["10.0.0.5".to_owned()]);
        // Both timestamp spellings agree (backend contract + api.ts field).
        assert_eq!(peer.last_seen_ms, peer.seen_at);
        // Serialized shape matches what the frontend consumes.
        let json = serde_json::to_value(peer).expect("serialize");
        assert_eq!(json["room"], "sala");
        assert_eq!(json["seenAt"], json["last_seen_ms"]);
    }
}
