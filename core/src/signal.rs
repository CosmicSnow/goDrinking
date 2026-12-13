//! Signaling client for `server/` (PROTOCOL.md v1): REST join + WebSocket.
//!
//! Transport choices (documented, minimal deps):
//! - Blocking HTTP via `ureq` and a synchronous `tungstenite` socket owned
//!   by ONE thread. No async runtime in the core: the domain owner is
//!   already serialized, and threads + bounded channels fit it exactly.
//! - `ws://` uses `TcpStream::connect_timeout` + handshake, so a dead
//!   server fails fast. `wss://` goes through tungstenite's TLS path
//!   (rustls native roots) for the production rendezvous.
//! - Heartbeat every 10 s (server expects 30 s, expires at 5 min); reader
//!   answers server pings and quits promptly on shutdown.
//!
//! The client NEVER sends media: only intents (heartbeat, share flags,
//! watch, signal envelopes, leave). Passwords and tokens are accepted as
//! arguments but never logged; SDP/candidates only cross as opaque strings
//! inside validated envelopes.

use std::collections::VecDeque;
use std::net::{IpAddr, Ipv4Addr, SocketAddr, TcpStream, ToSocketAddrs};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

// ---------------------------------------------------------------------------
// Limits (mirror the contract)
// ---------------------------------------------------------------------------

/// Max envelope JSON: 64 KiB, like the server.
pub const MAX_MESSAGE_BYTES: usize = 64 * 1024;
/// Max candidate payload: 8 KiB, like the server.
pub const MAX_CANDIDATE_BYTES: usize = 8 * 1024;
/// Heartbeat cadence (server expects 30 s).
pub const HEARTBEAT_INTERVAL: Duration = Duration::from_secs(10);
/// Reader poll quantum so shutdown stays prompt.
const READ_TIMEOUT: Duration = Duration::from_secs(1);
/// Bounded inbox/outbox depth: backpressure instead of unbounded growth.
const CHANNEL_CAP: usize = 256;
const DIRECT_HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);
const DIRECT_LIVENESS_TIMEOUT: Duration = Duration::from_secs(60);

// ---------------------------------------------------------------------------
// Envelopes (exact server shapes)
// ---------------------------------------------------------------------------

/// Signal kind. `ice-complete` has a hyphen on the wire.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum EnvelopeKind {
    Offer,
    Answer,
    Candidate,
    #[serde(rename = "ice-complete")]
    IceComplete,
}

/// Versioned signal envelope. Unknown keys are rejected on parse, exactly
/// like the server rejects them on route.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Envelope {
    #[serde(rename = "type")]
    pub kind: EnvelopeKind,
    pub session: String,
    pub share: String,
    pub link: String,
    pub attempt: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sdp: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub candidate: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum EnvelopeError {
    Malformed(String),
    Stale { reason: &'static str },
    TooLarge,
    RelayRefused,
}

impl std::fmt::Display for EnvelopeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            EnvelopeError::Malformed(detail) => write!(f, "malformed envelope: {detail}"),
            EnvelopeError::Stale { reason } => write!(f, "stale envelope ({reason})"),
            EnvelopeError::TooLarge => write!(f, "envelope exceeds size limits"),
            EnvelopeError::RelayRefused => write!(f, "relay candidates are rejected (no TURN)"),
        }
    }
}

impl std::error::Error for EnvelopeError {}

fn valid_id(value: &str) -> bool {
    !value.is_empty() && value.len() <= 256
}

/// Shape + budget validation. Mirrors the server rules so malformed or
/// over-budget payloads never reach the wire (defense in depth; the server
/// validates too).
pub fn check_envelope(envelope: &Envelope) -> Result<(), EnvelopeError> {
    for id in [
        &envelope.session,
        &envelope.share,
        &envelope.link,
        &envelope.attempt,
    ] {
        if !valid_id(id) {
            return Err(EnvelopeError::Malformed("bad id".into()));
        }
    }
    match envelope.kind {
        EnvelopeKind::Offer | EnvelopeKind::Answer => match &envelope.sdp {
            Some(sdp) if !sdp.is_empty() && sdp.len() <= MAX_MESSAGE_BYTES => Ok(()),
            _ => Err(EnvelopeError::Malformed(
                "offer/answer requires a bounded sdp".into(),
            )),
        },
        EnvelopeKind::Candidate => match &envelope.candidate {
            Some(candidate) if !candidate.is_empty() && candidate.len() <= MAX_CANDIDATE_BYTES => {
                if candidate.to_ascii_lowercase().contains("typ relay") {
                    return Err(EnvelopeError::RelayRefused);
                }
                Ok(())
            }
            _ => Err(EnvelopeError::Malformed(
                "candidate requires a bounded payload".into(),
            )),
        },
        EnvelopeKind::IceComplete => Ok(()),
    }
}

/// Parse + validate one envelope value (already size-checked by the caller).
pub fn parse_envelope(raw: &serde_json::Value) -> Result<Envelope, EnvelopeError> {
    let envelope: Envelope =
        serde_json::from_value(raw.clone()).map_err(|e| EnvelopeError::Malformed(e.to_string()))?;
    check_envelope(&envelope)?;
    Ok(envelope)
}

/// Attempt check: true only when all four ids equal the link's current
/// fence. False means stale — discard with no lifecycle effect.
pub fn envelope_is_current(
    envelope: &Envelope,
    session: &str,
    share: &str,
    link: &str,
    attempt: &str,
) -> bool {
    envelope.session == session
        && envelope.share == share
        && envelope.link == link
        && envelope.attempt == attempt
}

// ---------------------------------------------------------------------------
// Roster + inbox types
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MemberEntry {
    pub id: String,
    pub nickname: String,
    pub master: bool,
    pub share: bool,
}

#[derive(Clone, Debug, Default)]
pub struct RosterState {
    pub entries: Vec<MemberEntry>,
    pub master: Option<String>,
    pub self_id: String,
    pub admitted: bool,
}

#[derive(Clone, Debug)]
pub enum Incoming {
    Admitted {
        member_id: String,
    },
    Pending,
    Roster,
    Signal {
        from: String,
        to: String,
        payload: Envelope,
    },
    Watch {
        from: String,
    },
    Unwatch {
        from: String,
    },
    Kicked,
    Gone,
    DirectWatch {
        from: String,
        to: String,
        from_ip: Ipv4Addr,
    },
    DirectUnwatch {
        from: String,
        to: String,
        from_ip: Ipv4Addr,
    },
    DirectSignal {
        from: String,
        to: String,
        from_ip: Ipv4Addr,
        payload: Envelope,
    },
    DirectTerminated,
}

#[derive(Clone, Debug)]
enum Outgoing {
    AnnounceShare(bool),
    Watch { to: String, start: bool },
    Signal { to: String, payload: Envelope },
    Close,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SignalError {
    Http(String),
    Ws(String),
    Denied(String),
    Closed,
}

impl std::fmt::Display for SignalError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            SignalError::Http(detail) => write!(f, "rendezvous http: {detail}"),
            SignalError::Ws(detail) => write!(f, "rendezvous ws: {detail}"),
            SignalError::Denied(detail) => write!(f, "denied: {detail}"),
            SignalError::Closed => write!(f, "signaling closed"),
        }
    }
}

impl std::error::Error for SignalError {}

// ---------------------------------------------------------------------------
// REST (blocking, bounded)
// ---------------------------------------------------------------------------

fn http_post(
    base: &str,
    path: &str,
    body: serde_json::Value,
) -> Result<serde_json::Value, SignalError> {
    let agent = ureq::Agent::new_with_defaults();
    let url = format!("{}{}", base.trim_end_matches('/'), path);
    let body_len = body.to_string().len();
    if body_len > MAX_MESSAGE_BYTES {
        return Err(SignalError::Http("request too large".into()));
    }
    let mut response = agent
        .post(&url)
        .send_json(body)
        .map_err(|e| SignalError::Http(e.to_string()))?;
    let status = response.status();
    let json: serde_json::Value = response
        .body_mut()
        .read_json()
        .map_err(|e| SignalError::Http(e.to_string()))?;
    if !(200..300).contains(&status.as_u16()) {
        let reason = json
            .get("error")
            .and_then(|e| e.as_str())
            .unwrap_or("denied");
        return Err(SignalError::Denied(reason.to_owned()));
    }
    if json.get("ok") != Some(&serde_json::Value::Bool(true)) {
        return Err(SignalError::Denied("not ok".into()));
    }
    Ok(json)
}

fn str_field(json: &serde_json::Value, key: &str) -> Result<String, SignalError> {
    json.get(key)
        .and_then(|v| v.as_str())
        .map(str::to_owned)
        .ok_or_else(|| SignalError::Http(format!("missing field {key}")))
}

// ---------------------------------------------------------------------------
// Client
// ---------------------------------------------------------------------------

/// Live signaling connection: one WS thread, heartbeat, bounded inbox.
/// Tokens/passwords live here but are never logged.
pub struct SignalClient {
    member_id: String,
    code: String,
    tx: mpsc::SyncSender<Outgoing>,
    inbox: Arc<Mutex<VecDeque<Incoming>>>,
    roster: Arc<Mutex<RosterState>>,
    shutdown: Arc<AtomicBool>,
    worker: Option<JoinHandle<()>>,
    base: String,
    token: String,
    /// Local address of the direct (P2P) TCP leg, when this client was built
    /// by `connect_direct_invite_with_stream`. Preparatory seam only: stored, never sent
    /// (not roster, not envelopes) until a coordinated ABI lands.
    direct_local: Option<SocketAddr>,
}

/// Bounds a blocking handshake across all TLS/WS/admission reads. A cloned
/// socket is shut down at the deadline; Drop cancels and joins the timer.
struct DirectDeadline {
    cancel: Arc<(Mutex<bool>, std::sync::Condvar)>,
    worker: Option<JoinHandle<()>>,
}

impl DirectDeadline {
    fn new(stream: &TcpStream, timeout: Duration) -> std::io::Result<Self> {
        let watchdog_stream = stream.try_clone()?;
        let cancel = Arc::new((Mutex::new(false), std::sync::Condvar::new()));
        let watchdog_cancel = cancel.clone();
        let worker = thread::Builder::new()
            .name("golive-direct-deadline".into())
            .spawn(move || {
                let (lock, wake) = &*watchdog_cancel;
                let Ok(done) = lock.lock() else { return };
                let Ok((done, timeout)) = wake.wait_timeout_while(done, timeout, |done| !*done)
                else {
                    return;
                };
                if !*done && timeout.timed_out() {
                    let _ = watchdog_stream.shutdown(std::net::Shutdown::Both);
                }
            })?;
        Ok(Self {
            cancel,
            worker: Some(worker),
        })
    }
}

impl Drop for DirectDeadline {
    fn drop(&mut self) {
        if let Ok(mut done) = self.cancel.0.lock() {
            *done = true;
            self.cancel.1.notify_all();
        }
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

impl SignalClient {
    /// Host path: create the room, then connect.
    pub fn create_room(
        base: &str,
        nickname: &str,
        password: &str,
        admission: bool,
    ) -> Result<Self, SignalError> {
        let json = http_post(
            base,
            "/v1/rooms",
            serde_json::json!({
                "nickname": nickname,
                "password": password,
                "admission": admission,
            }),
        )?;
        let code = str_field(&json, "code")?;
        let member_id = str_field(&json, "memberId")?;
        let token = str_field(&json, "token")?;
        Self::connect(base, code, member_id, token)
    }

    /// Viewer path: join by code, then connect.
    pub fn join_room(
        base: &str,
        code: &str,
        nickname: &str,
        password: &str,
    ) -> Result<Self, SignalError> {
        let json = http_post(
            base,
            &format!("/v1/rooms/{code}/join"),
            serde_json::json!({ "nickname": nickname, "password": password }),
        )?;
        let member_id = str_field(&json, "memberId")?;
        let token = str_field(&json, "token")?;
        Self::connect(base, code.to_owned(), member_id, token)
    }

    fn connect(
        base: &str,
        code: String,
        member_id: String,
        token: String,
    ) -> Result<Self, SignalError> {
        let base = base.trim_end_matches('/').to_owned();
        let ws_url = if let Some(rest) = base.strip_prefix("https://") {
            format!("wss://{rest}/?token={token}")
        } else if let Some(rest) = base.strip_prefix("http://") {
            format!("ws://{rest}/?token={token}")
        } else {
            return Err(SignalError::Ws("bad base url".into()));
        };
        // One socket type on both paths: plain TCP is wrapped so ws and wss
        // share the worker. TCP connects are bounded; the read timeout keeps
        // shutdown prompt on both (TLS included, via the inner socket).
        let socket = if ws_url.starts_with("ws://") {
            let host_port = ws_url
                .strip_prefix("ws://")
                .and_then(|rest| rest.split(['/', '?']).next())
                .ok_or_else(|| SignalError::Ws("bad ws url".into()))?;
            let addr: SocketAddr = host_port
                .to_socket_addrs()
                .map_err(|e| SignalError::Ws(e.to_string()))?
                .next()
                .ok_or_else(|| SignalError::Ws("unresolvable host".into()))?;
            let stream = TcpStream::connect_timeout(&addr, Duration::from_secs(8))
                .map_err(|e| SignalError::Ws(e.to_string()))?;
            stream
                .set_read_timeout(Some(READ_TIMEOUT))
                .map_err(|e| SignalError::Ws(e.to_string()))?;
            let (socket, _) = tungstenite::client::client(
                &ws_url[..],
                tungstenite::stream::MaybeTlsStream::Plain(stream),
            )
            .map_err(|e| SignalError::Ws(e.to_string()))?;
            socket
        } else {
            let (mut socket, _) =
                tungstenite::connect(&ws_url).map_err(|e| SignalError::Ws(e.to_string()))?;
            match socket.get_mut() {
                tungstenite::stream::MaybeTlsStream::Plain(stream) => stream
                    .set_read_timeout(Some(READ_TIMEOUT))
                    .map_err(|e| SignalError::Ws(e.to_string()))?,
                tungstenite::stream::MaybeTlsStream::Rustls(stream) => stream
                    .sock
                    .set_read_timeout(Some(READ_TIMEOUT))
                    .map_err(|e| SignalError::Ws(e.to_string()))?,
                _ => {}
            }
            socket
        };

        Self::spawn_from_socket(socket, base, code, member_id, token)
    }

    /// P2P direct path (WSS only): joins over an ALREADY-CONNECTED TCP
    /// stream — the seam for OS route-pinned sockets (e.g. from
    /// `connect_tcp(&route, remote, timeout)`) — with no REST and no central
    /// token. There is deliberately NO dialing constructor here: callers
    /// must pass a route-selected stream, never an ordinary default-route
    /// socket. Trust comes EXCLUSIVELY from the invite CA
    /// ([`RoomInvite::client_connection`]: IP-SAN server name, fresh
    /// per-invite root store — no custom verifier, no system roots, no DNS).
    /// TLS and the WS handshake complete BEFORE the room password is sent;
    /// the first WS message is then `{"t":"join","nickname":..,"password":..}`,
    /// and the host replies `{"t":"admitted","member_id":..,"room":..}` (or
    /// an error + close). Afterwards the pump protocol is identical (same
    /// inbox, roster, envelopes, watch/share intents).
    ///
    /// Passwords cross only inside the post-TLS join message and are never
    /// logged. All transport failures map to redacted fixed strings (never
    /// endpoints, TLS details, or invite material). A 2 s read timeout is
    /// applied to the stream here, so a stalled peer surfaces as a redacted
    /// timeout, never a hang. No OS or route code lives here: the caller
    /// owns interface selection and dialing.
    pub fn connect_direct_invite_with_stream(
        invite: &super::room_invite::RoomInvite,
        nickname: &str,
        password: &str,
        stream: TcpStream,
    ) -> Result<Self, SignalError> {
        Self::connect_direct_stream(invite, nickname, password, None, stream)
    }

    /// Creator-only direct join using a one-use reservation secret from the
    /// app/server lane. The secret is sent only in the post-private-TLS join
    /// frame and is never retained on the client or invite.
    pub fn connect_direct_creator_with_stream(
        invite: &super::room_invite::RoomInvite,
        nickname: &str,
        password: &str,
        creator_token: &str,
        stream: TcpStream,
    ) -> Result<Self, SignalError> {
        if !valid_creator_token(creator_token) {
            return Err(SignalError::Denied("invalid".into()));
        }
        Self::connect_direct_stream(invite, nickname, password, Some(creator_token), stream)
    }

    /// Guest path for an explicitly selected direct endpoint. The caller must
    /// supply the already-connected, route-guarded stream; this method never
    /// resolves or dials an address. The short code authenticates the room CA
    /// during TLS, before any WebSocket upgrade or join credentials are sent.
    pub fn connect_direct_guest_with_stream(
        endpoint: std::net::SocketAddrV4,
        code: super::room_invite::RoomShortCode,
        nickname: &str,
        password: &str,
        stream: TcpStream,
    ) -> Result<Self, SignalError> {
        let client_conn = super::room_invite::short_code_client_connection(endpoint, code)
            .map_err(|_| SignalError::Ws("p2p tls failed".into()))?;
        Self::connect_direct_verified_stream(
            endpoint,
            nickname,
            password,
            None,
            client_conn,
            stream,
        )
    }

    fn connect_direct_stream(
        invite: &super::room_invite::RoomInvite,
        nickname: &str,
        password: &str,
        creator_token: Option<&str>,
        stream: TcpStream,
    ) -> Result<Self, SignalError> {
        let client_conn = invite
            .client_connection()
            .map_err(|e| SignalError::Ws(e.to_string()))?;
        Self::connect_direct_verified_stream(
            invite.socket_addr(),
            nickname,
            password,
            creator_token,
            client_conn,
            stream,
        )
    }

    fn connect_direct_verified_stream(
        endpoint: std::net::SocketAddrV4,
        nickname: &str,
        password: &str,
        creator_token: Option<&str>,
        client_conn: rustls::ClientConnection,
        stream: TcpStream,
    ) -> Result<Self, SignalError> {
        // Preparatory seam: the local address of this direct leg, exposed
        // via `direct_local_addr` (stored only — never in the roster or any
        // envelope until a coordinated ABI lands).
        let local = stream.local_addr().ok();
        stream
            .set_read_timeout(Some(Duration::from_secs(2)))
            .map_err(|_| SignalError::Ws("p2p unreachable".into()))?;
        stream
            .set_write_timeout(Some(Duration::from_secs(2)))
            .map_err(|_| SignalError::Ws("p2p unreachable".into()))?;
        let expected_peer: SocketAddr = endpoint.into();
        let observed_peer = stream
            .peer_addr()
            .map_err(|_| SignalError::Ws("p2p unreachable".into()))?;
        if observed_peer != expected_peer {
            return Err(SignalError::Ws("p2p peer mismatch".into()));
        }
        let _absolute_deadline = DirectDeadline::new(&stream, DIRECT_HANDSHAKE_TIMEOUT)
            .map_err(|_| SignalError::Ws("p2p unreachable".into()))?;
        // Exclusive-trust TLS: the handshake validates chain + IP SAN + time
        // against the invite CA or short-code CA only. `complete_io` drives it
        // to completion before constructing the WebSocket client.
        let mut tls = rustls::StreamOwned::new(client_conn, stream);
        tls.conn
            .complete_io(&mut tls.sock)
            .map_err(|e| match e.kind() {
                std::io::ErrorKind::TimedOut | std::io::ErrorKind::WouldBlock => {
                    SignalError::Ws("p2p tls timeout".into())
                }
                _ => SignalError::Ws("p2p tls failed".into()),
            })?;
        if tls.conn.is_handshaking() {
            return Err(SignalError::Ws("p2p tls failed".into()));
        }
        let url = format!("wss://{}:{}/ws", endpoint.ip(), endpoint.port());
        let mut config = tungstenite::protocol::WebSocketConfig::default();
        config.read_buffer_size = 8 * 1024;
        config.write_buffer_size = 8 * 1024;
        config.max_write_buffer_size = 64 * 1024 + 8 * 1024;
        config.max_message_size = Some(MAX_MESSAGE_BYTES);
        config.max_frame_size = Some(MAX_MESSAGE_BYTES);
        let (mut socket, _) = tungstenite::client::client_with_config(
            &url[..],
            tungstenite::stream::MaybeTlsStream::Rustls(tls),
            Some(config),
        )
        .map_err(|_| SignalError::Ws("p2p ws failed".into()))?;
        // Join handshake (bounded): the host answers admitted or an error.
        let join = direct_join_message(nickname, password, creator_token);
        use tungstenite::Message;
        socket
            .send(Message::Text(join.to_string().into()))
            .map_err(|_| SignalError::Ws("p2p ws failed".into()))?;
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        let (member_id, room) = loop {
            if std::time::Instant::now() >= deadline {
                return Err(SignalError::Ws("p2p join timeout".into()));
            }
            match socket.read() {
                Ok(Message::Text(text)) => {
                    if text.len() > MAX_MESSAGE_BYTES {
                        continue;
                    }
                    let Ok(msg) = serde_json::from_str::<serde_json::Value>(&text) else {
                        continue;
                    };
                    match msg.get("t").and_then(|t| t.as_str()) {
                        Some("admitted") => {
                            let id = msg
                                .get("member_id")
                                .and_then(|v| v.as_str())
                                .ok_or_else(|| SignalError::Ws("p2p refused".into()))?;
                            let room = msg
                                .get("room")
                                .and_then(|v| v.as_str())
                                .unwrap_or("p2p")
                                .to_owned();
                            break (id.to_owned(), room);
                        }
                        Some("error") => {
                            // Server-side tokens only (`denied`/`invalid`/
                            // `full`); anything else collapses to refused.
                            let reason = msg
                                .get("error")
                                .and_then(|v| v.as_str())
                                .unwrap_or("denied");
                            return Err(SignalError::Denied(direct_denial_reason(reason).into()));
                        }
                        _ => continue,
                    }
                }
                Ok(Message::Ping(data)) => {
                    let _ = socket.send(Message::Pong(data));
                }
                Ok(_) => continue,
                Err(tungstenite::Error::Io(error))
                    if error.kind() == std::io::ErrorKind::WouldBlock
                        || error.kind() == std::io::ErrorKind::TimedOut =>
                {
                    continue;
                }
                Err(_) => return Err(SignalError::Ws("p2p ws failed".into())),
            }
        };
        // An empty base disables the REST leave (P2P leaves over WS close).
        let mut this = Self::spawn_from_socket_mode(
            socket,
            String::new(),
            room,
            member_id,
            String::new(),
            true,
        )?;
        this.direct_local = local;
        Ok(this)
    }

    fn spawn_from_socket(
        socket: tungstenite::WebSocket<tungstenite::stream::MaybeTlsStream<TcpStream>>,
        base: String,
        code: String,
        member_id: String,
        token: String,
    ) -> Result<Self, SignalError> {
        Self::spawn_from_socket_mode(socket, base, code, member_id, token, false)
    }

    fn spawn_from_socket_mode(
        socket: tungstenite::WebSocket<tungstenite::stream::MaybeTlsStream<TcpStream>>,
        base: String,
        code: String,
        member_id: String,
        token: String,
        direct: bool,
    ) -> Result<Self, SignalError> {
        let (tx, rx) = mpsc::sync_channel::<Outgoing>(CHANNEL_CAP);
        let inbox = Arc::new(Mutex::new(VecDeque::new()));
        let roster = Arc::new(Mutex::new(RosterState {
            self_id: member_id.clone(),
            ..Default::default()
        }));
        let shutdown = Arc::new(AtomicBool::new(false));
        let worker = {
            let inbox = Arc::clone(&inbox);
            let roster = Arc::clone(&roster);
            let shutdown = Arc::clone(&shutdown);
            thread::Builder::new()
                .name("golive-signal".into())
                .spawn(move || {
                    socket_loop(socket, rx, inbox, roster, &shutdown, direct);
                })
                .map_err(|e| SignalError::Ws(e.to_string()))?
        };
        Ok(Self {
            member_id,
            code,
            tx,
            inbox,
            roster,
            shutdown,
            worker: Some(worker),
            base,
            token,
            direct_local: None,
        })
    }

    /// Local socket address of the direct (P2P) TCP leg (`None` for central
    /// rooms). Preparatory seam: observational only, never on the wire.
    pub fn direct_local_addr(&self) -> Option<SocketAddr> {
        self.direct_local
    }

    pub fn member_id(&self) -> &str {
        &self.member_id
    }

    pub fn code(&self) -> &str {
        &self.code
    }

    pub fn roster(&self) -> RosterState {
        self.roster.lock().map(|r| r.clone()).unwrap_or_default()
    }

    /// Compatibility stub. Use `from_ip` from the exact directed event;
    /// cached member addresses are not authentication.
    #[deprecated(note = "use from_ip on the exact DirectSignal/DirectWatch event")]
    pub fn direct_peer_ip(&self, member_id: &str) -> Option<IpAddr> {
        let _ = member_id;
        None
    }

    /// Drains the inbox (non-blocking). The owner/media pump calls this.
    pub fn drain(&self) -> Vec<Incoming> {
        self.inbox
            .lock()
            .map(|mut inbox| inbox.drain(..).collect())
            .unwrap_or_default()
    }

    fn send(&self, msg: Outgoing) -> Result<(), SignalError> {
        self.tx.try_send(msg).map_err(|_| SignalError::Closed)
    }

    pub fn announce_share(&self, live: bool) -> Result<(), SignalError> {
        self.send(Outgoing::AnnounceShare(live))
    }

    pub fn watch(&self, to: &str, start: bool) -> Result<(), SignalError> {
        self.send(Outgoing::Watch {
            to: to.to_owned(),
            start,
        })
    }

    pub fn send_signal(&self, to: &str, payload: &Envelope) -> Result<(), SignalError> {
        check_envelope(payload).map_err(|e| SignalError::Ws(e.to_string()))?;
        self.send(Outgoing::Signal {
            to: to.to_owned(),
            payload: payload.clone(),
        })
    }

    /// Best-effort leave (REST) + socket close. Never fails loudly.
    /// P2P direct clients have no REST base: leave is WS close only.
    pub fn leave(&self) {
        if !self.base.is_empty() {
            let _ = http_post(
                &self.base,
                &format!("/v1/rooms/{}/leave", self.code),
                serde_json::json!({ "token": self.token }),
            );
        }
        let _ = self.send(Outgoing::Close);
    }

    pub fn shutdown(&mut self) {
        self.leave();
        self.shutdown.store(true, Ordering::Release);
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

fn direct_denial_reason(reason: &str) -> &'static str {
    match reason {
        "denied" => "denied",
        "invalid" => "invalid",
        "full" => "full",
        _ => "denied",
    }
}

fn valid_creator_token(token: &str) -> bool {
    token.len() == 64
        && token
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

fn direct_join_message(
    nickname: &str,
    password: &str,
    creator_token: Option<&str>,
) -> serde_json::Value {
    let mut join = serde_json::json!({
        "t": "join",
        "nickname": nickname,
        "password": password,
    });
    if let Some(token) = creator_token {
        join["creator_token"] = serde_json::Value::String(token.to_owned());
    }
    join
}

fn direct_liveness_expired(last_valid: std::time::Instant, now: std::time::Instant) -> bool {
    now.saturating_duration_since(last_valid) >= DIRECT_LIVENESS_TIMEOUT
}

impl Drop for SignalClient {
    fn drop(&mut self) {
        self.shutdown();
    }
}

fn push_inbox(inbox: &Arc<Mutex<VecDeque<Incoming>>>, msg: Incoming) {
    if let Ok(mut queue) = inbox.lock() {
        if matches!(msg, Incoming::DirectTerminated) {
            // Terminal state must survive a full inbox; evict any ordinary
            // queued item and avoid duplicate terminal notifications.
            queue.retain(|item| !matches!(item, Incoming::DirectTerminated));
            while queue.len() >= CHANNEL_CAP {
                queue.pop_front();
            }
            queue.push_back(msg);
            return;
        }
        if queue.len() >= CHANNEL_CAP {
            queue.pop_front();
        }
        queue.push_back(msg);
    }
}

fn apply_server_message(
    text: &str,
    inbox: &Arc<Mutex<VecDeque<Incoming>>>,
    roster: &Arc<Mutex<RosterState>>,
) {
    if text.len() > MAX_MESSAGE_BYTES {
        return;
    }
    let Ok(msg) = serde_json::from_str::<serde_json::Value>(text) else {
        return;
    };
    let Some(kind) = msg.get("t").and_then(|t| t.as_str()) else {
        return;
    };
    match kind {
        "admitted" => {
            if let Some(id) = msg.get("member_id").and_then(|v| v.as_str()) {
                if let Ok(mut state) = roster.lock() {
                    state.admitted = true;
                }
                push_inbox(
                    inbox,
                    Incoming::Admitted {
                        member_id: id.to_owned(),
                    },
                );
            }
        }
        "pending" => {
            push_inbox(inbox, Incoming::Pending);
        }
        "roster" => {
            let entries = msg
                .get("entries")
                .and_then(|v| v.as_array())
                .map(|list| {
                    list.iter()
                        .filter_map(|entry| {
                            Some(MemberEntry {
                                id: entry.get("id")?.as_str()?.to_owned(),
                                nickname: entry.get("nickname")?.as_str().unwrap_or("").to_owned(),
                                master: entry
                                    .get("master")
                                    .and_then(|v| v.as_bool())
                                    .unwrap_or(false),
                                share: entry
                                    .get("share")
                                    .and_then(|v| v.as_bool())
                                    .unwrap_or(false),
                            })
                        })
                        .collect::<Vec<_>>()
                })
                .unwrap_or_default();
            let master = msg
                .get("master_id")
                .and_then(|v| v.as_str())
                .map(str::to_owned);
            if let Ok(mut state) = roster.lock() {
                state.entries = entries;
                state.master = master;
            }
            push_inbox(inbox, Incoming::Roster);
        }
        "signal" => {
            let from = msg.get("from").and_then(|v| v.as_str()).unwrap_or("");
            let to = msg.get("to").and_then(|v| v.as_str()).unwrap_or("");
            if let Some(raw) = msg.get("payload") {
                if let Ok(payload) = parse_envelope(raw) {
                    push_inbox(
                        inbox,
                        Incoming::Signal {
                            from: from.to_owned(),
                            to: to.to_owned(),
                            payload,
                        },
                    );
                }
            }
        }
        "watch" => {
            if let Some(from) = msg.get("from").and_then(|v| v.as_str()) {
                push_inbox(
                    inbox,
                    Incoming::Watch {
                        from: from.to_owned(),
                    },
                );
            }
        }
        "unwatch" => {
            if let Some(from) = msg.get("from").and_then(|v| v.as_str()) {
                push_inbox(
                    inbox,
                    Incoming::Unwatch {
                        from: from.to_owned(),
                    },
                );
            }
        }
        "kicked" => push_inbox(inbox, Incoming::Kicked),
        "gone" => push_inbox(inbox, Incoming::Gone),
        _ => {}
    }
}

/// Parse one server frame in direct mode. The server attests `from_ip` from
/// observed TCP state; the central path intentionally keeps its legacy parser.
fn apply_direct_message(
    text: &str,
    self_id: &str,
    inbox: &Arc<Mutex<VecDeque<Incoming>>>,
    roster: &Arc<Mutex<RosterState>>,
) -> bool {
    if text.len() > MAX_MESSAGE_BYTES {
        return false;
    }
    let Ok(msg) = serde_json::from_str::<serde_json::Value>(text) else {
        return false;
    };
    let Some(kind) = msg.get("t").and_then(|value| value.as_str()) else {
        return false;
    };
    if kind == "heartbeat" {
        return true;
    }
    if kind == "roster" {
        let Some(entries) = msg.get("entries").and_then(|value| value.as_array()) else {
            return false;
        };
        let entries: Vec<MemberEntry> = entries
            .iter()
            .filter_map(|entry| {
                Some(MemberEntry {
                    id: entry.get("id")?.as_str()?.to_owned(),
                    nickname: entry.get("nickname")?.as_str()?.to_owned(),
                    master: entry.get("master")?.as_bool()?,
                    share: entry.get("share")?.as_bool()?,
                })
            })
            .collect();
        let Some(master) = msg.get("master_id").and_then(|value| value.as_str()) else {
            return false;
        };
        if !entries.iter().any(|entry| entry.id == self_id) {
            return false;
        }
        if let Ok(mut state) = roster.lock() {
            state.entries = entries;
            state.master = (!master.is_empty()).then(|| master.to_owned());
            state.admitted = true;
        } else {
            return false;
        }
        push_inbox(inbox, Incoming::Roster);
        return true;
    }
    let (Some(from), Some(to), Some(from_ip)) = (
        msg.get("from").and_then(|v| v.as_str()),
        msg.get("to").and_then(|v| v.as_str()),
        msg.get("from_ip")
            .and_then(|v| v.as_str())
            .and_then(|v| v.parse::<Ipv4Addr>().ok()),
    ) else {
        return false;
    };
    if to != self_id || from.is_empty() || from.len() > 256 {
        return false;
    }
    match kind {
        "watch" => {
            push_inbox(
                inbox,
                Incoming::DirectWatch {
                    from: from.to_owned(),
                    to: to.to_owned(),
                    from_ip,
                },
            );
            true
        }
        "unwatch" => {
            push_inbox(
                inbox,
                Incoming::DirectUnwatch {
                    from: from.to_owned(),
                    to: to.to_owned(),
                    from_ip,
                },
            );
            true
        }
        "signal" | "offer" | "answer" | "candidate" | "ice-complete" => {
            let Some(raw) = msg.get("payload") else {
                return false;
            };
            let Ok(payload) = parse_envelope(raw) else {
                return false;
            };
            if kind != "signal"
                && payload.kind
                    != match kind {
                        "offer" => EnvelopeKind::Offer,
                        "answer" => EnvelopeKind::Answer,
                        "candidate" => EnvelopeKind::Candidate,
                        _ => EnvelopeKind::IceComplete,
                    }
            {
                return false;
            }
            push_inbox(
                inbox,
                Incoming::DirectSignal {
                    from: from.to_owned(),
                    to: to.to_owned(),
                    from_ip,
                    payload,
                },
            );
            true
        }
        _ => false,
    }
}

fn send_json(
    socket: &mut tungstenite::WebSocket<tungstenite::stream::MaybeTlsStream<TcpStream>>,
    value: serde_json::Value,
) -> std::io::Result<()> {
    use tungstenite::Message;
    let broken =
        |e: tungstenite::Error| std::io::Error::new(std::io::ErrorKind::BrokenPipe, e.to_string());
    socket
        .send(Message::Text(value.to_string().into()))
        .map_err(broken)?;
    socket.flush().map_err(broken)
}

fn socket_loop(
    mut socket: tungstenite::WebSocket<tungstenite::stream::MaybeTlsStream<TcpStream>>,
    rx: mpsc::Receiver<Outgoing>,
    inbox: Arc<Mutex<VecDeque<Incoming>>>,
    roster: Arc<Mutex<RosterState>>,
    shutdown: &AtomicBool,
    direct: bool,
) {
    use tungstenite::Message;
    let mut direct_terminated = false;
    let mut last_direct_valid = std::time::Instant::now();
    let mut last_heartbeat = std::time::Instant::now()
        .checked_sub(HEARTBEAT_INTERVAL)
        .unwrap_or_else(std::time::Instant::now);
    loop {
        if shutdown.load(Ordering::Acquire) {
            break;
        }
        if direct && direct_liveness_expired(last_direct_valid, std::time::Instant::now()) {
            push_inbox(&inbox, Incoming::DirectTerminated);
            let _ = socket.close(None);
            return;
        }
        // Outbound (non-blocking drain).
        for _ in 0..16 {
            let Ok(msg) = rx.try_recv() else { break };
            // No farewell payload: the protocol has no such message (leave
            // already went out over REST). Just close.
            if matches!(msg, Outgoing::Close) {
                let _ = socket.close(None);
                return;
            }
            let value = match msg {
                Outgoing::AnnounceShare(true) => serde_json::json!({ "t": "announce-share" }),
                Outgoing::AnnounceShare(false) => serde_json::json!({ "t": "stop-share" }),
                Outgoing::Watch { to, start } => serde_json::json!({
                    "t": if start { "watch" } else { "unwatch" },
                    "to": to,
                }),
                Outgoing::Signal { to, payload } => match serde_json::to_value(&payload) {
                    Ok(payload) => serde_json::json!({
                        "t": payload.get("type").cloned().unwrap_or_default(),
                        "to": to,
                        "payload": payload,
                    }),
                    Err(_) => continue,
                },
                Outgoing::Close => continue,
            };
            if send_json(&mut socket, value).is_err() {
                if direct && !direct_terminated {
                    direct_terminated = true;
                    push_inbox(&inbox, Incoming::DirectTerminated);
                }
                let _ = socket.close(None);
                return;
            }
        }
        if last_heartbeat.elapsed() >= HEARTBEAT_INTERVAL {
            last_heartbeat = std::time::Instant::now();
            if send_json(&mut socket, serde_json::json!({ "t": "heartbeat" })).is_err() {
                if direct && !direct_terminated {
                    push_inbox(&inbox, Incoming::DirectTerminated);
                }
                let _ = socket.close(None);
                return;
            }
        }
        // Inbound (read timeout keeps shutdown prompt).
        match socket.read() {
            Ok(Message::Text(text)) => {
                if direct {
                    if apply_direct_message(
                        &text,
                        &roster.lock().map(|r| r.self_id.clone()).unwrap_or_default(),
                        &inbox,
                        &roster,
                    ) {
                        last_direct_valid = std::time::Instant::now();
                    }
                    if serde_json::from_str::<serde_json::Value>(&text)
                        .ok()
                        .and_then(|msg| msg.get("t").and_then(|v| v.as_str()).map(str::to_owned))
                        .is_some_and(|kind| kind == "kicked" || kind == "gone")
                    {
                        push_inbox(&inbox, Incoming::DirectTerminated);
                        return;
                    }
                } else {
                    apply_server_message(&text, &inbox, &roster);
                }
            }
            Ok(Message::Binary(data)) => {
                if let Ok(text) = String::from_utf8(data.into()) {
                    if direct {
                        if apply_direct_message(
                            &text,
                            &roster.lock().map(|r| r.self_id.clone()).unwrap_or_default(),
                            &inbox,
                            &roster,
                        ) {
                            last_direct_valid = std::time::Instant::now();
                        }
                    } else {
                        apply_server_message(&text, &inbox, &roster);
                    }
                }
            }
            Ok(Message::Ping(data)) => {
                let _ = socket.send(Message::Pong(data));
                if direct {
                    last_direct_valid = std::time::Instant::now();
                }
            }
            Ok(Message::Pong(_)) => {
                if direct {
                    last_direct_valid = std::time::Instant::now();
                }
            }
            Ok(Message::Close(_)) => {
                if direct && !direct_terminated {
                    direct_terminated = true;
                    push_inbox(&inbox, Incoming::DirectTerminated);
                }
                break;
            }
            Ok(Message::Frame(_)) => {}
            Err(tungstenite::Error::Io(error))
                if error.kind() == std::io::ErrorKind::WouldBlock
                    || error.kind() == std::io::ErrorKind::TimedOut =>
            {
                continue;
            }
            Err(_) => {
                if direct && !direct_terminated {
                    direct_terminated = true;
                    push_inbox(&inbox, Incoming::DirectTerminated);
                }
                break;
            }
        }
    }
    if direct && !direct_terminated && !shutdown.load(Ordering::Acquire) {
        push_inbox(&inbox, Incoming::DirectTerminated);
    }
    let _ = socket.close(None);
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Read;

    fn envelope(kind: EnvelopeKind) -> Envelope {
        Envelope {
            kind,
            session: "sess".into(),
            share: "share".into(),
            link: "link".into(),
            attempt: "att-1".into(),
            sdp: matches!(kind, EnvelopeKind::Offer | EnvelopeKind::Answer).then(|| "v=0".into()),
            candidate: matches!(kind, EnvelopeKind::Candidate)
                .then(|| "candidate:1 1 udp 1 192.0.2.1 9 typ host".into()),
        }
    }

    #[test]
    fn all_four_kinds_validate() {
        for kind in [
            EnvelopeKind::Offer,
            EnvelopeKind::Answer,
            EnvelopeKind::Candidate,
            EnvelopeKind::IceComplete,
        ] {
            check_envelope(&envelope(kind)).expect("valid");
            let line = serde_json::to_string(&envelope(kind)).expect("serialize");
            assert!(line.len() <= MAX_MESSAGE_BYTES);
        }
    }

    #[test]
    fn unknown_kinds_and_extra_keys_rejected() {
        assert!(matches!(
            parse_envelope(
                &serde_json::json!({"type":"trickle","session":"a","share":"b","link":"c","attempt":"d"})
            ),
            Err(EnvelopeError::Malformed(_))
        ));
        assert!(matches!(
            parse_envelope(
                &serde_json::json!({"type":"offer","session":"a","share":"b","link":"c","attempt":"d","sdp":"x","extra":1})
            ),
            Err(EnvelopeError::Malformed(_))
        ));
        assert!(matches!(
            parse_envelope(
                &serde_json::json!({"type":"offer","session":"a","share":"b","link":"c","attempt":"d"})
            ),
            Err(EnvelopeError::Malformed(_))
        ));
    }

    #[test]
    fn candidate_limits_and_relay_refusal() {
        let big = "c".repeat(MAX_CANDIDATE_BYTES + 1);
        assert!(matches!(
            check_envelope(&Envelope {
                candidate: Some(big),
                ..envelope(EnvelopeKind::Candidate)
            }),
            Err(EnvelopeError::Malformed(_))
        ));
        assert!(matches!(
            check_envelope(&Envelope {
                candidate: Some("candidate:9 1 udp 1 203.0.113.7 9 typ relay".into()),
                ..envelope(EnvelopeKind::Candidate)
            }),
            Err(EnvelopeError::RelayRefused)
        ));
        assert!(matches!(
            check_envelope(&Envelope {
                session: String::new(),
                ..envelope(EnvelopeKind::IceComplete)
            }),
            Err(EnvelopeError::Malformed(_))
        ));
    }

    #[test]
    fn attempt_fence_detects_stale() {
        let payload = envelope(EnvelopeKind::Answer);
        assert!(envelope_is_current(
            &payload, "sess", "share", "link", "att-1"
        ));
        assert!(!envelope_is_current(
            &payload, "sess", "share", "link", "att-2"
        ));
        assert!(!envelope_is_current(
            &payload, "sess", "other", "link", "att-1"
        ));
    }

    #[test]
    fn server_messages_route_without_panics() {
        let inbox = Arc::new(Mutex::new(VecDeque::new()));
        let roster = Arc::new(Mutex::new(RosterState::default()));
        // Malformed input never panics, never enqueues.
        for bad in [
            "",
            "{",
            "[1,2]",
            "{\"t\":42}",
            &"x".repeat(MAX_MESSAGE_BYTES + 1),
        ] {
            apply_server_message(bad, &inbox, &roster);
        }
        assert!(inbox.lock().unwrap().is_empty());
        apply_server_message(
            r#"{"t":"roster","entries":[{"id":"a","nickname":"Ana","master":true,"share":true}],"master_id":"a"}"#,
            &inbox,
            &roster,
        );
        let state = roster.lock().unwrap().clone();
        assert_eq!(state.master.as_deref(), Some("a"));
        assert!(state.entries[0].share);
    }

    #[test]
    fn direct_frames_require_attested_ipv4_and_exact_recipient() {
        let inbox = Arc::new(Mutex::new(VecDeque::new()));
        let roster = Arc::new(Mutex::new(RosterState {
            self_id: "self".into(),
            ..Default::default()
        }));
        let ip = "192.0.2.10";
        let envelope = serde_json::to_value(envelope(EnvelopeKind::Candidate)).unwrap();
        apply_direct_message(
            &serde_json::json!({"t":"candidate","from":"peer","to":"self","from_ip":ip,"payload":envelope}).to_string(),
            "self",
            &inbox,
            &roster,
        );
        assert!(matches!(
            inbox.lock().unwrap().pop_front(),
            Some(Incoming::DirectSignal { from, to, from_ip, .. })
                if from == "peer" && to == "self" && from_ip.to_string() == ip
        ));
        let signal_frame = serde_json::json!({
            "t":"signal",
            "from":"peer",
            "to":"self",
            "from_ip":ip,
            "payload":envelope,
        });
        assert!(apply_direct_message(
            &signal_frame.to_string(),
            "self",
            &inbox,
            &roster
        ));
        assert!(matches!(
            inbox.lock().unwrap().pop_front(),
            Some(Incoming::DirectSignal { .. })
        ));
        for invalid in [
            serde_json::json!({"t":"watch","from":"peer","to":"self"}),
            serde_json::json!({"t":"watch","from":"peer","to":"self","from_ip":"bad"}),
            serde_json::json!({"t":"watch","from":"peer","to":"other","from_ip":ip}),
            serde_json::json!({"t":"watch","from":"peer","to":"self","from_ip":"::1"}),
            serde_json::json!({"t":"candidate","from":"peer","to":"self","from_ip":ip}),
        ] {
            apply_direct_message(&invalid.to_string(), "self", &inbox, &roster);
        }
        assert!(inbox.lock().unwrap().is_empty());
    }

    #[test]
    fn direct_parser_is_separate_from_central_parser_and_terminal_survives_full_inbox() {
        let inbox = Arc::new(Mutex::new(VecDeque::new()));
        let roster = Arc::new(Mutex::new(RosterState {
            self_id: "self".into(),
            ..Default::default()
        }));
        let frame = r#"{"t":"watch","from":"peer","to":"self","from_ip":"192.0.2.1"}"#;
        apply_server_message(frame, &inbox, &roster);
        assert!(matches!(
            inbox.lock().unwrap().pop_front(),
            Some(Incoming::Watch { .. })
        ));
        apply_direct_message(frame, "self", &inbox, &roster);
        assert!(matches!(
            inbox.lock().unwrap().pop_front(),
            Some(Incoming::DirectWatch { .. })
        ));
        let roster_frame = r#"{"t":"roster","entries":[{"id":"self","nickname":"Host","master":true,"share":true},{"id":"guest","nickname":"Guest","master":false,"share":false}],"master_id":"self"}"#;
        assert!(apply_direct_message(roster_frame, "self", &inbox, &roster));
        assert!(matches!(
            inbox.lock().unwrap().pop_front(),
            Some(Incoming::Roster)
        ));
        assert_eq!(roster.lock().unwrap().entries.len(), 2);
        assert_eq!(roster.lock().unwrap().master.as_deref(), Some("self"));

        for n in 0..CHANNEL_CAP {
            push_inbox(
                &inbox,
                Incoming::Signal {
                    from: n.to_string(),
                    to: "self".into(),
                    payload: envelope(EnvelopeKind::IceComplete),
                },
            );
        }
        push_inbox(&inbox, Incoming::DirectTerminated);
        let drained = inbox.lock().unwrap();
        assert_eq!(drained.len(), CHANNEL_CAP);
        assert!(matches!(drained.back(), Some(Incoming::DirectTerminated)));
        drop(drained);
        push_inbox(&inbox, Incoming::DirectTerminated);
        assert_eq!(
            inbox
                .lock()
                .unwrap()
                .iter()
                .filter(|m| matches!(m, Incoming::DirectTerminated))
                .count(),
            1
        );
    }

    #[test]
    fn direct_denial_is_allowlisted_and_liveness_uses_absolute_instant() {
        assert_eq!(direct_denial_reason("denied"), "denied");
        assert_eq!(direct_denial_reason("invalid"), "invalid");
        assert_eq!(direct_denial_reason("full"), "full");
        for remote in ["wrong password: secret", "panic detail", "member token", ""] {
            assert_eq!(direct_denial_reason(remote), "denied");
        }
        let last = std::time::Instant::now();
        assert!(!direct_liveness_expired(
            last,
            last + DIRECT_LIVENESS_TIMEOUT - Duration::from_millis(1)
        ));
        assert!(direct_liveness_expired(
            last,
            last + DIRECT_LIVENESS_TIMEOUT
        ));
    }

    #[test]
    fn direct_creator_join_token_is_validated_and_guest_never_sends_it() {
        let token = "a".repeat(64);
        assert!(valid_creator_token(&token));
        assert!(!valid_creator_token(&"A".repeat(64)));
        assert!(!valid_creator_token(&"a".repeat(63)));
        assert!(!valid_creator_token(&"g".repeat(64)));
        let creator = direct_join_message("host", "secret", Some(&token));
        assert_eq!(creator["creator_token"], token);
        let guest = direct_join_message("guest", "secret", None);
        assert!(guest.get("creator_token").is_none());
        assert!(!format!("{guest:?}").contains(&token));
    }

    #[test]
    fn direct_guest_rejects_peer_port_mismatch_before_tls() {
        use std::net::{SocketAddrV4, TcpListener};

        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let observed = listener.local_addr().unwrap();
        let stream = TcpStream::connect(observed).unwrap();
        let (accepted, _) = listener.accept().unwrap();
        let other_port = if observed.port() == u16::MAX {
            observed.port() - 1
        } else {
            observed.port() + 1
        };
        let endpoint = SocketAddrV4::new(Ipv4Addr::LOCALHOST, other_port);
        let code = "0000-0000-0000".parse().unwrap();
        let result =
            SignalClient::connect_direct_guest_with_stream(endpoint, code, "Guest", "dummy", stream);
        assert!(matches!(result, Err(SignalError::Ws(reason)) if reason == "p2p peer mismatch"));
        accepted.set_nonblocking(true).unwrap();
        let mut byte = [0u8; 1];
        match accepted.peek(&mut byte) {
            Ok(0) => {}
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {}
            other => panic!("unexpected peer data before TLS: {other:?}"),
        }
    }

    fn direct_test_accept(listener: &std::net::TcpListener) -> TcpStream {
        let deadline = std::time::Instant::now() + Duration::from_secs(3);
        loop {
            match listener.accept() {
                Ok((stream, _)) => {
                    stream
                        .set_read_timeout(Some(Duration::from_secs(2)))
                        .unwrap();
                    stream
                        .set_write_timeout(Some(Duration::from_secs(2)))
                        .unwrap();
                    return stream;
                }
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                    assert!(
                        std::time::Instant::now() < deadline,
                        "loopback fixture accept timed out"
                    );
                    thread::yield_now();
                }
                Err(_) => panic!("loopback fixture accept failed"),
            }
        }
    }

    #[test]
    fn direct_guest_short_code_tls_wss_join_and_admit() {
        use std::net::{SocketAddrV4, TcpListener};
        use tungstenite::Message;

        let credentials =
            super::super::room_invite::HostVpnCredentials::generate(Ipv4Addr::LOCALHOST)
                .expect("test credentials");
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        listener.set_nonblocking(true).unwrap();
        let endpoint =
            SocketAddrV4::new(Ipv4Addr::LOCALHOST, listener.local_addr().unwrap().port());
        let code = credentials.short_code();
        let server = thread::spawn(move || {
            let tcp = direct_test_accept(&listener);
            let conn = rustls::ServerConnection::new(credentials.server_config())
                .expect("test TLS server");
            let mut tls = rustls::StreamOwned::new(conn, tcp);
            let deadline = std::time::Instant::now() + Duration::from_secs(3);
            while tls.conn.is_handshaking() {
                match tls.conn.complete_io(&mut tls.sock) {
                    Ok(_) => {}
                    Err(error)
                        if error.kind() == std::io::ErrorKind::WouldBlock
                            || error.kind() == std::io::ErrorKind::TimedOut =>
                    {
                        assert!(std::time::Instant::now() < deadline, "TLS fixture timed out");
                    }
                    Err(_) => panic!("test TLS handshake failed"),
                }
            }
            let mut ws = match tungstenite::accept(tls) {
                Ok(ws) => ws,
                Err(tungstenite::HandshakeError::Interrupted(mut handshake)) => loop {
                    match handshake.handshake() {
                        Ok(ws) => break ws,
                        Err(tungstenite::HandshakeError::Interrupted(next)) => handshake = next,
                        Err(_) => panic!("test WSS upgrade failed"),
                    }
                },
                Err(_) => panic!("test WSS upgrade failed"),
            };
            let deadline = std::time::Instant::now() + Duration::from_secs(3);
            let message = loop {
                match ws.read() {
                    Ok(message) => break message,
                    Err(tungstenite::Error::Io(error))
                        if error.kind() == std::io::ErrorKind::WouldBlock
                            || error.kind() == std::io::ErrorKind::TimedOut =>
                    {
                        assert!(std::time::Instant::now() < deadline, "guest join timed out");
                    }
                    Err(_) => panic!("guest join read failed"),
                }
            };
            let join = match message {
                Message::Text(text) => serde_json::from_str::<serde_json::Value>(&text)
                    .expect("guest join JSON"),
                _ => panic!("unexpected guest join frame"),
            };
            assert_eq!(join["t"], "join");
            assert_eq!(join["nickname"], "Guest");
            assert_eq!(join["password"], "dummy-password");
            assert!(join.get("creator_token").is_none());
            ws.send(Message::Text(
                serde_json::json!({"t":"admitted","member_id":"test-guest","room":"test-room"})
                    .to_string()
                    .into(),
            ))
            .expect("admit guest");
        });

        let stream = TcpStream::connect(endpoint).expect("loopback connect");
        let mut client = SignalClient::connect_direct_guest_with_stream(
            endpoint,
            code,
            "Guest",
            "dummy-password",
            stream,
        )
        .expect("short-code guest admission");
        assert_eq!(client.member_id(), "test-guest");
        client.shutdown();
        server.join().expect("WSS fixture thread");
    }

    #[test]
    fn direct_guest_wrong_short_code_is_refused_before_application_data() {
        use std::net::{SocketAddrV4, TcpListener};

        let credentials =
            super::super::room_invite::HostVpnCredentials::generate(Ipv4Addr::LOCALHOST)
                .expect("test credentials");
        let expected_code = credentials.short_code();
        let wrong_code = loop {
            let candidate =
                super::super::room_invite::HostVpnCredentials::generate(Ipv4Addr::LOCALHOST)
                    .expect("test credentials")
                    .short_code();
            if candidate != expected_code {
                break candidate;
            }
        };
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        listener.set_nonblocking(true).unwrap();
        let endpoint =
            SocketAddrV4::new(Ipv4Addr::LOCALHOST, listener.local_addr().unwrap().port());
        let server = thread::spawn(move || {
            let tcp = direct_test_accept(&listener);
            let conn = rustls::ServerConnection::new(credentials.server_config())
                .expect("test TLS server");
            let mut tls = rustls::StreamOwned::new(conn, tcp);
            let mut rejected = false;
            let deadline = std::time::Instant::now() + Duration::from_secs(3);
            while tls.conn.is_handshaking() {
                assert!(std::time::Instant::now() < deadline, "TLS fixture timed out");
                if tls.conn.complete_io(&mut tls.sock).is_err() {
                    rejected = true;
                    break;
                }
            }
            let decrypted_application_bytes = if rejected {
                0
            } else {
                let mut plaintext = [0u8; 1024];
                tls.read(&mut plaintext).unwrap_or(0)
            };
            (rejected, decrypted_application_bytes)
        });

        let stream = TcpStream::connect(endpoint).expect("loopback connect");
        let result = SignalClient::connect_direct_guest_with_stream(
            endpoint,
            wrong_code,
            "Guest",
            "dummy-password",
            stream,
        );
        assert!(matches!(result, Err(SignalError::Ws(_))));
        let (rejected, decrypted_application_bytes) = server.join().expect("TLS fixture thread");
        assert!(rejected, "server TLS handshake was not rejected");
        assert_eq!(decrypted_application_bytes, 0);
    }

    #[test]
    fn direct_deadline_shuts_down_dribbling_socket_and_drop_cancels_timer() {
        use std::net::TcpListener;
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let client = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let (mut server, _) = listener.accept().unwrap();
        let _deadline = DirectDeadline::new(&client, Duration::from_millis(30)).unwrap();
        server
            .set_read_timeout(Some(Duration::from_secs(1)))
            .unwrap();
        let mut buf = [0; 1];
        assert_eq!(server.read(&mut buf).unwrap(), 0);

        let client = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let (server, _) = listener.accept().unwrap();
        let deadline = DirectDeadline::new(&client, Duration::from_secs(2)).unwrap();
        drop(deadline);
        server
            .set_read_timeout(Some(Duration::from_millis(40)))
            .unwrap();
        assert!(matches!(
            server.peek(&mut buf),
            Err(ref error)
                if error.kind() == std::io::ErrorKind::WouldBlock
                    || error.kind() == std::io::ErrorKind::TimedOut
        ));
    }
}
