//! P2P direct host: a local signaling server (WSS only) with the same
//! envelopes as `server/PROTOCOL.md` (admit/roster/watch/unwatch/offer/
//! answer/candidate/ice-complete/kick + master succession).
//!
//! Phase 1B (manual trusted-overlay local test, invite + separate password):
//! - The host binds ONE explicit IPv4 address (`bind_ip`) + port. Wildcard
//!   binds are refused at validation (`validate_bind_ip`); there is no
//!   `0.0.0.0` fallback anywhere in this mode.
//! - TLS identity is ephemeral per room: [`HostVpnCredentials::generate`]
//!   mints a fresh CA + IP-SAN leaf BEFORE the port is known (sibling
//!   `core::room_invite` lane); [`HostVpnCredentials::invite_for`] mints the
//!   shareable `gdvpn1.` invite ONLY for the actually bound `SocketAddrV4`.
//!   Guests connect with [`RoomInvite::client_connection`] (exclusive trust
//!   in the invite CA — no custom verifier, no system roots) and the room
//!   password stays on its existing separate channel (Sala auth).
//! - The creator is the signaling owner that started the host, NOT the
//!   first socket to arrive: a fresh 32-byte one-use creator token is minted
//!   per room, kept private to [`HostServer`] and the room state (never in
//!   logs, the roster, the frontend, or the invite). The shell takes it once
//!   via [`HostServer::take_creator_token`] for its own self-join; the host
//!   redeems its copy atomically on the first master insert — password alone
//!   admits nobody, and no guest can displace the creator.
//! - No automatic beacon and no discovery side-effects: the invite travels
//!   out of band; guests dial it by hand. Raw `ws://` no longer exists here
//!   — a plaintext client gets a TLS alert, never an admission.
//! - The WSS acceptor is bounded and concurrent: at most
//!   [`MAX_TLS_HANDSHAKES`] concurrent TLS handshakes (each under
//!   [`TLS_HANDSHAKE_TIMEOUT`], in a tracked task), at most
//!   [`MAX_CONNECTIONS`] live post-handshake connections (pre-upgrade budget,
//!   permit retained through the WS session). Excess TCP accepts are dropped
//!   immediately (reject, no queue); plaintext clients get a TLS alert,
//!   never an admission.
//!
//! Guests connect with `SignalClient::connect_direct_invite_with_stream`
//! over a route-selected TCP stream (TLS + WS handshake first, then the
//! same `{"t":"join",...}` + password; no REST, no central token) and from then on the existing `pump` drives watch/share
//! exactly like the central path.
//!
//! Connection lifecycle budgets (all fail-closed, counts only in comments):
//! - Join handshake: the first message must be `join` inside [`JOIN_TIMEOUT`];
//!   the TLS+HTTP upgrade that precedes it inside [`UPGRADE_TIMEOUT`] from
//!   TCP accept (enforced at handler entry).
//! - Passwords are length-checked BEFORE any KDF with the identical uniform
//!   `denied` + [`DENY_DELAY`] (garbage never reaches argon2, and a short/
//!   long password is indistinguishable from a wrong one).
//! - Password verification runs `spawn_blocking` under a
//!   [`MAX_CONCURRENT_VERIFIES`] semaphore whose permit travels into the job
//!   and lasts until it finishes (no thread-pool flood from join bursts).
//! - Room admission is an atomic capacity+slot insert under one lock hold
//!   (no check-then-act gap for concurrent joins to overfill through).
//! - Every member owns a live BOUNDED outbox ([`MAX_QUEUED_PER_MEMBER`]);
//!   a full queue disconnects that member (write/queued overflow), and every
//!   socket send runs under [`WRITE_TIMEOUT`].
//! - No master succession: the first member is master, a guest can never
//!   displace the creator's self-join, and the room ends when the creator
//!   stops the host (or when the master connection drops with members left
//!   — everyone is closed, nobody is promoted).
//!
//! Security rules (repo law):
//! - Password 4–64 chars, argon2id hash with a fresh salt per room,
//!   verification off the async runtime (`spawn_blocking`), ~200 ms uniform
//!   delay on denial, indistinguishable `denied` for wrong password.
//! - Passwords, tokens, SDP, CA bytes, invites and candidates never reach
//!   logs (no request or message logging anywhere here — counts/kinds only
//!   in code comments).
//! - Denials are sanitized (`denied`/`invalid`/`full` only — never *why*).
//!
//! Scope notes:
//! - WSS only (trusted-overlay IPs still have no public TLS identity; the
//!   invite CA is the whole trust root for one room). No mutual TLS.
//! - No admission queue: P2P rooms auto-admit with the password (`admit`
//!   messages are ignored). Room cap 8 members, 64 KiB message/frame cap,
//!   `typ relay` candidates refused — mirroring the central limits that
//!   matter for the pump.
//! - Fences (offer attempt staleness) are enforced client-side by the pump
//!   (`envelope_is_current`); the host routes envelopes without attempt
//!   bookkeeping and relies on the same shape validation (`check_envelope`).
//!
//! - On master departure with members left, the room ends (everyone is
//!   disconnected) instead of promoting anyone: there is no succession claim
//!   on this server, ever. The roster stays `id/nickname/master/share` only.
//!
//! SUBSEQUENT (explicitly out of this lane, do not assume present):
//! - Per-IP rate limiting / ingress allowlisting on the host socket.
//! - Handshake hardening beyond the room password (mutual auth, key rotation).
//! - Media-path restriction to the overlay (no STUN/TURN change here — the
//!   media lane integrates separately; do not claim a VPN media path).
//!
//! Live attribution (on the wire): each admitted member carries its observed
//! TCP peer address, and every directed `watch`/`unwatch`/`signal` frame is
//! stamped by the host with the exact `{from, to, from_ip}` — `from` is our
//! member id, `to` our resolved target, `from_ip` the sender's TCP-observed
//! IPv4. No client field is ever trusted for these (a client `from`/`from_ip`
//! is not even read); a frame without a verified source IP is not forwarded.

use std::collections::HashMap;
use std::io;
use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::extract::ws::{Message, WebSocket};
use axum::extract::{connect_info::Connected, ConnectInfo, State, WebSocketUpgrade};
use axum::http::StatusCode;
use axum::response::IntoResponse;
use axum::routing::get;
use axum::serve::Listener;
use axum::Json;
use golive_core::room_invite::{HostVpnCredentials, InviteError};
use golive_core::signal::{check_envelope, Envelope};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::net::TcpListener;
use tokio::sync::{mpsc, watch, OwnedSemaphorePermit, Semaphore};
use tokio::task::JoinSet;
use tokio_rustls::server::TlsStream;
use tokio_rustls::TlsAcceptor;

use crate::private_net::PrivateRoute;

/// Default signaling port (same as the central rendezvous default, but a
/// per-machine bind — no coordination with it).
pub const DEFAULT_P2P_PORT: u16 = 18790;

/// Strict manually entered IPv4 endpoint (`IPv4[:port]`), defaulting to the
/// P2P signaling port. This parser never resolves names or tries alternatives.
pub fn parse_ip_endpoint(raw: &str) -> Result<SocketAddrV4, String> {
    if raw.is_empty() || raw.trim() != raw || raw.contains(['/', '%', '[', ']']) {
        return Err("endpoint: informe IPv4 literal[:porta]".into());
    }
    let (ip_text, port) = match raw.rsplit_once(':') {
        Some((ip, port)) => {
            if ip.contains(':') || port.is_empty() || !port.bytes().all(|b| b.is_ascii_digit()) {
                return Err("endpoint: informe IPv4 literal[:porta]".into());
            }
            let port = port
                .parse::<u16>()
                .map_err(|_| "endpoint: porta inválida".to_string())?;
            (ip, port)
        }
        None => (raw, DEFAULT_P2P_PORT),
    };
    let ip: Ipv4Addr = ip_text
        .parse()
        .map_err(|_| "endpoint: IPv4 literal obrigatório".to_string())?;
    validate_bind_ip(&ip.to_string())?;
    if port == 0 {
        return Err("endpoint: porta inválida".into());
    }
    Ok(SocketAddrV4::new(ip, port))
}
/// Max WS text message and WS frame accepted (mirrors the central 64 KiB cap).
pub const MAX_MESSAGE_BYTES: usize = 64 * 1024;
/// Max accepted members per P2P room (mirrors the central cap).
pub const MAX_MEMBERS: usize = 8;
/// Bound on concurrent TLS handshakes in the acceptor: one per potential
/// member. Excess TCP accepts are dropped immediately (reject, no queue).
pub const MAX_TLS_HANDSHAKES: usize = MAX_MEMBERS;
/// Bound on live post-handshake connections (pre-upgrade budget, retained
/// through the WS session): room members plus headroom for in-flight failed
/// joins and handshakes. The permit travels handshake task → completed
/// channel → connection `Io`, and drops only when the socket closes.
pub const MAX_CONNECTIONS: usize = MAX_MEMBERS + 4;
/// Bound on concurrent password verifications (`spawn_blocking` argon2).
/// Join bursts queue cheaply on the semaphore (bounded by the connection
/// budget above) instead of flooding the blocking pool.
pub const MAX_CONCURRENT_VERIFIES: usize = 4;
/// Bound per member outbox: queued overflow disconnects that member (the
/// queue never grows without bound behind a slow reader).
pub const MAX_QUEUED_PER_MEMBER: usize = 32;
/// Per-handshake TLS budget inside [`TlsListener::accept`].
pub const TLS_HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);
/// Total budget from TCP accept to WS handler entry (TLS handshake + HTTP
/// upgrade), enforced at handler entry from the accept timestamp.
pub const UPGRADE_TIMEOUT: Duration = Duration::from_secs(20);
/// Per-write budget on every socket send; expiry disconnects the member.
pub const WRITE_TIMEOUT: Duration = Duration::from_secs(10);
/// Server liveness bound: a member connection showing no valid inbound
/// activity (valid frame, heartbeat, or Pong — noise never counts) for this
/// long is dropped. Generous on purpose (central heartbeats every ~250 ms);
/// it reclaims dead sockets, not live ones.
pub const LIVENESS_TIMEOUT: Duration = Duration::from_secs(65);
/// Uniform denial delay (wrong password): matches the central contract's
/// timing-uniform denied responses (central uses 50–80 ms scrypt + delay;
/// P2P uses a flat ~200 ms on top of the argon2 verify).
pub const DENY_DELAY: Duration = Duration::from_millis(200);
/// Join handshake budget per socket (first message must be `join`).
pub const JOIN_TIMEOUT: Duration = Duration::from_secs(15);

/// Validates a nickname with the server-enforced identity rule
/// (`server/server.mjs`): ASCII `[A-Za-z0-9 _.-]`, 2–24 chars.
pub fn validate_nickname(nickname: &str) -> Result<String, String> {
    let name = nickname.trim().to_owned();
    if name.len() < 2 || name.len() > 24 {
        return Err("apelido: 2–24 caracteres".into());
    }
    if !name
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || b == b' ' || b == b'_' || b == b'.' || b == b'-')
    {
        return Err("apelido: só letras, números, espaço, _ . -".into());
    }
    Ok(name)
}

/// Validates a room password (central rule: mandatory, 4–64 chars).
pub fn validate_password(password: &str) -> Result<(), String> {
    if password.len() < 4 || password.len() > 64 {
        return Err("senha: 4–64 caracteres".into());
    }
    Ok(())
}

/// Validates an optional room name (`room_name`/`roomName` from the UI).
/// Accepts the nickname charset, 1–32 chars; `None`/blank means "generate".
pub fn normalize_room_name(raw: Option<&str>) -> Result<Option<String>, String> {
    let Some(raw) = raw else { return Ok(None) };
    let name = raw.trim();
    if name.is_empty() {
        return Ok(None);
    }
    if name.len() > 32 {
        return Err("sala: até 32 caracteres".into());
    }
    if !name
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || b == b' ' || b == b'_' || b == b'.' || b == b'-')
    {
        return Err("sala: só letras, números, espaço, _ . -".into());
    }
    Ok(Some(name.to_owned()))
}

/// Generates a room code like the central one: 6 crypto-random uppercase
/// alphanumerics.
pub fn generate_room_code() -> String {
    use rand::Rng;
    const ALPHABET: &[u8] = b"ABCDEFGHJKLMNPQRSTUVWXYZ23456789";
    let mut rng = rand::thread_rng();
    (0..6)
        .map(|_| ALPHABET[rng.gen_range(0..ALPHABET.len())] as char)
        .collect()
}

/// Generates a member id (opaque, non-secret).
pub fn generate_member_id() -> String {
    use rand::Rng;
    let mut rng = rand::thread_rng();
    let bytes: [u8; 8] = rng.gen();
    let hex: String = bytes.iter().map(|b| format!("{b:02x}")).collect();
    format!("m-{hex}")
}

/// Hashes a room password with argon2id + fresh salt (PHC string stored in
/// the room state; the cleartext never persists). Blocking: call from
/// `spawn_blocking`.
pub fn hash_password(password: &str) -> Result<String, String> {
    use argon2::password_hash::{PasswordHasher, SaltString};
    use argon2::{Algorithm, Argon2, Params, Version};
    let salt = SaltString::generate(&mut rand::thread_rng());
    let argon2 = Argon2::new(Algorithm::Argon2id, Version::V0x13, Params::DEFAULT);
    argon2
        .hash_password(password.as_bytes(), &salt)
        .map(|hash| hash.to_string())
        .map_err(|_| "senha: falha ao proteger".to_string())
}

/// Verifies a password against the stored PHC hash. Blocking: call from
/// `spawn_blocking`. Returns `false` (never *why*) on any mismatch.
pub fn verify_password(hash: &str, password: &str) -> bool {
    use argon2::password_hash::PasswordHash;
    use argon2::{Argon2, PasswordVerifier};
    let Ok(parsed) = PasswordHash::new(hash) else {
        return false;
    };
    Argon2::default()
        .verify_password(password.as_bytes(), &parsed)
        .is_ok()
}

/// Validates the explicit bind address for `p2p_start_host`: an assigned
/// literal IPv4 unicast of one local interface. `127.0.0.1` is allowed
/// explicitly (loopback tests); every other loopback, the wildcard,
/// multicast, broadcast and reserved ranges are refused. Deliberately NOT
/// restricted to RFC1918: overlay assignments (Hamachi `25/8`, Radmin
/// `26/8`, …) are ordinary unicast and pass. Pure (unit-tested).
pub fn validate_bind_ip(raw: &str) -> Result<Ipv4Addr, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("bind_ip vazio (use o IP exato da interface)".into());
    }
    let ip: Ipv4Addr = trimmed
        .parse()
        .map_err(|_| "bind_ip: IPv4 literal (sem nomes, sem máscara)".to_string())?;
    if ip.is_unspecified() {
        return Err("bind_ip: curinga 0.0.0.0 recusado; use o IP exato da interface".into());
    }
    if ip.is_multicast() {
        return Err("bind_ip: multicast recusado".into());
    }
    if ip.is_broadcast() {
        return Err("bind_ip: broadcast recusado".into());
    }
    // Reserved 240/4 (no stable `is_reserved` yet; first-octet check).
    if ip.octets()[0] >= 240 {
        return Err("bind_ip: faixa reservada recusada".into());
    }
    if ip.is_loopback() && ip != Ipv4Addr::LOCALHOST {
        return Err("bind_ip: em loopback só 127.0.0.1 (testes)".into());
    }
    Ok(ip)
}

/// One assignable local address for the host bind picker: the exact IPv4
/// literal plus the OS interface name as the human label. `loopback` marks
/// the explicit test path (`127.0.0.1`); it sorts last.
#[derive(Clone, Debug, serde::Serialize)]
pub struct P2pAddressInfo {
    pub ip: String,
    pub interface: String,
    pub loopback: bool,
}

/// Lists assignable local IPv4 addresses (exact bind candidates): up,
/// non-loopback, non-container interfaces first (overlay/private ranges
/// included — no RFC1918-only filter), then `127.0.0.1` as the explicit
/// loopback test path. Never empty.
pub fn list_assignable_addresses() -> Vec<P2pAddressInfo> {
    let mut out: Vec<P2pAddressInfo> = Vec::new();
    if let Ok(interfaces) = if_addrs::get_if_addrs() {
        for interface in interfaces {
            let std::net::IpAddr::V4(ip) = interface.addr.ip() else {
                continue;
            };
            if ip.is_loopback() || ip.is_unspecified() || ip.is_multicast() {
                continue;
            }
            let name = interface.name.to_ascii_lowercase();
            // Container/virtual bridges are never the address a guest dials.
            if name.starts_with("docker")
                || name.starts_with("br-")
                || name.starts_with("veth")
                || name.starts_with("virbr")
            {
                continue;
            }
            let ip_text = ip.to_string();
            if out.iter().any(|entry| entry.ip == ip_text) {
                continue;
            }
            out.push(P2pAddressInfo {
                ip: ip_text,
                interface: interface.name.clone(),
                loopback: false,
            });
        }
    }
    out.sort_by(|a, b| a.ip.cmp(&b.ip));
    // Explicit loopback test path, always last.
    out.push(P2pAddressInfo {
        ip: Ipv4Addr::LOCALHOST.to_string(),
        interface: "loopback".to_owned(),
        loopback: true,
    });
    out
}

// ---------------------------------------------------------------------------
// Room state
// ---------------------------------------------------------------------------

struct Member {
    nickname: String,
    master: bool,
    share: bool,
    /// Join order (diagnostic only: succession was removed, so nothing
    /// orders by this anymore).
    #[allow(dead_code)]
    joined: Instant,
    /// Observed TCP peer address at admit (stored only, never on the wire;
    /// the wire carries the derived `from_ip`). Always `Some(V4)`: admission
    /// refuses anything else.
    #[allow(dead_code)]
    peer: Option<SocketAddr>,
    /// Live BOUNDED outbox: `try_send` overflow disconnects the member.
    tx: mpsc::Sender<String>,
    /// Per-member teardown signal: `disconnect_quiet` sends (then the entry
    /// drop closes it), the pump loop breaks on it.
    close_tx: watch::Sender<bool>,
}

struct RoomInner {
    room: String,
    members: HashMap<String, Member>,
    /// Creator authorization: exactly one master, minted by the signaling
    /// owner (the shell that started the host), never by password knowledge.
    /// `Available` until the first master insert redeems the token
    /// atomically; `Committed` after; `Closed` once the room ends (creator
    /// stop or terminal emptiness) — never reopened, even if empty. Holds
    /// the expected token bytes; never logged, never serialized, never in a
    /// `Debug` impl (there is none).
    creator: CreatorSlot,
}

/// One-use creator token state. No derived `Debug`: the `Available`
/// variant holds the secret. The manual impl below redacts it.
#[derive(Clone, PartialEq, Eq)]
enum CreatorSlot {
    Available(String),
    Committed,
    Closed,
}

impl std::fmt::Debug for CreatorSlot {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Available(_) => write!(f, "Available(..)"),
            Self::Committed => write!(f, "Committed"),
            Self::Closed => write!(f, "Closed"),
        }
    }
}

#[derive(Clone)]
struct Shared {
    inner: Arc<Mutex<RoomInner>>,
    password_hash: String,
    /// Broadcast when the host stops: upgraded WS children exit promptly
    /// (alongside the graceful-shutdown signal + serve-task abort).
    closing: watch::Receiver<bool>,
    /// Bounds concurrent password verifications (see join path).
    kdf: Arc<Semaphore>,
}

impl Shared {
    fn roster_message(&self) -> String {
        let inner = match self.inner.lock() {
            Ok(inner) => inner,
            Err(_) => return String::new(),
        };
        let entries: Vec<serde_json::Value> = inner
            .members
            .iter()
            .map(|(id, member)| {
                serde_json::json!({
                    "id": id,
                    "nickname": member.nickname,
                    "master": member.master,
                    "share": member.share,
                })
            })
            .collect();
        let master_id = inner
            .members
            .iter()
            .find(|(_, member)| member.master)
            .map(|(id, _)| id.clone())
            .unwrap_or_default();
        serde_json::json!({
            "t": "roster",
            "entries": entries,
            "master_id": master_id,
        })
        .to_string()
    }

    fn broadcast_roster(&self) {
        // Bounded passes: each pass disconnects members whose queue
        // overflowed; every pass removes at least one member, so this
        // terminates (<= MAX_MEMBERS + 1 passes) with a consistent roster
        // delivered to all survivors, or an empty room.
        for _ in 0..=MAX_MEMBERS {
            let message = self.roster_message();
            if message.is_empty() {
                return;
            }
            let targets: Vec<(String, mpsc::Sender<String>)> = match self.inner.lock() {
                Ok(inner) => inner
                    .members
                    .iter()
                    .map(|(id, member)| (id.clone(), member.tx.clone()))
                    .collect(),
                Err(_) => return,
            };
            if targets.is_empty() {
                return;
            }
            let mut failed = Vec::new();
            for (id, tx) in &targets {
                if tx.try_send(message.clone()).is_err() {
                    failed.push(id.clone());
                }
            }
            if failed.is_empty() {
                return;
            }
            for id in &failed {
                self.disconnect_quiet(id);
            }
        }
    }

    /// Removes a member (no-op when absent). On master departure with members
    /// left, the room ends instead of promoting anyone — no succession, ever:
    /// every remaining member is signaled to close and the creator slot
    /// closes. A room that was ever committed and is now empty never reopens.
    /// Returns true when someone was removed.
    fn remove(&self, id: &str) -> bool {
        let closing_others: Vec<watch::Sender<bool>> = {
            let mut inner = match self.inner.lock() {
                Ok(inner) => inner,
                Err(_) => return false,
            };
            let Some(member) = inner.members.remove(id) else {
                return false;
            };
            let mut others = Vec::new();
            if member.master && !inner.members.is_empty() {
                for (_, other) in inner.members.drain() {
                    others.push(other.close_tx.clone());
                }
            }
            if inner.members.is_empty() && inner.creator == CreatorSlot::Committed {
                inner.creator = CreatorSlot::Closed;
            }
            others
        };
        for tx in closing_others {
            let _ = tx.send(true);
        }
        self.broadcast_roster();
        true
    }

    /// Marks the creator slot closed (host stop): no first-master insert can
    /// ever happen afterwards, even if the room is empty. Idempotent.
    fn flag_closed(&self) {
        if let Ok(mut inner) = self.inner.lock() {
            inner.creator = CreatorSlot::Closed;
        }
    }

    /// Fast creator-token pre-check (no KDF): true when this join may proceed
    /// to password verification — the exact token on an `Available` slot, or
    /// any join once committed. Closed rooms and pre-commit non-creator
    /// joins fail. The atomic check+redeem still happens in
    /// [`Self::insert_member`]; this only saves KDF work on doomed joins
    /// (identical denial either way).
    fn may_attempt_join(&self, presented: Option<&str>) -> bool {
        match self.inner.lock() {
            Ok(inner) => match (&inner.creator, presented) {
                (CreatorSlot::Available(expected), Some(token)) => token == expected.as_str(),
                (CreatorSlot::Available(_), _) => false,
                (CreatorSlot::Committed, _) => true,
                (CreatorSlot::Closed, _) => false,
            },
            Err(_) => false,
        }
    }

    /// Removes a member and signals its pump to close, without broadcasting.
    /// Callers re-broadcast (or loop) afterwards. Overflow/kick paths use
    /// this; the pump's own end-of-loop cleanup uses [`Self::remove`].
    /// Terminal emptiness still closes a committed slot (see [`Self::remove`]
    /// for why the room never reopens).
    fn disconnect_quiet(&self, id: &str) {
        let close = match self.inner.lock() {
            Ok(mut inner) => {
                let close = inner.members.remove(id).map(|member| member.close_tx);
                if inner.members.is_empty() && inner.creator == CreatorSlot::Committed {
                    inner.creator = CreatorSlot::Closed;
                }
                close
            }
            Err(_) => None,
        };
        if let Some(tx) = close {
            let _ = tx.send(true);
        }
    }

    /// Atomic creator-gated capacity+slot insertion under ONE lock hold: the
    /// live bounded channel is created first and inserted with the member, so
    /// concurrent joins cannot overfill through a check-then-act gap, and
    /// concurrent token replays cannot double-redeem. `peer` must be the
    /// TCP-observed address (the caller refuses non-IPv4 first). Masterhood
    /// comes ONLY from redeeming the exact unconsumed creator token — never
    /// from being first, never twice. Returns the member id plus the ready
    /// `admitted` frame.
    ///
    /// `Err(InsertReject::Full)` is room capacity; every other refusal is
    /// `Err(InsertReject::NotCreator)` (missing/wrong/dead token, closed
    /// room) — the caller answers both non-full refusals with the identical
    /// uniform `denied`.
    fn insert_member(
        &self,
        nickname: String,
        peer: SocketAddr,
        tx: mpsc::Sender<String>,
        close_tx: watch::Sender<bool>,
        creator_token: Option<&str>,
    ) -> Result<(String, String), InsertReject> {
        let mut inner = self.inner.lock().map_err(|_| InsertReject::Full)?;
        if inner.members.len() >= MAX_MEMBERS {
            return Err(InsertReject::Full);
        }
        // Slot check and redeem stay in this same critical section (one lock
        // hold): concurrent replays of one token admit at most one master.
        let master = match (&inner.creator, creator_token) {
            (CreatorSlot::Available(expected), Some(token)) if token == expected.as_str() => true,
            // Pre-commit without the exact token: no permit, no slot.
            (CreatorSlot::Available(_), _) => return Err(InsertReject::NotCreator),
            // Post-commit the token is dead: presenting it is refused rather
            // than downgraded to guest (replay cannot take admin).
            (CreatorSlot::Committed, None) => false,
            (CreatorSlot::Committed, Some(_)) => return Err(InsertReject::NotCreator),
            (CreatorSlot::Closed, _) => return Err(InsertReject::NotCreator),
        };
        if master {
            inner.creator = CreatorSlot::Committed;
        }
        let member_id = generate_member_id();
        inner.members.insert(
            member_id.clone(),
            Member {
                nickname,
                master,
                share: false,
                joined: Instant::now(),
                // Observed peer at admit (seam only — never leaves this map).
                peer: Some(peer),
                tx,
                close_tx,
            },
        );
        let msg = serde_json::json!({
            "t": "admitted",
            "member_id": member_id,
            "room": inner.room,
        })
        .to_string();
        Ok((member_id, msg))
    }
}

/// Insert refusal: capacity vs creator authorization. Both non-full paths
/// surface identically (`denied`) — never *why*.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum InsertReject {
    Full,
    NotCreator,
}

// ---------------------------------------------------------------------------
// Socket handling
// ---------------------------------------------------------------------------

/// Server-stamped directed frame with the exact `{t, from, to, from_ip}`
/// attribution (+ `payload` for `signal`). `from_ip` is the sender's
/// TCP-observed IPv4 passed by the host — never anything the client sent
/// (client `from`/`from_ip` fields are not even read). Pure: the exact
/// string the pump's `Direct*` path parses.
fn directed_frame(
    kind: &str,
    from: &str,
    to: &str,
    from_ip: Ipv4Addr,
    payload: Option<serde_json::Value>,
) -> String {
    let mut obj = serde_json::Map::with_capacity(5);
    obj.insert("t".to_owned(), serde_json::Value::String(kind.to_owned()));
    obj.insert(
        "from".to_owned(),
        serde_json::Value::String(from.to_owned()),
    );
    obj.insert("to".to_owned(), serde_json::Value::String(to.to_owned()));
    obj.insert(
        "from_ip".to_owned(),
        serde_json::Value::String(from_ip.to_string()),
    );
    if let Some(payload) = payload {
        obj.insert("payload".to_owned(), payload);
    }
    serde_json::Value::Object(obj).to_string()
}

/// Best-effort WS text send under [`WRITE_TIMEOUT`]; false means the socket
/// is dead (the caller disconnects). No content is logged, ever.
async fn send_text(socket: &mut WebSocket, text: String) -> bool {
    matches!(
        tokio::time::timeout(WRITE_TIMEOUT, socket.send(Message::Text(text.into()))).await,
        Ok(Ok(()))
    )
}

/// Valid inbound activity for the liveness bound: a protocol-shaped text
/// frame (JSON object with a string `t`, e.g. heartbeat or any routed kind).
/// Oversize, unparsable, and non-object payloads never count, so noise
/// cannot keep a dead connection alive. Pure and unit-tested.
fn is_liveness_frame(text: &str) -> bool {
    if text.len() > MAX_MESSAGE_BYTES {
        return false;
    }
    match serde_json::from_str::<serde_json::Value>(text) {
        Ok(value) => value
            .as_object()
            .and_then(|obj| obj.get("t"))
            .and_then(|t| t.as_str())
            .is_some(),
        Err(_) => false,
    }
}

/// Liveness expiry check (pure, unit-tested): `true` once `now` is at least
/// [`LIVENESS_TIMEOUT`] past the last valid inbound activity.
fn liveness_expired(last_valid_at: Instant, now: Instant) -> bool {
    now.duration_since(last_valid_at) >= LIVENESS_TIMEOUT
}

/// Validates + routes one client→server message (post-join). `from` is our
/// member id. Replies/forwards go through `self_tx` (direct) or the target's
/// channel (routed). Malformed/unauthorized input is ignored — never an
/// error to the sender (except `full`, mirroring central quota errors).
/// Queued overflow disconnects the destination member (bounded outboxes).
async fn handle_client_message(state: &Shared, from: &str, text: &str) {
    if text.len() > MAX_MESSAGE_BYTES {
        return;
    }
    let Ok(msg) = serde_json::from_str::<serde_json::Value>(text) else {
        return;
    };
    let Some(kind) = msg.get("t").and_then(|v| v.as_str()) else {
        return;
    };
    // Snapshot of membership facts under one short lock. `from_ip` is the
    // sender's TCP-observed IPv4: the pump trusts only this host observation
    // (never any client-supplied address) when it authorizes the direct
    // media path. A member without a verified IPv4 source forwards nothing.
    struct Target {
        id: String,
        tx: mpsc::Sender<String>,
    }
    let (is_master, target, self_tx, from_ip) = {
        let inner = match state.inner.lock() {
            Ok(inner) => inner,
            Err(_) => return,
        };
        let Some(me) = inner.members.get(from) else {
            return;
        };
        let is_master = me.master;
        let self_tx = me.tx.clone();
        let from_ip = match me.peer {
            Some(SocketAddr::V4(addr)) => Some(*addr.ip()),
            _ => None,
        };
        let target = match kind {
            "watch" | "unwatch" | "offer" | "answer" | "candidate" | "ice-complete" | "kick" => msg
                .get("to")
                .or_else(|| msg.get("target"))
                .and_then(|v| v.as_str())
                .and_then(|id| inner.members.get(id).map(|m| (id.to_owned(), m.tx.clone()))),
            _ => None,
        };
        let target = target.map(|(id, tx)| Target { id, tx });
        (is_master, target, self_tx, from_ip)
    };
    match kind {
        "heartbeat" => {
            // Refresh presence with the current roster (central throttles to
            // 250 ms/socket; P2P rooms are tiny — answer directly). A full
            // own queue means this socket is dead: disconnect it.
            if self_tx.try_send(state.roster_message()).is_err() {
                state.disconnect_quiet(from);
            }
        }
        "announce-share" | "stop-share" => {
            if let Ok(mut inner) = state.inner.lock() {
                if let Some(me) = inner.members.get_mut(from) {
                    me.share = kind == "announce-share";
                }
            }
            state.broadcast_roster();
        }
        "watch" | "unwatch" => {
            let Some(from_ip) = from_ip else {
                return;
            };
            if let Some(target) = target {
                if target.id != from
                    && target
                        .tx
                        .try_send(directed_frame(kind, from, &target.id, from_ip, None))
                        .is_err()
                {
                    state.disconnect_quiet(&target.id);
                    state.broadcast_roster();
                }
            }
        }
        "offer" | "answer" | "candidate" | "ice-complete" => {
            let Some(to) = msg.get("to").and_then(|v| v.as_str()) else {
                return;
            };
            if to == from {
                return;
            }
            let Some(raw_payload) = msg.get("payload").cloned() else {
                return;
            };
            // Exact envelope shape + budgets + no-TURN refusal, same as the
            // core's client-side check (defense in depth; the pump checks too).
            let parsed: Result<Envelope, _> = serde_json::from_value(raw_payload.clone());
            let Ok(envelope) = parsed else {
                return;
            };
            if check_envelope(&envelope).is_err() {
                return;
            }
            let Some(from_ip) = from_ip else {
                return;
            };
            if let Some(target) = target {
                if target
                    .tx
                    .try_send(directed_frame(
                        "signal",
                        from,
                        to,
                        from_ip,
                        Some(raw_payload),
                    ))
                    .is_err()
                {
                    state.disconnect_quiet(&target.id);
                    state.broadcast_roster();
                }
            }
        }
        "kick" => {
            if !is_master {
                return;
            }
            let Some(target_id) = msg.get("target").and_then(|v| v.as_str()) else {
                return;
            };
            if target_id == from {
                return;
            }
            // Best-effort kicked notice on the target's live channel, then
            // disconnect (remove + close signal) + roster. The master can
            // never kick itself (guarded above); guests cannot kick at all,
            // so a self-join is never displaced by a guest. A `to`/`target`
            // divergence fails closed (no action).
            if let Some(target) = target.filter(|t| t.id == target_id) {
                let _ = target
                    .tx
                    .try_send(serde_json::json!({"t": "kicked"}).to_string());
                state.disconnect_quiet(&target.id);
                state.broadcast_roster();
            }
        }
        // No admission queue in P2P (password == admission); ignore.
        "admit" => {}
        _ => {}
    }
}

async fn handle_socket(
    state: Shared,
    mut socket: WebSocket,
    peer: SocketAddr,
    accepted_at: Instant,
) {
    // Upgrade deadline: TLS handshake + HTTP upgrade had UPGRADE_TIMEOUT from
    // TCP accept (the acceptor budgets the handshake; this bounds the rest).
    if accepted_at.elapsed() > UPGRADE_TIMEOUT {
        return;
    }
    // Exact-IPv4 listener ⇒ the peer is always V4; anything else fails
    // closed before any attribution exists.
    let SocketAddr::V4(_) = peer else {
        return;
    };
    // Host stop signal: upgraded children exit even if the peer lingers.
    let mut closing = state.closing.clone();
    // Join handshake: the first message must be `join` inside JOIN_TIMEOUT.
    let join_text = tokio::time::timeout(JOIN_TIMEOUT, async {
        loop {
            match socket.recv().await {
                Some(Ok(Message::Text(text))) => return Some(text.to_string()),
                Some(Ok(Message::Ping(_))) | Some(Ok(Message::Pong(_))) => continue,
                Some(Ok(_)) => continue,
                _ => return None,
            }
        }
    })
    .await
    .ok()
    .flatten();
    let Some(join_text) = join_text else {
        return;
    };
    if join_text.len() > MAX_MESSAGE_BYTES {
        return;
    }
    let join: serde_json::Value = match serde_json::from_str(&join_text) {
        Ok(join) => join,
        Err(_) => return,
    };
    if join.get("t").and_then(|v| v.as_str()) != Some("join") {
        return;
    }
    let nickname = join
        .get("nickname")
        .and_then(|v| v.as_str())
        .unwrap_or_default();
    let password = join
        .get("password")
        .and_then(|v| v.as_str())
        .unwrap_or_default();
    // Creator self-join claim: the signaling owner proves room ownership
    // with the one-use local token (the shell fetched it via
    // `take_creator_token`, never the invite, never the frontend). Guests
    // carry no token. The field is only compared, never stored or logged.
    let creator_token = join.get("creator_token").and_then(|v| v.as_str());
    let nickname = match validate_nickname(nickname) {
        Ok(nickname) => nickname,
        Err(_) => {
            send_text(
                &mut socket,
                serde_json::json!({"t":"error","error":"invalid"}).to_string(),
            )
            .await;
            return;
        }
    };
    // Length-checked BEFORE any KDF with the identical uniform `denied` +
    // delay: garbage never reaches argon2, and a short/long password is
    // indistinguishable from a wrong one (constant redacted denial).
    if validate_password(password).is_err() {
        tokio::time::sleep(DENY_DELAY).await;
        send_text(
            &mut socket,
            serde_json::json!({"t":"error","error":"denied"}).to_string(),
        )
        .await;
        return;
    }
    // Creator gate BEFORE any KDF: pre-commit joins without the exact
    // unconsumed token are refused with the identical uniform `denied` +
    // delay — password knowledge alone opens nothing, and no KDF work is
    // spent on doomed joins. The atomic check+redeem still happens in
    // `insert_member` (this only saves the KDF round-trip).
    if !state.may_attempt_join(creator_token) {
        tokio::time::sleep(DENY_DELAY).await;
        send_text(
            &mut socket,
            serde_json::json!({"t":"error","error":"denied"}).to_string(),
        )
        .await;
        return;
    }
    // Password verify off the async worker + uniform delay on denial. The
    // KDF semaphore bounds concurrent verifies (join bursts queue cheaply,
    // bounded by the connection budget); the permit moves into the blocking
    // job and lasts until it finishes. No lock is held while awaiting it.
    let hash = state.password_hash.clone();
    let password = password.to_owned();
    let kdf_permit = match state.kdf.clone().acquire_owned().await {
        Ok(permit) => permit,
        Err(_) => return,
    };
    let admitted = tokio::task::spawn_blocking(move || {
        let _hold = kdf_permit;
        verify_password(&hash, &password)
    })
    .await
    .unwrap_or(false);
    if !admitted {
        tokio::time::sleep(DENY_DELAY).await;
        send_text(
            &mut socket,
            serde_json::json!({"t":"error","error":"denied"}).to_string(),
        )
        .await;
        return;
    }
    // Atomic creator-gated capacity+slot insertion: the live bounded channel
    // and the per-member close signal are created first and inserted with
    // the member under one lock hold — no check-then-act gap for concurrent
    // joins to overfill through, no double-redeem of one token, and every
    // await below runs guard-free (a std guard must never cross an await —
    // it poisons Send for the whole socket).
    let (live_tx, mut live_rx) = mpsc::channel::<String>(MAX_QUEUED_PER_MEMBER);
    let (close_tx, mut close_rx) = watch::channel(false);
    let (member_id, admitted_msg) =
        match state.insert_member(nickname, peer, live_tx, close_tx, creator_token) {
            Ok(pair) => pair,
            Err(InsertReject::Full) => {
                send_text(
                    &mut socket,
                    serde_json::json!({"t":"error","error":"full"}).to_string(),
                )
                .await;
                return;
            }
            // Refused creator gate (missing/wrong/dead token, closed room):
            // identical uniform denial, never *why*.
            Err(InsertReject::NotCreator) => {
                tokio::time::sleep(DENY_DELAY).await;
                send_text(
                    &mut socket,
                    serde_json::json!({"t":"error","error":"denied"}).to_string(),
                )
                .await;
                return;
            }
        };
    if !send_text(&mut socket, admitted_msg).await {
        state.remove(&member_id);
        return;
    }
    state.broadcast_roster();
    // Pump: socket inbound vs. routed outbound vs. host stop vs. member
    // disconnect (kick/overflow/room-end) vs. liveness bound. Receivers fire
    // on send OR on sender drop — either way we exit and clean up
    // idempotently. Only valid inbound activity (protocol-shaped text,
    // Ping answered, Pong) refreshes liveness; noise never does, and a
    // silent socket is dropped at LIVENESS_TIMEOUT.
    let mut last_valid = Instant::now();
    loop {
        // Liveness bound first: a socket silent past the budget is dropped
        // before waiting again (the sleep arm below covers silence within
        // one wait; this covers time spent handling).
        if liveness_expired(last_valid, Instant::now()) {
            break;
        }
        let idle_left = LIVENESS_TIMEOUT.saturating_sub(last_valid.elapsed());
        tokio::select! {
            _ = closing.changed() => break,
            _ = close_rx.changed() => break,
            _ = tokio::time::sleep(idle_left) => break,
            incoming = socket.recv() => {
                match incoming {
                    Some(Ok(Message::Text(text))) => {
                        if is_liveness_frame(&text) {
                            last_valid = Instant::now();
                        }
                        handle_client_message(&state, &member_id, &text).await;
                    }
                    Some(Ok(Message::Ping(data))) => {
                        let ponged = tokio::time::timeout(
                            WRITE_TIMEOUT,
                            socket.send(Message::Pong(data)),
                        )
                        .await;
                        if !matches!(ponged, Ok(Ok(()))) {
                            break;
                        }
                        last_valid = Instant::now();
                    }
                    Some(Ok(Message::Pong(_))) => {
                        last_valid = Instant::now();
                    }
                    Some(Ok(Message::Close(_))) | None => break,
                    Some(Ok(_)) => {}
                    Some(Err(_)) => break,
                }
            }
            outbound = live_rx.recv() => {
                let Some(text) = outbound else { break };
                if !send_text(&mut socket, text).await {
                    break;
                }
            }
        }
    }
    state.remove(&member_id);
}

async fn ws_handler(
    State(state): State<Shared>,
    ConnectInfo(peer): ConnectInfo<PeerAddr>,
    upgrade: WebSocketUpgrade,
) -> impl IntoResponse {
    // Frame/message caps at upgrade time (before any app logic): fragmented
    // or oversized frames are refused by the transport, on top of the 64 KiB
    // text checks per message below.
    upgrade
        .max_frame_size(MAX_MESSAGE_BYTES)
        .max_message_size(MAX_MESSAGE_BYTES)
        .on_upgrade(move |socket| handle_socket(state, socket, peer.addr(), peer.accepted_at()))
}

async fn health_handler() -> impl IntoResponse {
    (StatusCode::OK, Json(serde_json::json!({"ok": true})))
}

// ---------------------------------------------------------------------------
// WSS acceptor: exact-IP TCP listener + bounded concurrent TLS handshakes.
// ---------------------------------------------------------------------------

/// Completed handshake handoff: the TLS stream, the stamped peer, and the
/// connection-budget permit (retained through the WS session by [`GuardedTls`]).
type CompletedTls = (
    TlsStream<tokio::net::TcpStream>,
    PeerAddr,
    OwnedSemaphorePermit,
);

/// `axum::serve` listener yielding admitted TLS streams. TCP accepts are
/// gated by TWO budgets before any crypto work: the pre-upgrade connection
/// budget ([`MAX_CONNECTIONS`], retained through the WS session) and the
/// handshake budget ([`MAX_TLS_HANDSHAKES`], held only for the handshake).
/// Excess TCP accepts are dropped (reject, no queue). Handshakes run in
/// tracked tasks (each under [`TLS_HANDSHAKE_TIMEOUT`]) so accepts stay
/// concurrent; results flow back over a bounded channel sized to the
/// handshake budget (never full: one send per task). Plaintext clients never
/// reach the router — the TLS layer answers with an alert.
struct TlsListener {
    inner: TcpListener,
    acceptor: TlsAcceptor,
    handshakes: Arc<Semaphore>,
    connections: Arc<Semaphore>,
    tasks: JoinSet<()>,
    completed_tx: mpsc::Sender<CompletedTls>,
    completed_rx: mpsc::Receiver<CompletedTls>,
}

/// TLS stream with its connection-budget permit attached: dropping the
/// connection (WS close, handler end, serve abort) releases the budget.
/// `Unpin` (all fields are) so axum can drive it directly.
struct GuardedTls {
    inner: TlsStream<tokio::net::TcpStream>,
    _permit: OwnedSemaphorePermit,
}

impl AsyncRead for GuardedTls {
    fn poll_read(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &mut tokio::io::ReadBuf<'_>,
    ) -> std::task::Poll<io::Result<()>> {
        std::pin::Pin::new(&mut self.get_mut().inner).poll_read(cx, buf)
    }
}

impl AsyncWrite for GuardedTls {
    fn poll_write(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &[u8],
    ) -> std::task::Poll<io::Result<usize>> {
        std::pin::Pin::new(&mut self.get_mut().inner).poll_write(cx, buf)
    }

    fn poll_flush(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<io::Result<()>> {
        std::pin::Pin::new(&mut self.get_mut().inner).poll_flush(cx)
    }

    fn poll_shutdown(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<io::Result<()>> {
        std::pin::Pin::new(&mut self.get_mut().inner).poll_shutdown(cx)
    }
}

/// Local newtype for the observed TCP peer address + accept timestamp: keeps
/// the `Connected` impl inside this crate (orphan rule) and the seam type
/// distinct from bare socket addresses used elsewhere. The timestamp bounds
/// the TLS+HTTP upgrade (`UPGRADE_TIMEOUT`, enforced at handler entry).
#[derive(Clone, Copy, Debug)]
struct PeerAddr(SocketAddr, Instant);

impl PeerAddr {
    fn addr(self) -> SocketAddr {
        self.0
    }

    fn accepted_at(self) -> Instant {
        self.1
    }
}

impl Listener for TlsListener {
    type Io = GuardedTls;
    type Addr = PeerAddr;

    async fn accept(&mut self) -> (Self::Io, Self::Addr) {
        loop {
            // Reap finished handshake tasks (bounded, non-blocking): results
            // travel over the completed channel; this keeps the JoinSet small.
            while self.tasks.try_join_next().is_some() {}
            tokio::select! {
                biased;
                // Prefer returning a completed handshake over accepting more TCP.
                completed = self.completed_rx.recv() => {
                    match completed {
                        Some((tls, peer, permit)) => {
                            return (GuardedTls { inner: tls, _permit: permit }, peer);
                        }
                        // Unreachable: a sender lives in `self` (plus one per
                        // in-flight handshake task), so the channel cannot close
                        // while we are alive. Sleep defensively, never spin.
                        None => {
                            tokio::time::sleep(Duration::from_millis(100)).await;
                            continue;
                        }
                    }
                }
                accepted = self.inner.accept() => {
                    let (tcp, peer) = match accepted {
                        Ok(pair) => pair,
                        Err(_) => {
                            // Accept-side errors (fd exhaustion, …) must not
                            // hot-spin the serve loop.
                            tokio::time::sleep(Duration::from_millis(100)).await;
                            continue;
                        }
                    };
                    // Budgets before crypto: connection first (retained), then
                    // handshake (held for the handshake only). Either miss
                    // drops the TCP accept immediately — reject, no queue.
                    let Ok(conn_permit) = self.connections.clone().try_acquire_owned() else {
                        drop(tcp);
                        continue;
                    };
                    let Ok(hs_permit) = self.handshakes.clone().try_acquire_owned() else {
                        drop(tcp);
                        continue;
                    };
                    let acceptor = self.acceptor.clone();
                    let tx = self.completed_tx.clone();
                    let stamped = PeerAddr(peer, Instant::now());
                    self.tasks.spawn(async move {
                        let _held_for_handshake_only = hs_permit;
                        let outcome =
                            tokio::time::timeout(TLS_HANDSHAKE_TIMEOUT, acceptor.accept(tcp))
                                .await;
                        match outcome {
                            // Handoff: permit travels with the stream; the
                            // bounded channel always has room (one send per
                            // task, capacity == task cap).
                            Ok(Ok(tls)) => {
                                let _ = tx.try_send((tls, stamped, conn_permit));
                            }
                            // Timeout or TLS alert (incl. plaintext clients):
                            // reject; both permits drop here.
                            _ => {}
                        }
                    });
                }
            }
        }
    }

    fn local_addr(&self) -> io::Result<Self::Addr> {
        self.inner
            .local_addr()
            .map(|addr| PeerAddr(addr, Instant::now()))
    }
}

/// `ConnectInfo` support for the custom WSS listener: the peer address (plus
/// accept timestamp) the acceptor observed becomes `ConnectInfo<PeerAddr>`
/// in handlers (stored per member; only the IPv4 form ever reaches the
/// wire, via the host-stamped `from_ip`).
impl Connected<axum::serve::IncomingStream<'_, TlsListener>> for PeerAddr {
    fn connect_info(stream: axum::serve::IncomingStream<'_, TlsListener>) -> Self {
        *stream.remote_addr()
    }
}

/// Running host server: the invite mints ONLY for the bound address.
/// [`HostServer::stop`] signals upgraded WS children to exit, fires graceful
/// shutdown, and aborts the serve task — dropping the listener aborts the
/// tracked handshake tasks with it (`JoinSet` drop), while admitted
/// connections release their budget when their sockets close. Stopping also
/// closes the creator slot: no first-master insert can ever happen
/// afterwards, even if the room is empty.
pub struct HostServer {
    /// Bound signaling port (requested or ephemeral fallback).
    pub port: u16,
    /// Shareable `gdvpn1.` invite for exactly the bound `SocketAddrV4`.
    pub invite: String,
    /// Short CA fingerprint shared separately with trusted guests.
    pub short_code: String,
    /// One-use creator token for the shell's self-join ONLY (never guests,
    /// logs, the frontend, or the invite). `take_creator_token` moves it
    /// out once; the host keeps its own copy until the first master insert
    /// redeems it atomically.
    creator_token: Option<String>,
    /// Room state handle: `stop` flags the creator slot closed.
    shared: Shared,
    /// Signals upgraded WS children to exit; the task is also aborted on
    /// stop paths via [`HostServer::stop`].
    closing: Option<watch::Sender<bool>>,
    /// Fires server shutdown (graceful); the task is also aborted on drop
    /// paths via [`HostServer::stop`].
    pub shutdown: Option<tokio::sync::oneshot::Sender<()>>,
    /// The `axum::serve` task.
    pub task: tokio::task::JoinHandle<()>,
}

impl HostServer {
    /// Moves the one-use creator token out for the shell's self-join.
    /// `Some` exactly once, `None` afterwards. The shell must pass it as the
    /// `creator_token` join field on its own join only — never to guests,
    /// logs, or the UI — and then forget it: the host copy dies with the
    /// first master redemption.
    pub fn take_creator_token(&mut self) -> Option<String> {
        self.creator_token.take()
    }

    pub fn stop(mut self) {
        // Close the creator slot first: after stop, no first-master insert
        // can happen, even if the room is empty.
        self.shared.flag_closed();
        if let Some(closing) = self.closing.take() {
            let _ = closing.send(true);
        }
        if let Some(shutdown) = self.shutdown.take() {
            let _ = shutdown.send(());
        }
        self.task.abort();
    }
}

/// Generates the one-use creator token: 32 fresh random bytes, hex-encoded
/// (64 chars). Never logged, never serialized anywhere but memory.
fn generate_creator_token() -> String {
    use rand::Rng;
    let bytes: [u8; 32] = rand::thread_rng().gen();
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn redact_invite_error(error: InviteError) -> String {
    // `InviteError` Display is fixed redacted text (never endpoints, CA
    // bytes, keys or invites), so formatting it here leaks nothing.
    format!("p2p host: {error}")
}

/// Starts the P2P signaling server (WSS only) on an ALREADY-BOUND TCP
/// listener — the seam for OS route-pinned sockets (e.g. a listener from
/// `bind_tcp_listener(&route, port)`):
///
/// - `bind_ip` must equal the listener's bound IP (exact invited identity);
///   a mismatch is refused before any credential is minted.
/// - The ephemeral per-room TLS identity is minted here, and the invite only
///   for the listener's actual `SocketAddrV4` (port included).
/// - A failed create leaves no side effects.
///
/// The listener MUST be in nonblocking mode (`Tokio from_std`
/// interoperable — route-pinned constructors already return it so).
/// No OS or route code lives here: the caller owns interface selection.
pub fn start_server_with_listener(
    room: &str,
    password_hash: &str,
    bind_ip: Ipv4Addr,
    listener: std::net::TcpListener,
) -> Result<HostServer, String> {
    let bound = match listener.local_addr() {
        Ok(SocketAddr::V4(bound)) if *bound.ip() == bind_ip => bound,
        _ => return Err("p2p host: listener fora do bind_ip".into()),
    };
    // Mint before serving: a serve failure never strands an advertised invite.
    let creds = HostVpnCredentials::generate(bind_ip).map_err(redact_invite_error)?;
    // One-use creator token, minted alongside the identity: the host keeps
    // its copy in the room slot until the first master insert redeems it;
    // the shell copy leaves exactly once via `take_creator_token`.
    let creator_token = generate_creator_token();
    let (closing_tx, closing_rx) = watch::channel(false);
    let state = Shared {
        inner: Arc::new(Mutex::new(RoomInner {
            room: room.to_owned(),
            members: HashMap::new(),
            creator: CreatorSlot::Available(creator_token.clone()),
        })),
        password_hash: password_hash.to_owned(),
        closing: closing_rx,
        kdf: Arc::new(Semaphore::new(MAX_CONCURRENT_VERIFIES)),
    };
    let router = axum::Router::new()
        .route("/ws", get(ws_handler))
        .route("/health", get(health_handler))
        .with_state(state.clone());
    let invite = creds.invite_for(bound).map_err(redact_invite_error)?;
    let short_code = creds.short_code().to_string();
    let acceptor = TlsAcceptor::from(creds.server_config());
    // `from_std` requires nonblocking mode; route constructors already
    // return it so, but enforce defensively (idempotent, no behavior change
    // on macOS/Windows helpers).
    let _ = listener.set_nonblocking(true);
    let inner = TcpListener::from_std(listener)
        .map_err(|_| "p2p host: listener indisponível".to_string())?;
    let (completed_tx, completed_rx) = mpsc::channel::<CompletedTls>(MAX_TLS_HANDSHAKES);
    let tls_listener = TlsListener {
        inner,
        acceptor,
        handshakes: Arc::new(Semaphore::new(MAX_TLS_HANDSHAKES)),
        connections: Arc::new(Semaphore::new(MAX_CONNECTIONS)),
        tasks: JoinSet::new(),
        completed_tx,
        completed_rx,
    };
    Ok(serve_tls(
        router,
        bound.port(),
        invite,
        short_code,
        closing_tx,
        tls_listener,
        state,
        creator_token,
    ))
}

/// Serves an assembled WSS router on the TLS listener: the single shutdown
/// wiring site (graceful signal + serve-task abort via [`HostServer`]).
fn serve_tls(
    router: axum::Router,
    port: u16,
    invite: String,
    short_code: String,
    closing_tx: watch::Sender<bool>,
    tls_listener: TlsListener,
    shared: Shared,
    creator_token: String,
) -> HostServer {
    let (shutdown_tx, shutdown_rx) = tokio::sync::oneshot::channel::<()>();
    let task = tokio::spawn(async move {
        let _ = axum::serve(
            tls_listener,
            router.into_make_service_with_connect_info::<PeerAddr>(),
        )
        .with_graceful_shutdown(async move {
            let _ = shutdown_rx.await;
        })
        .await;
    });
    HostServer {
        port,
        invite,
        short_code,
        creator_token: Some(creator_token),
        shared,
        closing: Some(closing_tx),
        shutdown: Some(shutdown_tx),
        task,
    }
}

/// Starts the P2P signaling server (WSS only): the socket binds EXACTLY
/// `bind_ip:preferred_port` through the selected local route (no wildcard,
/// no ordinary default-route socket anywhere), falling back to
/// `(bind_ip, 0)` — same route + address, ephemeral port — when occupied.
/// The invite is minted for the actual bound address. Returns the server
/// (with the actual port + invite) or a redacted error; a failed create
/// leaves no side effects.
pub async fn start_server(
    room: &str,
    password_hash: &str,
    bind_ip: Ipv4Addr,
    preferred_port: u16,
) -> Result<HostServer, String> {
    // Route-pinned bind only: unsupported platforms (or an unassigned
    // address) fail typed here — never a raw fallback.
    let route =
        PrivateRoute::for_local(bind_ip).map_err(|_| "p2p host: sem rota local".to_string())?;
    let std_listener = match route.listen(preferred_port) {
        Ok(listener) => listener,
        // Occupied (or otherwise unbindable): same route + address, ephemeral
        // port — then an honest error. No scan; the actual port goes back to
        // the UI in `P2pHostInfo.port`, the invite carries it too.
        Err(_) => route
            .listen(0)
            .map_err(|_| "p2p host: porta indisponível".to_string())?,
    };
    start_server_with_listener(room, password_hash, bind_ip, std_listener)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nickname_and_password_rules_mirror_central() {
        assert!(validate_nickname("Ana").is_ok());
        assert!(validate_nickname("a").is_err());
        assert!(validate_nickname(&"x".repeat(25)).is_err());
        assert!(validate_nickname("a/b").is_err());
        assert!(validate_password("1234").is_ok());
        assert!(validate_password("abc").is_err());
        assert!(validate_password(&"x".repeat(65)).is_err());
        assert_eq!(normalize_room_name(None).unwrap(), None);
        assert_eq!(normalize_room_name(Some("  ")).unwrap(), None);
        assert_eq!(
            normalize_room_name(Some(" sala 1 ")).unwrap(),
            Some("sala 1".to_owned())
        );
        assert!(normalize_room_name(Some("a/b")).is_err());
        let code = generate_room_code();
        assert_eq!(code.len(), 6);
        assert!(code.bytes().all(|b| b.is_ascii_alphanumeric()));
        let id = generate_member_id();
        assert!(!id.is_empty());
    }

    #[test]
    fn password_hash_verifies_and_rejects() {
        let hash = hash_password("correct-horse").expect("hash");
        assert!(!hash.contains("correct-horse"));
        assert!(verify_password(&hash, "correct-horse"));
        assert!(!verify_password(&hash, "wrong"));
        assert!(!verify_password("not-a-hash", "correct-horse"));
        // Fresh salt per room: same password, different hash.
        let other = hash_password("correct-horse").expect("hash");
        assert_ne!(hash, other);
    }

    #[test]
    fn bind_ip_accepts_only_exact_unicast() {
        // Loopback test path + ordinary unicast (incl. overlay ranges).
        assert_eq!(
            validate_bind_ip("127.0.0.1").unwrap(),
            std::net::Ipv4Addr::LOCALHOST
        );
        assert!(validate_bind_ip("  192.168.1.20  ").is_ok());
        assert!(validate_bind_ip("25.10.0.5").is_ok()); // Hamachi 25/8
        assert!(validate_bind_ip("26.0.0.7").is_ok()); // Radmin 26/8
                                                       // Refusals: wildcard, multicast, broadcast, reserved, loopback≠.1.
        assert!(validate_bind_ip("0.0.0.0").is_err());
        assert!(validate_bind_ip("224.0.0.1").is_err());
        assert!(validate_bind_ip("255.255.255.255").is_err());
        assert!(validate_bind_ip("240.0.0.1").is_err());
        assert!(validate_bind_ip("127.0.0.2").is_err());
        // No hostnames, masks, ports, IPv6 or empties.
        assert!(validate_bind_ip("").is_err());
        assert!(validate_bind_ip("overlay.local").is_err());
        assert!(validate_bind_ip("10.0.0.5/24").is_err());
        assert!(validate_bind_ip("10.0.0.5:18790").is_err());
        assert!(validate_bind_ip("::1").is_err());
    }

    #[test]
    fn assignable_addresses_always_offer_loopback() {
        let addrs = list_assignable_addresses();
        assert!(!addrs.is_empty());
        for addr in &addrs {
            assert!(addr.ip.parse::<std::net::Ipv4Addr>().is_ok(), "{addr:?}");
            assert!(!addr.interface.trim().is_empty());
        }
        let last = addrs.last().expect("non-empty");
        assert_eq!(last.ip, "127.0.0.1");
        assert!(last.loopback);
    }

    #[tokio::test]
    async fn wss_server_mints_matching_invite() {
        use golive_core::room_invite::RoomInvite;
        // Ephemeral port keeps the test hermetic; the invite must parse and
        // name exactly the bound address (no wildcard, no DNS anywhere).
        let server = start_server(
            "sala-teste",
            "nao-um-hash-real",
            std::net::Ipv4Addr::LOCALHOST,
            0,
        )
        .await
        .expect("wss server starts");
        assert_ne!(server.port, 0);
        let invite = RoomInvite::parse(&server.invite).expect("own invite parses");
        assert_eq!(invite.host_ip(), std::net::Ipv4Addr::LOCALHOST);
        assert_eq!(invite.port(), server.port);
        assert_eq!(
            invite.socket_addr(),
            std::net::SocketAddrV4::new(std::net::Ipv4Addr::LOCALHOST, server.port)
        );
        server.stop();
    }

    #[test]
    fn prebound_listener_seam_guards_bind_ip() {
        // The route-pinned seam takes an already-bound std listener: a
        // listener bound to a DIFFERENT address than `bind_ip` is refused
        // before any credential is minted (exact invited identity).
        let foreign = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
        foreign
            .set_nonblocking(true)
            .expect("nonblocking for from_std");
        assert!(start_server_with_listener(
            "sala-teste",
            "nao-um-hash-real",
            std::net::Ipv4Addr::new(192, 0, 2, 1),
            foreign,
        )
        .is_err());
    }

    #[tokio::test]
    async fn verifier_parts_feed_core_hook() {
        use crate::private_net::PrivateRoute;
        // Same call shape as the Windows media branch: the route-selected
        // socket plus the platform verifier (if any) must satisfy the core
        // hook signature. Runs anywhere a local route exists; on macOS the
        // verifier is `None` and the standard socket path applies.
        let route = PrivateRoute::for_local(std::net::Ipv4Addr::LOCALHOST).expect("route");
        let (socket, verifier) = route
            .bind_media_socket()
            .expect("media socket")
            .into_parts();
        let guard = golive_core::media::GuardedUdp::from_std_with_receiver(socket, verifier)
            .expect("guard wraps parts");
        assert!(guard.local_ipv4().is_some());
    }

    /// Test-only room state: no network, no credentials minted. Starts
    /// committed (post-creator) so ordinary joins proceed; the adversarial
    /// test builds its own `Available` room.
    fn test_shared() -> (Shared, watch::Sender<bool>) {
        let (closing_tx, closing_rx) = watch::channel(false);
        (
            Shared {
                inner: Arc::new(Mutex::new(RoomInner {
                    room: "t".to_owned(),
                    members: HashMap::new(),
                    creator: CreatorSlot::Committed,
                })),
                password_hash: "x".to_owned(),
                closing: closing_rx,
                kdf: Arc::new(Semaphore::new(MAX_CONCURRENT_VERIFIES)),
            },
            closing_tx,
        )
    }

    /// Test-only room state with an `Available` creator slot holding `token`.
    fn test_shared_available(token: &str) -> (Shared, watch::Sender<bool>) {
        let (closing_tx, closing_rx) = watch::channel(false);
        (
            Shared {
                inner: Arc::new(Mutex::new(RoomInner {
                    room: "t".to_owned(),
                    members: HashMap::new(),
                    creator: CreatorSlot::Available(token.to_owned()),
                })),
                password_hash: "x".to_owned(),
                closing: closing_rx,
                kdf: Arc::new(Semaphore::new(MAX_CONCURRENT_VERIFIES)),
            },
            closing_tx,
        )
    }

    fn test_peer(port: u16) -> SocketAddr {
        SocketAddr::V4(std::net::SocketAddrV4::new(Ipv4Addr::LOCALHOST, port))
    }

    #[test]
    fn directed_frames_carry_exact_host_attribution() {
        // Watch/unwatch: exactly {t, from, to, from_ip} — no client field
        // can add, rename, or drop these (the client message is not input).
        let frame = directed_frame("watch", "m-alice", "m-bruno", Ipv4Addr::LOCALHOST, None);
        let value: serde_json::Value = serde_json::from_str(&frame).expect("json");
        let obj = value.as_object().expect("object");
        assert_eq!(obj.len(), 4);
        assert_eq!(obj["t"], "watch");
        assert_eq!(obj["from"], "m-alice");
        assert_eq!(obj["to"], "m-bruno");
        assert_eq!(obj["from_ip"], "127.0.0.1");
        // Signal: same + payload, still exactly five keys.
        let payload = serde_json::json!({"t": "offer", "sdp": "v=0"});
        let frame = directed_frame(
            "signal",
            "m-alice",
            "m-bruno",
            Ipv4Addr::new(25, 10, 0, 5),
            Some(payload.clone()),
        );
        let value: serde_json::Value = serde_json::from_str(&frame).expect("json");
        let obj = value.as_object().expect("object");
        assert_eq!(obj.len(), 5);
        assert_eq!(obj["t"], "signal");
        assert_eq!(obj["from_ip"], "25.10.0.5");
        assert_eq!(obj["payload"], payload);
        // The observed IP is the TCP peer's, never a spoofed client string:
        // there is no parameter for client input to flow through.
        assert_ne!(obj["from_ip"], "10.9.9.9");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 8)]
    async fn concurrent_joins_cannot_overfill() {
        // 24 simultaneous joins against an 8-slot room: the atomic
        // capacity+slot insert must admit exactly MAX_MEMBERS, whatever the
        // interleaving (a check-then-act gap would overfill flakily).
        let (shared, _closing) = test_shared();
        let shared = Arc::new(shared);
        let mut tasks = Vec::new();
        for index in 0..24u16 {
            let state = Arc::clone(&shared);
            tasks.push(tokio::spawn(async move {
                let (tx, _rx) = mpsc::channel::<String>(MAX_QUEUED_PER_MEMBER);
                let (close_tx, _close_rx) = watch::channel(false);
                state.insert_member(
                    format!("m-{index}"),
                    test_peer(5000 + index),
                    tx,
                    close_tx,
                    None,
                )
            }));
        }
        let mut admitted = 0;
        let mut refused = 0;
        for task in tasks {
            match task.await.expect("join task") {
                Ok(_) => admitted += 1,
                Err(_) => refused += 1,
            }
        }
        assert_eq!(admitted, MAX_MEMBERS);
        assert_eq!(refused, 24 - MAX_MEMBERS);
        assert_eq!(shared.inner.lock().unwrap().members.len(), MAX_MEMBERS);
    }

    #[tokio::test]
    async fn queued_overflow_disconnects_member() {
        // A slow member with a 2-deep outbox: three roster broadcasts queue
        // two, the third overflows → disconnect (removed + close signaled),
        // while a healthy member is untouched.
        let (shared, _closing) = test_shared();
        let (slow_tx, _slow_rx) = mpsc::channel::<String>(2);
        let (slow_close_tx, slow_close_rx) = watch::channel(false);
        let (slow_id, _) = shared
            .insert_member(
                "slow".to_owned(),
                test_peer(5001),
                slow_tx,
                slow_close_tx,
                None,
            )
            .expect("insert slow");
        let (fast_tx, mut fast_rx) = mpsc::channel::<String>(MAX_QUEUED_PER_MEMBER);
        let (fast_close_tx, fast_close_rx) = watch::channel(false);
        let (fast_id, _) = shared
            .insert_member(
                "fast".to_owned(),
                test_peer(5002),
                fast_tx,
                fast_close_tx,
                None,
            )
            .expect("insert fast");
        shared.broadcast_roster();
        shared.broadcast_roster();
        shared.broadcast_roster();
        let inner = shared.inner.lock().unwrap();
        assert!(!inner.members.contains_key(&slow_id));
        assert!(inner.members.contains_key(&fast_id));
        drop(inner);
        assert_eq!(*slow_close_rx.borrow(), true);
        assert_eq!(*fast_close_rx.borrow(), false);
        // The survivor still receives rosters on its live channel.
        assert!(fast_rx.try_recv().is_ok());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn guest_denied_and_stop_is_clean_without_creator() {
        use golive_core::room_invite::RoomInvite;
        use golive_core::signal::SignalClient;
        // Full loopback join attempt (TLS + KDF + atomic admit), then host
        // stop: with no creator committed, the guest must be refused with
        // the identical uniform `denied` (password knowledge alone opens
        // nothing), and the stop must complete promptly.
        let password = "correct-horse-1";
        let hash = hash_password(password).expect("hash");
        let server = start_server("sala-teste", &hash, Ipv4Addr::LOCALHOST, 0)
            .await
            .expect("start");
        let invite = RoomInvite::parse(&server.invite).expect("parse");
        let addr = SocketAddr::V4(std::net::SocketAddrV4::new(invite.host_ip(), invite.port()));
        // No creator token on a regular direct join: denied pre-commit even
        // with the right password (password knowledge alone opens nothing).
        let denied = tokio::task::spawn_blocking(move || {
            let stream = std::net::TcpStream::connect(addr).expect("dial");
            match SignalClient::connect_direct_invite_with_stream(
                &invite, "Guest", password, stream,
            ) {
                Err(golive_core::signal::SignalError::Denied(reason)) => reason,
                Err(other) => panic!("expected uniform denied, got {other:?}"),
                Ok(_) => panic!("pre-creator guest must not be admitted"),
            }
        })
        .await
        .expect("join task");
        assert_eq!(denied, "denied");
        // Host stop with no members is still clean and prompt.
        server.stop();
    }

    #[test]
    fn liveness_helper_bounds_silence() {
        // Valid protocol input counts; noise never does.
        assert!(is_liveness_frame(r#"{"t":"join","nickname":"a"}"#));
        assert!(is_liveness_frame(r#"{"t":"heartbeat"}"#));
        assert!(is_liveness_frame(r#"{"t":"signal","from":"a","to":"b"}"#));
        assert!(!is_liveness_frame("not json"));
        assert!(!is_liveness_frame("[1,2]"));
        assert!(!is_liveness_frame(r#"{"nope":1}"#));
        assert!(!is_liveness_frame(&"x".repeat(MAX_MESSAGE_BYTES + 1)));
        // Boundary: silent at exactly the budget, alive a hair before.
        let start = Instant::now();
        assert!(!liveness_expired(
            start,
            start + LIVENESS_TIMEOUT - Duration::from_millis(1)
        ));
        assert!(liveness_expired(start, start + LIVENESS_TIMEOUT));
        assert!(liveness_expired(
            start,
            start + LIVENESS_TIMEOUT + Duration::from_secs(1)
        ));
    }

    #[test]
    fn creator_token_is_fresh_hex_per_room() {
        let first = generate_creator_token();
        assert_eq!(first.len(), 64);
        assert!(first.bytes().all(|b| b.is_ascii_hexdigit()));
        let second = generate_creator_token();
        assert_eq!(second.len(), 64);
        assert_ne!(first, second);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn take_creator_token_is_one_use() {
        // The shell takes the token exactly once; nothing else exposes it.
        let mut server = start_server("sala-teste", "x", Ipv4Addr::LOCALHOST, 0)
            .await
            .expect("start");
        let token = server.take_creator_token().expect("first take");
        assert_eq!(token.len(), 64);
        assert!(token.bytes().all(|b| b.is_ascii_hexdigit()));
        assert!(server.take_creator_token().is_none());
        server.stop();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 8)]
    async fn creator_gate_admits_master_once_and_never_reopens() {
        // Adversarial lifecycle, all through the atomic insert (no sockets):
        // a matching-password guest is NOT enough pre-commit; the exact
        // token makes exactly one master even under a concurrent replay
        // storm; the replay cannot take admin or reopen the room afterwards.
        let token = generate_creator_token();
        let (shared, _closing) = test_shared_available(&token);
        let shared = Arc::new(shared);
        let peer = test_peer(5001);
        let channel = || {
            let (tx, _rx) = mpsc::channel::<String>(MAX_QUEUED_PER_MEMBER);
            let (close_tx, _close_rx) = watch::channel(false);
            (tx, close_tx)
        };
        // Pre-commit guest with the right password shape: denied, no slot.
        let (tx, close_tx) = channel();
        assert_eq!(
            shared.insert_member("guest".into(), peer, tx, close_tx, None),
            Err(InsertReject::NotCreator)
        );
        // Wrong token: denied identically.
        let (tx, close_tx) = channel();
        assert_eq!(
            shared.insert_member("guest".into(), peer, tx, close_tx, Some("nope")),
            Err(InsertReject::NotCreator)
        );
        assert!(shared.inner.lock().unwrap().members.is_empty());
        // Concurrent creator race: N identical claims, exactly one master.
        let mut racers = Vec::new();
        for index in 0..8u16 {
            let state = Arc::clone(&shared);
            let token = token.clone();
            racers.push(tokio::spawn(async move {
                let (tx, _rx) = mpsc::channel::<String>(MAX_QUEUED_PER_MEMBER);
                let (close_tx, _close_rx) = watch::channel(false);
                state.insert_member(
                    format!("creator-{index}"),
                    test_peer(5100 + index),
                    tx,
                    close_tx,
                    Some(&token),
                )
            }));
        }
        let mut masters = 0;
        let mut refused = 0;
        for racer in racers {
            match racer.await.expect("racer") {
                Ok(_) => masters += 1,
                Err(InsertReject::NotCreator) => refused += 1,
                Err(InsertReject::Full) => panic!("room cannot be full here"),
            }
        }
        assert_eq!(masters, 1, "exactly one master from a token race");
        assert_eq!(refused, 7);
        {
            let inner = shared.inner.lock().unwrap();
            assert_eq!(inner.members.len(), 1);
            assert_eq!(inner.members.values().filter(|m| m.master).count(), 1);
            assert_eq!(inner.creator, CreatorSlot::Committed);
        }
        // Post-commit the token is dead: replay is refused, not downgraded.
        let (tx, close_tx) = channel();
        assert_eq!(
            shared.insert_member("replay".into(), peer, tx, close_tx, Some(&token)),
            Err(InsertReject::NotCreator)
        );
        // Ordinary post-commit guest still joins (non-master).
        let (tx, close_tx) = channel();
        let (guest_id, _) = shared
            .insert_member("guest".into(), peer, tx, close_tx, None)
            .expect("post-commit guest joins");
        assert!(!shared.inner.lock().unwrap().members[&guest_id].master);
        // Master departure ends the room: guest drained, slot closed.
        let master_id = shared
            .inner
            .lock()
            .unwrap()
            .members
            .iter()
            .find(|(_, m)| m.master)
            .map(|(id, _)| id.clone())
            .expect("master present");
        assert!(shared.remove(&master_id));
        {
            let inner = shared.inner.lock().unwrap();
            assert!(inner.members.is_empty());
            assert_eq!(inner.creator, CreatorSlot::Closed);
        }
        // Closed room never reopens: neither token replay nor fresh guest.
        let (tx, close_tx) = channel();
        assert_eq!(
            shared.insert_member("replay".into(), peer, tx, close_tx, Some(&token)),
            Err(InsertReject::NotCreator)
        );
        let (tx, close_tx) = channel();
        assert_eq!(
            shared.insert_member("late".into(), peer, tx, close_tx, None),
            Err(InsertReject::NotCreator)
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn guest_before_creator_is_denied() {
        use golive_core::room_invite::RoomInvite;
        use golive_core::signal::SignalClient;
        // Password knowledge alone opens nothing pre-commit: a correct-password
        // guest join (no creator token) is refused with the identical uniform
        // `denied`, and authorizes zero ports.
        let password = "correct-horse-1";
        let hash = hash_password(password).expect("hash");
        let server = start_server("sala-teste", &hash, Ipv4Addr::LOCALHOST, 0)
            .await
            .expect("start");
        let invite = RoomInvite::parse(&server.invite).expect("parse");
        let addr = SocketAddr::V4(std::net::SocketAddrV4::new(invite.host_ip(), invite.port()));
        let denied = tokio::task::spawn_blocking(move || {
            let stream = std::net::TcpStream::connect(addr).expect("dial");
            match SignalClient::connect_direct_invite_with_stream(
                &invite, "Guest", password, stream,
            ) {
                Err(golive_core::signal::SignalError::Denied(reason)) => reason,
                Err(other) => panic!("expected uniform denied, got {other:?}"),
                Ok(_) => panic!("pre-creator guest must not be admitted"),
            }
        })
        .await
        .expect("join task");
        assert_eq!(denied, "denied");
        server.stop();
    }
}
