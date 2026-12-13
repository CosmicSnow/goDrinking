//! Disjoint VPN room invitations (Phase 1B).
//!
//! Shared host/client helper for per-room TLS:
//! the host mints a fresh ephemeral CA + leaf certificate for one IPv4
//! literal, and hands guests a short versioned opaque invite string that
//! carries ONLY public values (endpoint, CA DER, expiry). The room password
//! the user chose stays separate from TLS credentials. This module does not
//! transmit or claim to have transmitted a password; that belongs to the
//! separate signal/WSS phase.
//!
//! Wire format: `gdvpn1.<base64url-nopad(json)>`, whole string capped at
//! [`INVITE_MAX_LEN`] (4 KiB). The JSON object has exactly the keys
//! `v, ip, port, ca, exp` ([`serde`] `deny_unknown_fields` on decode) where
//! `ca` is base64url-nopad of the CA certificate DER and `exp` is the leaf
//! `not_after` as unix seconds.
//!
//! Crypto profile (pinned to the already-transitive tree, ring only):
//!
//! * `rustls 0.23.44` with the standard [`rustls::crypto::ring`] provider.
//!   Legacy invites use the standard verifier and only their invite CA. The
//!   short-code lane checks the independently supplied pin before constructing
//!   a one-CA root store and delegating chain/IP/EKU/leaf-time verification to
//!   rustls WebPkiServerVerifier. TLS signature checks delegate to that verifier.
//! * `rcgen 0.13.2` with its `ring` backend (ECDSA P-256) for generation.
//! * Server identity is a typed IP SAN verified via
//!   [`rustls::pki_types::ServerName::IpAddress`] — never DNS, never a custom
//!   name check.
//!
//! Validity window: leaves (and the ephemeral CA) are valid for
//! [`ROOM_VALIDITY_SECS`] (24 h) starting [`CLOCK_SKEW_SECS`] (5 min) before
//! minting, so a guest clock drifting up to ~5 min from the host still
//! verifies. After expiry: already-established TLS sessions keep flowing
//! (TLS does not re-handshake on its own), but every new handshake fails —
//! first at [`RoomInvite::parse`] ([`InviteError::Expired`]), and even for a
//! parsed-then-aged invite at the standard rustls/webpki time check. The host
//! rotates by generating a new room (fresh CA + new invites); there is no
//! renewal path by design.
//!
//! The ephemeral CA signing key is dropped immediately after the leaf is
//! issued, so a host compromise after setup cannot mint further leaves for
//! that CA. The invite and all errors are redacted: no private key, password,
//! raw invite string, or DER bytes ever reach [`InviteError`] messages or
//! [`std::fmt::Debug`] output.
//!
//! Minimal API for the next (app) lane — no sockets here:
//!
//! * host: [`HostVpnCredentials::generate`] (BEFORE the port is known) →
//!   bind/listen → [`HostVpnCredentials::invite_for`] with the bound
//!   [`std::net::SocketAddrV4`] → share the string out of band.
//! * host serving: [`HostVpnCredentials::server_config`] gives an
//!   `Arc<ServerConfig>`; each accepted `TcpStream` becomes a
//!   `ServerConnection::new(config.clone())` + `complete_io` (or is handed to
//!   `tokio-rustls` with the same `Arc<ServerConfig>` — an app-side choice).
//! * Guest: legacy invite parse/config, or configured endpoint plus
//!   [`RoomShortCode`] through [`short_code_client_connection`].
//!   No password is transmitted by this module.

use std::fmt;
use std::net::{IpAddr, Ipv4Addr, SocketAddrV4};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use base64::Engine as _;
use rcgen::{
    BasicConstraints, CertificateParams, DnType, ExtendedKeyUsagePurpose, IsCa, KeyPair,
    KeyUsagePurpose, SanType,
};
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::pki_types::UnixTime;
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer, ServerName};
use rustls::DigitallySignedStruct;
use rustls::{ClientConfig, ClientConnection, RootCertStore, ServerConfig};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;
use time::{Duration, OffsetDateTime};

/// Invite envelope prefix. The `1` is the scheme version (see `v` field).
pub const INVITE_PREFIX: &str = "gdvpn1.";
/// Maximum invite string length in bytes (4 KiB). Everything above is refused
/// before any decoding.
pub const INVITE_MAX_LEN: usize = 4096;
/// Room certificate lifetime: 24 h of usable room time.
pub const ROOM_VALIDITY_SECS: u64 = 24 * 3600;
/// Tolerated host/guest clock skew: 5 min. Baked into `not_before` at
/// minting (`now - skew`) so slightly drifting guests still verify.
pub const CLOCK_SKEW_SECS: u64 = 300;
/// Current invite payload version.
const INVITE_VERSION: u8 = 1;
/// Upper bound for the base64url-decoded JSON body. Real invites are a few
/// hundred bytes (CA DER ~500 B); anything larger is not ours.
const MAX_DECODED_BODY_LEN: usize = 3072;
/// Upper bound for the CA DER carried inside an invite.
const MAX_CA_DER_LEN: usize = 2048;
const MAX_LEAF_DER_LEN: usize = 8192;
const SHORT_CODE_DOMAIN: &[u8] = b"goDrinking-p2p-ca-pin-v1\0";

/// Human-transcribable fingerprint of the room CA. Input is at most 32 bytes,
/// accepts case-insensitive Crockford alphabet and ignores ASCII hyphens/spaces
/// anywhere; decimal codes are not accepted.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub struct RoomShortCode([u8; 12]);

impl fmt::Debug for RoomShortCode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("RoomShortCode([redacted])")
    }
}

impl fmt::Display for RoomShortCode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for (i, c) in self.0.iter().enumerate() {
            if i > 0 && i % 4 == 0 {
                f.write_str("-")?;
            }
            f.write_str(&(*c as char).to_string())?;
        }
        Ok(())
    }
}

impl std::str::FromStr for RoomShortCode {
    type Err = InviteError;
    fn from_str(input: &str) -> Result<Self, Self::Err> {
        if input.len() > 32 {
            return Err(InviteError::BadFormat);
        }
        let mut out = [0u8; 12];
        let mut n = 0;
        for b in input.bytes() {
            if b == b'-' || b == b' ' {
                continue;
            }
            let b = b.to_ascii_uppercase();
            let b = match b {
                b'O' => b'0',
                b'I' | b'L' => b'1',
                _ => b,
            };
            if !b"0123456789ABCDEFGHJKMNPQRSTVWXYZ".contains(&b) || n == 12 {
                return Err(InviteError::BadFormat);
            }
            out[n] = b;
            n += 1;
        }
        if n != 12 {
            return Err(InviteError::BadFormat);
        }
        Ok(Self(out))
    }
}

fn code_for_ca(ca_der: &[u8]) -> RoomShortCode {
    let mut h = Sha256::new();
    h.update(SHORT_CODE_DOMAIN);
    h.update(ca_der);
    let digest = h.finalize();
    let alphabet = b"0123456789ABCDEFGHJKMNPQRSTVWXYZ";
    let mut out = [b'0'; 12];
    // Exactly 60 MSB-first digest bits, mapped to Crockford base32.
    for (i, slot) in out.iter_mut().enumerate() {
        let mut value = 0usize;
        for j in 0..5 {
            let bit = i * 5 + j;
            value = (value << 1) | ((digest[bit / 8] >> (7 - bit % 8)) & 1) as usize;
        }
        *slot = alphabet[value];
    }
    RoomShortCode(out)
}

/// Redacted invite errors. Messages are fixed strings: they never echo the
/// invite, an endpoint, DER bytes, keys, or passwords.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum InviteError {
    /// Invite exceeds [`INVITE_MAX_LEN`].
    TooLong,
    /// Missing `gdvpn1.` prefix or undecodable base64 envelope.
    BadFormat,
    /// JSON parses but is not a v1 invite (unknown fields or version).
    Unsupported,
    /// Endpoint unusable: unparsable IP, wildcard/multicast/broadcast/
    /// reserved range, non-test loopback, or port 0.
    InvalidEndpoint,
    /// Bound address is not the IP the room certificate was issued for.
    EndpointMismatch,
    /// Invite (or room) past its expiry. Rotate the room.
    Expired,
    /// CA bytes are not a usable trust anchor.
    BadAuthority,
    /// Crypto/provider failure (never exposes material).
    Internal,
}

impl fmt::Display for InviteError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let text = match self {
            InviteError::TooLong => "invite too long",
            InviteError::BadFormat => "malformed invite",
            InviteError::Unsupported => "unsupported invite version",
            InviteError::InvalidEndpoint => "invalid invite endpoint",
            InviteError::EndpointMismatch => "invite does not match bound address",
            InviteError::Expired => "invite expired",
            InviteError::BadAuthority => "invite authority unusable",
            InviteError::Internal => "invite crypto failure",
        };
        f.write_str(text)
    }
}

impl fmt::Debug for InviteError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(self, f)
    }
}

impl std::error::Error for InviteError {}

/// Endpoint rule shared with the sibling bind validation (`p2p_host`):
/// an assigned literal IPv4 unicast, or `127.0.0.1` as the explicit test
/// path. Wildcard, multicast, broadcast (`255.255.255.255`), the reserved
/// `240/4` range, and any other loopback are refused. Deliberately NOT
/// restricted to RFC1918: overlay assignments (Hamachi `25/8`, Radmin `26/8`,
/// …) are ordinary unicast and pass.
fn validate_endpoint_ip(ip: Ipv4Addr) -> Result<(), InviteError> {
    if ip.is_unspecified() {
        return Err(InviteError::InvalidEndpoint);
    }
    if ip.is_multicast() {
        return Err(InviteError::InvalidEndpoint);
    }
    if ip.is_broadcast() {
        return Err(InviteError::InvalidEndpoint);
    }
    // Reserved 240/4 (no stable `is_reserved` yet; first-octet check).
    if ip.octets()[0] >= 240 {
        return Err(InviteError::InvalidEndpoint);
    }
    if ip.is_loopback() && ip != Ipv4Addr::LOCALHOST {
        return Err(InviteError::InvalidEndpoint);
    }
    Ok(())
}

fn now_unix() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn ring_provider() -> Arc<rustls::crypto::CryptoProvider> {
    Arc::new(rustls::crypto::ring::default_provider())
}

/// Exact on-the-wire invite body. `deny_unknown_fields` keeps the envelope
/// tight: any key we did not mint rejects the invite.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct InvitePayload {
    v: u8,
    ip: String,
    port: u16,
    /// base64url-nopad of the CA certificate DER (public only).
    ca: String,
    /// Leaf `not_after` as unix seconds.
    exp: u64,
}

/// Host-side room credentials, created BEFORE the actual port is known.
///
/// Holds the TLS server config (with the leaf private key) plus the public
/// values needed to mint invites once the socket is bound. The ephemeral CA
/// signing key is already dropped at this point and is unrecoverable.
pub struct HostVpnCredentials {
    server_config: Arc<ServerConfig>,
    host_ip: Ipv4Addr,
    ca_der: Vec<u8>,
    expires_at_unix: u64,
}

// Manual `Debug`: `ServerConfig` holds the leaf private key, so only public
// facts (IP + expiry) may print.
impl fmt::Debug for HostVpnCredentials {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("HostVpnCredentials")
            .field("host_ip", &self.host_ip)
            .field("expires_at_unix", &self.expires_at_unix)
            .finish_non_exhaustive()
    }
}

impl HostVpnCredentials {
    /// Mint a fresh room for `host_ip`: new ephemeral CA + leaf with an IP
    /// SAN, valid [`ROOM_VALIDITY_SECS`] from now (minus skew). Call before
    /// binding; the port is attached later via [`Self::invite_for`].
    pub fn generate(host_ip: Ipv4Addr) -> Result<Self, InviteError> {
        let now = OffsetDateTime::now_utc();
        Self::generate_inner(
            host_ip,
            now - Duration::seconds(CLOCK_SKEW_SECS as i64),
            now + Duration::seconds(ROOM_VALIDITY_SECS as i64),
        )
    }

    fn generate_inner(
        host_ip: Ipv4Addr,
        not_before: OffsetDateTime,
        not_after: OffsetDateTime,
    ) -> Result<Self, InviteError> {
        validate_endpoint_ip(host_ip)?;
        if not_after <= not_before {
            return Err(InviteError::Internal);
        }
        let expires_at_unix: u64 = not_after
            .unix_timestamp()
            .try_into()
            .map_err(|_| InviteError::Internal)?;

        // Fresh per-room ephemeral CA: basic constraints CA:TRUE (pathlen 0,
        // leaf-only) + KeyCertSign. Short-lived like the leaf.
        let mut ca_params = CertificateParams::default();
        ca_params
            .distinguished_name
            .push(DnType::CommonName, "goDrinking room CA");
        ca_params.is_ca = IsCa::Ca(BasicConstraints::Constrained(0));
        ca_params.key_usages = vec![KeyUsagePurpose::KeyCertSign];
        ca_params.not_before = not_before;
        ca_params.not_after = not_after;
        let ca_key = KeyPair::generate().map_err(|_| InviteError::Internal)?;
        let ca_cert = ca_params
            .self_signed(&ca_key)
            .map_err(|_| InviteError::Internal)?;
        // CA and leaf intentionally have the same validity window. WebPKI
        // treats a configured trust anchor differently from a path
        // certificate, so the verifier's expiry guarantee is the leaf's.
        let ca_der: Vec<u8> = ca_cert.der().as_ref().to_vec();

        // Leaf: IP SAN only, ServerAuth EKU, DigitalSignature KU, explicit
        // bounded validity. No DNS names, no client-auth EKU.
        let mut leaf_params = CertificateParams::default();
        leaf_params
            .distinguished_name
            .push(DnType::CommonName, "goDrinking room leaf");
        leaf_params.subject_alt_names = vec![SanType::IpAddress(IpAddr::V4(host_ip))];
        leaf_params.is_ca = IsCa::ExplicitNoCa;
        leaf_params.key_usages = vec![KeyUsagePurpose::DigitalSignature];
        leaf_params.extended_key_usages = vec![ExtendedKeyUsagePurpose::ServerAuth];
        leaf_params.not_before = not_before;
        leaf_params.not_after = not_after;
        let leaf_key = KeyPair::generate().map_err(|_| InviteError::Internal)?;
        let leaf_cert = leaf_params
            .signed_by(&leaf_key, &ca_cert, &ca_key)
            .map_err(|_| InviteError::Internal)?;
        // The room CA must never sign again: destroy the signing key. Only
        // the public CA cert (for invites) survives alongside the leaf.
        drop(ca_key);
        let leaf_der = CertificateDer::from(leaf_cert.der().as_ref().to_vec());
        let leaf_key_der = PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(leaf_key.serialize_der()));

        let server_config = ServerConfig::builder_with_provider(ring_provider())
            .with_safe_default_protocol_versions()
            .map_err(|_| InviteError::Internal)?
            .with_no_client_auth()
            .with_single_cert(
                vec![leaf_der, CertificateDer::from(ca_der.clone())],
                leaf_key_der,
            )
            .map_err(|_| InviteError::Internal)?;

        Ok(Self {
            server_config: Arc::new(server_config),
            host_ip,
            ca_der,
            expires_at_unix,
        })
    }

    /// Room IP this credential was issued for.
    pub fn host_ip(&self) -> Ipv4Addr {
        self.host_ip
    }

    /// Leaf `not_after` as unix seconds (also the invite `exp`).
    pub fn expires_at_unix(&self) -> u64 {
        self.expires_at_unix
    }

    /// Code to transmit independently from the invite/endpoint.
    pub fn short_code(&self) -> RoomShortCode {
        code_for_ca(&self.ca_der)
    }

    /// Cloneable server config for the accept loop. One `Arc` per room;
    /// share freely across accepted connections.
    pub fn server_config(&self) -> Arc<ServerConfig> {
        Arc::clone(&self.server_config)
    }

    /// Mint the shareable invite string for the now-bound socket. The bound
    /// IP MUST equal the issued [`Self::host_ip`] (the leaf SAN covers one
    /// IP only); the port is taken from the bound socket. Refuses port 0
    /// (call after `bind`, not before) and refuses to mint for an already
    /// expired room — rotate instead.
    pub fn invite_for(&self, bound: SocketAddrV4) -> Result<String, InviteError> {
        if *bound.ip() != self.host_ip {
            return Err(InviteError::EndpointMismatch);
        }
        if bound.port() == 0 {
            return Err(InviteError::InvalidEndpoint);
        }
        if now_unix() >= self.expires_at_unix {
            return Err(InviteError::Expired);
        }
        let payload = InvitePayload {
            v: INVITE_VERSION,
            ip: self.host_ip.to_string(),
            port: bound.port(),
            ca: base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(&self.ca_der),
            exp: self.expires_at_unix,
        };
        let json = serde_json::to_vec(&payload).map_err(|_| InviteError::Internal)?;
        let mut invite = String::with_capacity(INVITE_PREFIX.len() + json.len() * 4 / 3 + 4);
        invite.push_str(INVITE_PREFIX);
        base64::engine::general_purpose::URL_SAFE_NO_PAD.encode_string(json, &mut invite);
        if invite.len() > INVITE_MAX_LEN {
            return Err(InviteError::TooLong);
        }
        Ok(invite)
    }
}

/// Parsed guest-side invite: public values only (endpoint, CA DER, expiry).
/// Cheap to clone; carries no secret.
#[derive(Clone, PartialEq, Eq)]
pub struct RoomInvite {
    host_ip: Ipv4Addr,
    port: u16,
    ca_der: Vec<u8>,
    expires_at_unix: u64,
}

// Manual `Debug`: endpoint + expiry only, never the CA bytes or raw string.
impl fmt::Debug for RoomInvite {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RoomInvite")
            .field("host_ip", &self.host_ip)
            .field("port", &self.port)
            .field("expires_at_unix", &self.expires_at_unix)
            .finish_non_exhaustive()
    }
}

impl RoomInvite {
    /// Strict parse: size cap → `gdvpn1.` prefix → canonical base64url-nopad →
    /// exact-shape JSON (`deny_unknown_fields`, `v == 1`) → typed endpoint
    /// validation → CA DER usable as a trust anchor → expiry window check
    /// (expired, or implausibly far-future, invites are refused).
    pub fn parse(text: &str) -> Result<Self, InviteError> {
        if text.len() > INVITE_MAX_LEN {
            return Err(InviteError::TooLong);
        }
        let body = text
            .strip_prefix(INVITE_PREFIX)
            .ok_or(InviteError::BadFormat)?;
        if body.is_empty() {
            return Err(InviteError::BadFormat);
        }
        let raw = base64::engine::general_purpose::URL_SAFE_NO_PAD
            .decode(body)
            .map_err(|_| InviteError::BadFormat)?;
        if raw.len() > MAX_DECODED_BODY_LEN {
            return Err(InviteError::TooLong);
        }
        let payload: InvitePayload =
            serde_json::from_slice(&raw).map_err(|_| InviteError::BadFormat)?;
        if payload.v != INVITE_VERSION {
            return Err(InviteError::Unsupported);
        }
        let host_ip: Ipv4Addr = payload
            .ip
            .parse()
            .map_err(|_| InviteError::InvalidEndpoint)?;
        validate_endpoint_ip(host_ip)?;
        if payload.port == 0 {
            return Err(InviteError::InvalidEndpoint);
        }
        let ca_der = base64::engine::general_purpose::URL_SAFE_NO_PAD
            .decode(payload.ca.as_bytes())
            .map_err(|_| InviteError::BadFormat)?;
        if ca_der.is_empty() || ca_der.len() > MAX_CA_DER_LEN {
            return Err(InviteError::BadAuthority);
        }
        // Early structural check: the bytes must load as a trust anchor, so
        // a corrupt/forged `ca` fails here with a redacted error instead of
        // surfacing later mid-handshake.
        {
            let mut probe = RootCertStore::empty();
            probe
                .add(CertificateDer::from(ca_der.clone()))
                .map_err(|_| InviteError::BadAuthority)?;
        }
        let now = now_unix();
        if payload.exp == 0 || now >= payload.exp {
            return Err(InviteError::Expired);
        }
        if payload.exp > now.saturating_add(ROOM_VALIDITY_SECS + CLOCK_SKEW_SECS) {
            return Err(InviteError::BadFormat);
        }
        Ok(Self {
            host_ip,
            port: payload.port,
            ca_der,
            expires_at_unix: payload.exp,
        })
    }

    /// Room endpoint to dial (TCP), then TLS, then WSS.
    pub fn host_ip(&self) -> Ipv4Addr {
        self.host_ip
    }

    /// Room port to dial (TCP), then TLS, then WSS.
    pub fn port(&self) -> u16 {
        self.port
    }

    /// `host_ip:port` as one dial address.
    pub fn socket_addr(&self) -> SocketAddrV4 {
        SocketAddrV4::new(self.host_ip, self.port)
    }

    /// Invite (== leaf) expiry as unix seconds.
    pub fn expires_at_unix(&self) -> u64 {
        self.expires_at_unix
    }

    /// Fresh client config trusting ONLY this invite's CA. New store per
    /// call: no system/general roots, no cross-room trust, no custom
    /// verifier — the standard rustls/webpki path checks the chain, the IP
    /// SAN (via the connection's `ServerName::IpAddress`), and the time
    /// window.
    pub fn client_config(&self) -> Result<Arc<ClientConfig>, InviteError> {
        if now_unix() >= self.expires_at_unix {
            return Err(InviteError::Expired);
        }
        let mut roots = RootCertStore::empty();
        roots
            .add(CertificateDer::from(self.ca_der.clone()))
            .map_err(|_| InviteError::BadAuthority)?;
        let config = ClientConfig::builder_with_provider(ring_provider())
            .with_safe_default_protocol_versions()
            .map_err(|_| InviteError::Internal)?
            .with_root_certificates(roots)
            .with_no_client_auth();
        Ok(Arc::new(config))
    }

    /// Ready-to-drive client connection with the correctly typed server
    /// name ([`ServerName::IpAddress`]). Use `complete_io` over the TCP
    /// stream, or hand [`Self::client_config`] to the runtime's TLS wrapper.
    pub fn client_connection(&self) -> Result<ClientConnection, InviteError> {
        let config = self.client_config()?;
        let server_name = ServerName::IpAddress(IpAddr::V4(self.host_ip).into());
        ClientConnection::new(config, server_name).map_err(|_| InviteError::Internal)
    }
}

#[derive(Debug)]
struct PinnedVerifier {
    expected_ip: Ipv4Addr,
    expected_code: RoomShortCode,
}

impl ServerCertVerifier for PinnedVerifier {
    fn verify_server_cert(
        &self,
        leaf: &CertificateDer<'_>,
        intermediates: &[CertificateDer<'_>],
        name: &ServerName<'_>,
        ocsp: &[u8],
        now: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        if name != &ServerName::IpAddress(self.expected_ip.into())
            || leaf.as_ref().is_empty()
            || leaf.as_ref().len() > MAX_LEAF_DER_LEN
            || intermediates.len() != 1
            || intermediates[0].as_ref().is_empty()
            || intermediates[0].as_ref().len() > MAX_CA_DER_LEN
        {
            return Err(rustls::Error::InvalidCertificate(
                rustls::CertificateError::BadEncoding,
            ));
        }
        let code = code_for_ca(intermediates[0].as_ref());
        if !bool::from(code.0.ct_eq(&self.expected_code.0)) {
            return Err(rustls::Error::InvalidCertificate(
                rustls::CertificateError::UnknownIssuer,
            ));
        }
        let mut roots = RootCertStore::empty();
        roots.add(intermediates[0].clone()).map_err(|_| {
            rustls::Error::InvalidCertificate(rustls::CertificateError::BadEncoding)
        })?;
        let verifier = rustls::client::WebPkiServerVerifier::builder_with_provider(
            Arc::new(roots),
            ring_provider(),
        )
        .build()
        .map_err(|_| rustls::Error::InvalidCertificate(rustls::CertificateError::UnknownIssuer))?;
        verifier.verify_server_cert(leaf, intermediates, name, ocsp, now)
    }
    fn verify_tls12_signature(
        &self,
        m: &[u8],
        c: &CertificateDer<'_>,
        d: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls12_signature(
            m,
            c,
            d,
            &ring_provider().signature_verification_algorithms,
        )
    }
    fn verify_tls13_signature(
        &self,
        m: &[u8],
        c: &CertificateDer<'_>,
        d: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature(
            m,
            c,
            d,
            &ring_provider().signature_verification_algorithms,
        )
    }
    fn supported_verify_schemes(&self) -> Vec<rustls::SignatureScheme> {
        ring_provider()
            .signature_verification_algorithms
            .supported_schemes()
    }
}

/// Build isolated TLS configuration for the invite-less lane. The configured
/// endpoint is explicit and its IP must match; the short code authenticates the
/// sole CA sent as the one chain entry after the leaf.
pub fn short_code_client_config(
    endpoint: SocketAddrV4,
    code: RoomShortCode,
) -> Result<Arc<ClientConfig>, InviteError> {
    validate_endpoint_ip(*endpoint.ip())?;
    if endpoint.port() == 0 {
        return Err(InviteError::InvalidEndpoint);
    }
    let verifier = Arc::new(PinnedVerifier {
        expected_ip: *endpoint.ip(),
        expected_code: code,
    });
    let config = ClientConfig::builder_with_provider(ring_provider())
        .with_safe_default_protocol_versions()
        .map_err(|_| InviteError::Internal)?
        .dangerous()
        .with_custom_certificate_verifier(verifier)
        .with_no_client_auth();
    let mut config = config;
    // Every connection must run the CA pin and standard WebPKI validation.
    config.resumption = rustls::client::Resumption::disabled();
    Ok(Arc::new(config))
}

pub fn short_code_client_connection(
    endpoint: SocketAddrV4,
    code: RoomShortCode,
) -> Result<ClientConnection, InviteError> {
    let config = short_code_client_config(endpoint, code)?;
    ClientConnection::new(
        config,
        ServerName::IpAddress(IpAddr::V4(endpoint.ip().to_owned()).into()),
    )
    .map_err(|_| InviteError::Internal)
}

#[cfg(test)]
mod tests {
    use super::*;
    use rustls::ServerConnection;

    const TEST_PORT: u16 = 18790;

    fn test_creds() -> HostVpnCredentials {
        HostVpnCredentials::generate(Ipv4Addr::LOCALHOST).expect("test room creds")
    }

    fn test_invite() -> (HostVpnCredentials, String) {
        let creds = test_creds();
        let bound = SocketAddrV4::new(Ipv4Addr::LOCALHOST, TEST_PORT);
        let invite = creds.invite_for(bound).expect("test invite");
        (creds, invite)
    }

    /// Pump TLS records between an in-memory client/server pair until both
    /// finish the handshake or either side rejects. Returns the rejecting
    /// side as a redacted string.
    fn drive_handshake(
        client: &mut ClientConnection,
        server: &mut ServerConnection,
    ) -> Result<(), String> {
        for _ in 0..50 {
            if !client.is_handshaking() && !server.is_handshaking() {
                return Ok(());
            }
            let mut c2s = Vec::new();
            client
                .write_tls(&mut c2s)
                .map_err(|_| "client write".to_string())?;
            if !c2s.is_empty() {
                server
                    .read_tls(&mut &c2s[..])
                    .map_err(|_| "server read".to_string())?;
                server
                    .process_new_packets()
                    .map_err(|_| "server reject".to_string())?;
            }
            let mut s2c = Vec::new();
            server
                .write_tls(&mut s2c)
                .map_err(|_| "server write".to_string())?;
            if !s2c.is_empty() {
                client
                    .read_tls(&mut &s2c[..])
                    .map_err(|_| "client read".to_string())?;
                client
                    .process_new_packets()
                    .map_err(|_| "client reject".to_string())?;
            }
            if c2s.is_empty() && s2c.is_empty() {
                return Err("handshake stalled".to_string());
            }
        }
        Err("handshake did not converge".to_string())
    }

    fn client_server_pair(
        creds: &HostVpnCredentials,
        invite: &RoomInvite,
    ) -> (ClientConnection, ServerConnection) {
        let client = invite.client_connection().expect("client conn");
        let server = ServerConnection::new(creds.server_config()).expect("server conn");
        (client, server)
    }

    #[test]
    fn roundtrip_handshake_ok() {
        let (creds, text) = test_invite();
        assert!(text.starts_with(INVITE_PREFIX));
        assert!(text.len() <= INVITE_MAX_LEN);
        let invite = RoomInvite::parse(&text).expect("parse own invite");
        assert_eq!(invite.host_ip(), Ipv4Addr::LOCALHOST);
        assert_eq!(invite.port(), TEST_PORT);
        assert_eq!(
            invite.socket_addr(),
            SocketAddrV4::new(Ipv4Addr::LOCALHOST, TEST_PORT)
        );
        assert_eq!(invite.expires_at_unix(), creds.expires_at_unix());
        let (mut client, mut server) = client_server_pair(&creds, &invite);
        drive_handshake(&mut client, &mut server).expect("good handshake");
        assert!(!client.is_handshaking() && !server.is_handshaking());
    }

    #[test]
    fn short_code_lane_handshake_and_legacy_chain_compatibility() {
        let (creds, text) = test_invite();
        let parsed = RoomInvite::parse(&text).unwrap();
        let code: RoomShortCode = creds.short_code().to_string().parse().unwrap();
        assert_eq!(code, creds.short_code());
        let display = creds.short_code().to_string();
        assert_eq!(
            display
                .to_ascii_lowercase()
                .replace('-', "")
                .parse::<RoomShortCode>()
                .unwrap(),
            creds.short_code()
        );
        let chars: Vec<_> = display.chars().filter(|c| *c != '-').collect();
        let spaced = chars
            .iter()
            .map(char::to_ascii_lowercase)
            .collect::<Vec<_>>()
            .chunks(2)
            .map(|chunk| chunk.iter().collect::<String>())
            .collect::<Vec<_>>()
            .join(" ");
        assert_eq!(spaced.parse::<RoomShortCode>().unwrap(), creds.short_code());
        let mut client = short_code_client_connection(parsed.socket_addr(), code).unwrap();
        let mut server = ServerConnection::new(creds.server_config()).unwrap();
        drive_handshake(&mut client, &mut server).expect("short-code handshake");
    }

    #[test]
    fn short_code_mismatch_rejects_foreign_authority() {
        let (host, _) = test_invite();
        let foreign = test_creds();
        let endpoint = SocketAddrV4::new(Ipv4Addr::LOCALHOST, TEST_PORT);
        let mut client = short_code_client_connection(endpoint, foreign.short_code()).unwrap();
        let mut server = ServerConnection::new(host.server_config()).unwrap();
        assert!(drive_handshake(&mut client, &mut server).is_err());
    }

    #[test]
    fn public_victim_code_does_not_authorize_foreign_leaf() {
        // Even knowing a victim's public CA code cannot authenticate a leaf
        // issued by a different authority.
        let victim = test_creds();
        let attacker = test_creds();
        let endpoint = SocketAddrV4::new(Ipv4Addr::LOCALHOST, TEST_PORT);
        let mut client = short_code_client_connection(endpoint, victim.short_code()).unwrap();
        let mut server = ServerConnection::new(attacker.server_config()).unwrap();
        assert!(drive_handshake(&mut client, &mut server).is_err());
    }

    #[test]
    fn short_code_rejects_wrong_ip_and_expired_leaf() {
        let creds = test_creds();
        let wrong_ip = SocketAddrV4::new(Ipv4Addr::new(192, 168, 1, 2), TEST_PORT);
        let mut client = short_code_client_connection(wrong_ip, creds.short_code()).unwrap();
        let mut server = ServerConnection::new(creds.server_config()).unwrap();
        assert!(drive_handshake(&mut client, &mut server).is_err());

        let now = OffsetDateTime::now_utc();
        let expired = HostVpnCredentials::generate_inner(
            Ipv4Addr::LOCALHOST,
            now - Duration::seconds((ROOM_VALIDITY_SECS + 7200) as i64),
            now - Duration::seconds(3600),
        )
        .unwrap();
        let endpoint = SocketAddrV4::new(Ipv4Addr::LOCALHOST, TEST_PORT);
        let mut client = short_code_client_connection(endpoint, expired.short_code()).unwrap();
        let mut server = ServerConnection::new(expired.server_config()).unwrap();
        assert!(drive_handshake(&mut client, &mut server).is_err());
    }

    #[test]
    fn verifier_bounds_and_requires_single_ca_before_hashing() {
        let creds = test_creds();
        let verifier = PinnedVerifier {
            expected_ip: Ipv4Addr::LOCALHOST,
            expected_code: creds.short_code(),
        };
        let leaf = CertificateDer::from(vec![1]);
        let ca = CertificateDer::from(creds.ca_der.clone());
        let name = ServerName::IpAddress(Ipv4Addr::LOCALHOST.into());
        let now = UnixTime::now();
        assert!(verifier
            .verify_server_cert(&leaf, &[], &name, &[], now)
            .is_err());
        assert!(verifier
            .verify_server_cert(&leaf, &[ca.clone(), ca.clone()], &name, &[], now)
            .is_err());
        assert!(verifier
            .verify_server_cert(
                &leaf,
                &[CertificateDer::from(vec![0; MAX_CA_DER_LEN + 1])],
                &name,
                &[],
                now
            )
            .is_err());
        assert!(verifier
            .verify_server_cert(
                &CertificateDer::from(vec![0; MAX_LEAF_DER_LEN + 1]),
                &[ca],
                &name,
                &[],
                now
            )
            .is_err());
    }

    #[test]
    fn short_code_rejects_malformed_inputs_and_bad_endpoint() {
        assert!("123456".parse::<RoomShortCode>().is_err());
        assert!("0000-0000-000".parse::<RoomShortCode>().is_err());
        assert!("0000-0000-0000-extra".parse::<RoomShortCode>().is_err());
        assert!(("0".repeat(100_000)).parse::<RoomShortCode>().is_err());
        let (creds, text) = test_invite();
        let endpoint = RoomInvite::parse(&text).unwrap().socket_addr();
        assert!(matches!(
            short_code_client_connection(
                SocketAddrV4::new(Ipv4Addr::UNSPECIFIED, TEST_PORT),
                creds.short_code()
            ),
            Err(InviteError::InvalidEndpoint)
        ));
        assert!(matches!(
            short_code_client_connection(SocketAddrV4::new(*endpoint.ip(), 0), creds.short_code()),
            Err(InviteError::InvalidEndpoint)
        ));
    }

    #[test]
    fn wrong_authority_rejected() {
        // Room A server, room B invite: disjoint CAs must not cross-trust.
        let creds_a = test_creds();
        let creds_b = test_creds();
        assert_ne!(creds_a.ca_der, creds_b.ca_der, "fresh CA per room");
        let invite_b_text = creds_b
            .invite_for(SocketAddrV4::new(Ipv4Addr::LOCALHOST, TEST_PORT))
            .unwrap();
        let invite_b = RoomInvite::parse(&invite_b_text).unwrap();
        let (mut client, mut server) = client_server_pair(&creds_a, &invite_b);
        assert!(drive_handshake(&mut client, &mut server).is_err());
    }

    #[test]
    fn wrong_ip_rejected() {
        // Same CA, but the client expects an IP the leaf was not issued for:
        // the standard verifier must fail on the IP SAN.
        let (creds, text) = test_invite();
        let invite = RoomInvite::parse(&text).unwrap();
        let mut roots = RootCertStore::empty();
        roots
            .add(CertificateDer::from(invite.ca_der.clone()))
            .unwrap();
        let config = ClientConfig::builder_with_provider(ring_provider())
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_root_certificates(roots)
            .with_no_client_auth();
        let wrong_name = ServerName::IpAddress(IpAddr::V4(Ipv4Addr::new(127, 0, 0, 2)).into());
        let mut client = ClientConnection::new(Arc::new(config), wrong_name).unwrap();
        let mut server = ServerConnection::new(creds.server_config()).unwrap();
        assert!(drive_handshake(&mut client, &mut server).is_err());
    }

    #[test]
    fn expired_cert_and_invite_rejected() {
        // A room minted entirely in the past: parse refuses it (expiry), and
        // even bypassing the invite the standard verifier refuses the leaf.
        let now = OffsetDateTime::now_utc();
        let past = HostVpnCredentials::generate_inner(
            Ipv4Addr::LOCALHOST,
            now - Duration::seconds((ROOM_VALIDITY_SECS + 7200) as i64),
            now - Duration::seconds(3600),
        )
        .expect("past room builds (expiry enforced at mint/parse/handshake)");
        // Minting from an expired room is refused: rotate instead.
        assert_eq!(
            past.invite_for(SocketAddrV4::new(Ipv4Addr::LOCALHOST, TEST_PORT)),
            Err(InviteError::Expired)
        );
        // A hand-encoded invite with a past `exp` parses to Expired.
        let payload = InvitePayload {
            v: INVITE_VERSION,
            ip: Ipv4Addr::LOCALHOST.to_string(),
            port: TEST_PORT,
            ca: base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(&past.ca_der),
            exp: past.expires_at_unix(),
        };
        let json = serde_json::to_vec(&payload).unwrap();
        let mut text = String::from(INVITE_PREFIX);
        base64::engine::general_purpose::URL_SAFE_NO_PAD.encode_string(json, &mut text);
        assert_eq!(RoomInvite::parse(&text), Err(InviteError::Expired));
        // And the leaf itself fails standard verification (no grace bypass).
        let mut roots = RootCertStore::empty();
        roots
            .add(CertificateDer::from(past.ca_der.clone()))
            .unwrap();
        let config = ClientConfig::builder_with_provider(ring_provider())
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_root_certificates(roots)
            .with_no_client_auth();
        let name = ServerName::IpAddress(IpAddr::V4(Ipv4Addr::LOCALHOST).into());
        let mut client = ClientConnection::new(Arc::new(config), name).unwrap();
        let mut server = ServerConnection::new(past.server_config()).unwrap();
        assert!(drive_handshake(&mut client, &mut server).is_err());
    }

    #[test]
    fn endpoint_rules_mirror_sibling() {
        // Accept: RFC1918, overlay 25/8 + 26/8, loopback test path.
        for ok in [
            "10.0.0.5",
            "192.168.1.20",
            "172.16.0.9",
            "25.10.0.5",
            "26.0.0.7",
            "127.0.0.1",
        ] {
            let ip: Ipv4Addr = ok.parse().unwrap();
            assert!(validate_endpoint_ip(ip).is_ok(), "{ok}");
            assert!(HostVpnCredentials::generate(ip).is_ok(), "{ok}");
        }
        // Refuse: wildcard, multicast, broadcast, reserved, other loopback.
        for bad in [
            "0.0.0.0",
            "224.0.0.1",
            "255.255.255.255",
            "240.0.0.1",
            "127.0.0.2",
        ] {
            let ip: Ipv4Addr = bad.parse().unwrap();
            assert!(validate_endpoint_ip(ip).is_err(), "{bad}");
            assert!(HostVpnCredentials::generate(ip).is_err(), "{bad}");
        }
        // invite_for binds to the signed IP only, and never port 0.
        let creds = test_creds();
        assert_eq!(
            creds.invite_for(SocketAddrV4::new(Ipv4Addr::new(192, 168, 1, 2), TEST_PORT)),
            Err(InviteError::EndpointMismatch)
        );
        assert_eq!(
            creds.invite_for(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0)),
            Err(InviteError::InvalidEndpoint)
        );
    }

    #[test]
    fn malformed_inputs_rejected_without_leaks() {
        let (_, text) = test_invite();
        let body = &text[INVITE_PREFIX.len()..];
        let raw = base64::engine::general_purpose::URL_SAFE_NO_PAD
            .decode(body)
            .unwrap();
        let mut payload: serde_json::Value = serde_json::from_slice(&raw).unwrap();

        let mut cases: Vec<(String, String)> = vec![
            ("empty".into(), String::new()),
            ("prefix only".into(), INVITE_PREFIX.into()),
            ("wrong prefix".into(), format!("gdvpn2.{body}")),
            (
                "bad base64".into(),
                format!("{INVITE_PREFIX}!!!not-base64!!!"),
            ),
            ("truncated".into(), text[..text.len() - 8].into()),
            ("empty json".into(), {
                let mut s = String::from(INVITE_PREFIX);
                base64::engine::general_purpose::URL_SAFE_NO_PAD.encode_string(b"{}", &mut s);
                s
            }),
            (
                "oversized".into(),
                format!("{INVITE_PREFIX}{}", "A".repeat(INVITE_MAX_LEN)),
            ),
            ("dns name".into(), {
                let mut p = payload.clone();
                p["ip"] = serde_json::Value::String("overlay.local".into());
                encode_payload(&p)
            }),
            ("wildcard ip".into(), {
                let mut p = payload.clone();
                p["ip"] = serde_json::Value::String("0.0.0.0".into());
                encode_payload(&p)
            }),
            ("zero port".into(), {
                let mut p = payload.clone();
                p["port"] = serde_json::Value::from(0);
                encode_payload(&p)
            }),
            ("bad ca bytes".into(), {
                let mut p = payload.clone();
                p["ca"] = serde_json::Value::String(
                    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(b"not-a-cert"),
                );
                encode_payload(&p)
            }),
            ("unknown field".into(), {
                let mut p = payload.clone();
                p["pwd"] = serde_json::Value::String("secret".into());
                encode_payload(&p)
            }),
            ("wrong version".into(), {
                let mut p = payload.clone();
                p["v"] = serde_json::Value::from(2);
                encode_payload(&p)
            }),
            ("implausible expiry".into(), {
                let mut p = payload.clone();
                p["exp"] = serde_json::Value::from(now_unix() + ROOM_VALIDITY_SECS * 30);
                encode_payload(&p)
            }),
        ];
        // Expired `exp` (valid shape otherwise) → Expired.
        payload["exp"] = serde_json::Value::from(now_unix().saturating_sub(60));
        cases.push(("expired".into(), encode_payload(&payload)));

        for (name, input) in cases {
            let err = RoomInvite::parse(&input).expect_err(&format!("{name} must fail"));
            let shown = format!("{err}");
            assert!(!shown.is_empty(), "{name}");
            // Redaction: fixed messages never echo the input or fragments.
            if !input.is_empty() {
                assert!(!shown.contains(&input), "{name} leaks input");
            }
            if input.len() > 16 {
                assert!(!shown.contains(&input[..16]), "{name} leaks fragment");
            }
        }

        fn encode_payload(v: &serde_json::Value) -> String {
            let json = serde_json::to_vec(v).unwrap();
            let mut s = String::from(INVITE_PREFIX);
            base64::engine::general_purpose::URL_SAFE_NO_PAD.encode_string(json, &mut s);
            s
        }
    }

    #[test]
    fn invite_carries_only_public_values() {
        let (_, text) = test_invite();
        let body = text.strip_prefix(INVITE_PREFIX).unwrap();
        let raw = base64::engine::general_purpose::URL_SAFE_NO_PAD
            .decode(body)
            .unwrap();
        let value: serde_json::Value = serde_json::from_slice(&raw).unwrap();
        let obj = value.as_object().unwrap();
        let mut keys: Vec<&str> = obj.keys().map(|k| k.as_str()).collect();
        keys.sort_unstable();
        // No password, no private key, no token: exactly the public set.
        assert_eq!(keys, ["ca", "exp", "ip", "port", "v"]);

        let invite = RoomInvite::parse(&text).unwrap();
        let cloned = invite.clone();
        assert_eq!(cloned.host_ip(), invite.host_ip());
        assert_eq!(cloned.port(), invite.port());
        assert_eq!(cloned.expires_at_unix(), invite.expires_at_unix());

        // Debug paths stay redacted: no CA bytes, no PEM markers.
        let debug = format!("{invite:?}");
        assert!(!debug.contains("BEGIN"));
        let ca_b64 = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(&invite.ca_der);
        assert!(!debug.contains(&ca_b64[..16.min(ca_b64.len())]));
        let creds_debug = format!("{:?}", test_creds());
        assert!(!creds_debug.contains("BEGIN"));
    }
}
