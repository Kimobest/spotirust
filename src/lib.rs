//! SpotiRust — Ultra-lightweight native Spotify Desktop client in pure Rust.
//!
//! Architecture:
//! - [`auth`] — OAuth 2.0 PKCE login, loopback callback, local token persistence & refresh.
//! - [`api`] — Spotify Web API client (playlists, liked songs, search, cover art) + offline demo catalog.
//! - [`player`] — Decoupled Tokio audio engine (`librespot-core`, `librespot-playback`, `librespot-metadata`).
//! - [`ui`] — Native GPU-accelerated `egui` audio-console interface communicating via `mpsc` channels.

pub mod api;
pub mod auth;
pub mod player;
pub mod ui;
