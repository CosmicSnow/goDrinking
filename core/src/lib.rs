//! goDrinking Sala core: serialized lifecycle, native WebRTC media, signaling.
//!
//! No UI, no Tauri, no GStreamer. The [`owner`] serializes every command
//! under one lock (immutable snapshots, fenced completions, idempotent
//! stop); [`media`] owns OpenH264 encode/decode and `webrtc`-crate
//! PeerConnections (encode once, fanout per watcher); [`signal`] speaks
//! REST + WebSocket to `server/` and never sends media.
//!
//! The core emits snapshots and events for future UI layers to poll or
//! subscribe to — never the reverse.

pub mod gamepad;
pub mod ids;
pub mod media;
pub mod owner;
pub mod pyrowave_rtc;
pub mod pyrowave_profile;
pub mod pyrowave_wire;
pub mod room_invite;
pub mod signal;
pub mod state;
pub mod trace;
// Private: hardware backend surface is `media::{EngineKind, VideoEncoder}`;
// objc2/MF types never leak past `vt.rs` / `nvenc.rs` / `mfdec.rs`.
mod mfdec;
mod nvenc;
mod vt;
mod worker;
