//! Decoupled async Spotify audio engine powered by `librespot-core`,
//! `librespot-playback` (`rodio` backend), and `librespot-metadata`.
//!
//! Runs exclusively inside the Tokio runtime and communicates with the `egui`
//! UI thread strictly via `tokio::sync::mpsc` channels so playback and network
//! operations never block frame rendering.

use std::sync::Arc;
use std::time::Duration;

use librespot_core::authentication::Credentials;
use librespot_core::cache::Cache;
use librespot_core::config::SessionConfig;
use librespot_core::session::Session;
use librespot_core::SpotifyUri;
use librespot_metadata::audio::UniqueFields;
use librespot_metadata::{Metadata, Track as MetaTrack};
use librespot_playback::audio_backend;
use librespot_playback::config::{AudioFormat, Bitrate, PlayerConfig};
use librespot_playback::mixer::{self, Mixer, MixerConfig};
use librespot_playback::player::{Player, PlayerEvent, PlayerEventChannel};
use tokio::sync::mpsc;

use crate::api::{accent_from_seed, demo_library, TrackInfo};
use crate::auth;

/// Default initial volume (~78% of `u16::MAX`).
pub const DEFAULT_VOLUME: u16 = 51_118;

/// Commands sent from the UI thread to the background audio engine.
#[derive(Debug, Clone)]
pub enum PlayerCommand {
    /// Play a Spotify track URI directly (e.g., `"spotify:track:..."`).
    Play(String),
    /// Play a specific track with pre-fetched metadata.
    PlayTrack(TrackInfo),
    /// Replace the active queue and begin playback at `start_index`.
    PlayQueue {
        tracks: Vec<TrackInfo>,
        start_index: usize,
    },
    /// Pause audio playback.
    Pause,
    /// Resume paused playback.
    Resume,
    /// Toggle between playing and paused states.
    TogglePlayPause,
    /// Set mixer volume (`0` = mute, `65535` = 100%).
    SetVolume(u16),
    /// Seek to an absolute timestamp in milliseconds.
    Seek(u32),
    /// Advance to the next track in the queue.
    Next,
    /// Restart current track (>3s elapsed) or step to the previous track in the queue.
    Prev,
    /// Connect or reconnect the `librespot` audio session with a Spotify OAuth token.
    Connect { access_token: String },
    /// Disconnect active Spotify audio session.
    Disconnect,
    /// Switch into offline simulated demo playback mode.
    EnableDemoMode,
    /// Cleanly stop the background player loop.
    Shutdown,
}

/// Snapshot of audio engine state pushed back to the UI over `mpsc`.
#[derive(Debug, Clone)]
pub struct PlayerState {
    pub current_track: Option<TrackInfo>,
    pub duration_ms: u32,
    pub progress_ms: u32,
    pub is_playing: bool,
    pub is_loading: bool,
    pub volume: u16,
    pub connected: bool,
    pub demo_mode: bool,
    pub username: Option<String>,
    pub status: String,
    pub last_error: Option<String>,
    pub queue: Vec<TrackInfo>,
    pub queue_index: Option<usize>,
    pub bitrate_kbps: u16,
    pub audio_backend: String,
}

impl Default for PlayerState {
    fn default() -> Self {
        Self {
            current_track: None,
            duration_ms: 0,
            progress_ms: 0,
            is_playing: false,
            is_loading: false,
            volume: DEFAULT_VOLUME,
            connected: false,
            demo_mode: false,
            username: None,
            status: "Ready — Sign in with Spotify or open Demo Mode".to_owned(),
            last_error: None,
            queue: Vec::new(),
            queue_index: None,
            bitrate_kbps: 320,
            audio_backend: "rodio".to_owned(),
        }
    }
}

impl PlayerState {
    /// Returns playback progress normalized to `0.0..=1.0`.
    pub fn progress_ratio(&self) -> f32 {
        if self.duration_ms == 0 {
            0.0
        } else {
            (self.progress_ms as f32 / self.duration_ms as f32).clamp(0.0, 1.0)
        }
    }

    /// Returns volume normalized to `0.0..=1.0`.
    pub fn volume_ratio(&self) -> f32 {
        self.volume as f32 / f32::from(u16::MAX)
    }
}

/// Validates and parses a Spotify track URI (`spotify:track:...`).
pub fn parse_spotify_uri(uri: &str) -> Result<SpotifyUri, String> {
    SpotifyUri::from_uri(uri.trim()).map_err(|e| format!("Invalid Spotify URI '{uri}': {e}"))
}

/// Active `librespot` handles kept purely on the async worker task.
struct ActiveLibrespot {
    session: Session,
    player: Arc<Player>,
    mixer: Arc<dyn Mixer>,
    events: PlayerEventChannel,
}

/// Spawns the background player worker task on the provided Tokio runtime handle.
pub fn spawn_player_worker(
    runtime: &tokio::runtime::Handle,
    initial_demo: bool,
) -> (
    mpsc::Sender<PlayerCommand>,
    mpsc::UnboundedReceiver<PlayerState>,
) {
    let (cmd_tx, cmd_rx) = mpsc::channel(64);
    let (state_tx, state_rx) = mpsc::unbounded_channel();

    runtime.spawn(run_player_loop(cmd_rx, state_tx, initial_demo));

    (cmd_tx, state_rx)
}

/// Main async event loop owning `librespot` and emitting `PlayerState` snapshots.
pub async fn run_player_loop(
    mut cmd_rx: mpsc::Receiver<PlayerCommand>,
    state_tx: mpsc::UnboundedSender<PlayerState>,
    initial_demo: bool,
) {
    let mut state = PlayerState::default();
    let mut active: Option<ActiveLibrespot> = None;

    if initial_demo {
        configure_demo_defaults(&mut state);
    }
    let _ = state_tx.send(state.clone());

    let mut demo_tick = tokio::time::interval(Duration::from_millis(250));
    demo_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    loop {
        tokio::select! {
            maybe_cmd = cmd_rx.recv() => {
                let Some(cmd) = maybe_cmd else {
                    break;
                };
                let should_exit = handle_command(cmd, &mut state, &mut active, &state_tx).await;
                let _ = state_tx.send(state.clone());
                if should_exit {
                    break;
                }
            }
            maybe_evt = recv_player_event(&mut active) => {
                if let Some(evt) = maybe_evt {
                    handle_librespot_event(evt, &mut state, &mut active).await;
                    let _ = state_tx.send(state.clone());
                }
            }
            _ = demo_tick.tick(), if state.demo_mode && state.is_playing => {
                if state.duration_ms > 0 {
                    state.progress_ms = state.progress_ms.saturating_add(250);
                    if state.progress_ms >= state.duration_ms {
                        advance_queue(&mut state, &mut active, 1).await;
                    }
                    let _ = state_tx.send(state.clone());
                }
            }
        }
    }

    if let Some(engine) = active.take() {
        engine.player.stop();
        engine.session.shutdown();
    }
}

async fn recv_player_event(active: &mut Option<ActiveLibrespot>) -> Option<PlayerEvent> {
    match active.as_mut() {
        Some(engine) => engine.events.recv().await,
        None => std::future::pending().await,
    }
}

fn configure_demo_defaults(state: &mut PlayerState) {
    let lib = demo_library();
    let first_tracks = lib
        .tracks_by_playlist
        .get(1)
        .or_else(|| lib.tracks_by_playlist.first())
        .map(|(_, t)| t.clone())
        .unwrap_or_default();

    state.demo_mode = true;
    state.connected = false;
    state.username = Some("Demo Mode".to_owned());
    state.status = "Demo Preview Active — Connect Spotify for full 320 kbps streaming".to_owned();
    state.last_error = None;

    if let Some(first) = first_tracks.first().cloned() {
        state.duration_ms = first.duration_ms;
        state.progress_ms = (first.duration_ms as f32 * 0.34) as u32;
        state.current_track = Some(first);
        state.queue = first_tracks;
        state.queue_index = Some(0);
        state.is_playing = true;
    }
}

async fn handle_command(
    cmd: PlayerCommand,
    state: &mut PlayerState,
    active: &mut Option<ActiveLibrespot>,
    state_tx: &mpsc::UnboundedSender<PlayerState>,
) -> bool {
    match cmd {
        PlayerCommand::Shutdown => return true,

        PlayerCommand::EnableDemoMode => {
            if let Some(engine) = active.take() {
                engine.player.stop();
                engine.session.shutdown();
            }
            configure_demo_defaults(state);
        }

        PlayerCommand::Disconnect => {
            if let Some(engine) = active.take() {
                engine.player.stop();
                engine.session.shutdown();
            }
            state.connected = false;
            state.demo_mode = false;
            state.is_playing = false;
            state.is_loading = false;
            state.username = None;
            state.status = "Signed out".to_owned();
            state.last_error = None;
        }

        PlayerCommand::Connect { access_token } => {
            state.status = "Connecting native librespot audio session...".to_owned();
            state.last_error = None;
            state.is_loading = true;
            let _ = state_tx.send(state.clone());

            if let Some(prev) = active.take() {
                prev.player.stop();
                prev.session.shutdown();
            }

            match connect_librespot(access_token, state.volume).await {
                Ok((engine, username)) => {
                    state.connected = true;
                    state.demo_mode = false;
                    state.is_loading = false;
                    state.username = Some(username.clone());
                    state.status = format!("Connected to Spotify as {username} (320 kbps)");
                    state.last_error = None;
                    *active = Some(engine);
                }
                Err(err) => {
                    state.connected = false;
                    state.is_loading = false;
                    state.status = "Audio session connection failed".to_owned();
                    state.last_error = Some(err);
                }
            }
        }

        PlayerCommand::Play(uri) => {
            play_raw_uri(&uri, state, active).await;
        }

        PlayerCommand::PlayTrack(track) => {
            state.queue = vec![track.clone()];
            state.queue_index = Some(0);
            load_and_play_track(track, state, active).await;
        }

        PlayerCommand::PlayQueue {
            tracks,
            start_index,
        } => {
            if tracks.is_empty() {
                return false;
            }
            let idx = start_index.min(tracks.len() - 1);
            let chosen = tracks[idx].clone();
            state.queue = tracks;
            state.queue_index = Some(idx);
            load_and_play_track(chosen, state, active).await;
        }

        PlayerCommand::Pause => {
            if let Some(engine) = active.as_ref() {
                engine.player.pause();
            }
            state.is_playing = false;
            if state.demo_mode {
                state.status = "Demo Preview — Paused".to_owned();
            }
        }

        PlayerCommand::Resume => {
            if let Some(engine) = active.as_ref() {
                engine.player.play();
            }
            if state.current_track.is_some() {
                state.is_playing = true;
                if state.demo_mode {
                    state.status = "Demo Preview — Playing".to_owned();
                }
            }
        }

        PlayerCommand::TogglePlayPause => {
            if state.is_playing {
                if let Some(engine) = active.as_ref() {
                    engine.player.pause();
                }
                state.is_playing = false;
            } else if state.current_track.is_some() {
                if let Some(engine) = active.as_ref() {
                    engine.player.play();
                }
                state.is_playing = true;
            }
        }

        PlayerCommand::SetVolume(vol) => {
            state.volume = vol;
            if let Some(engine) = active.as_ref() {
                engine.mixer.set_volume(vol);
            }
        }

        PlayerCommand::Seek(pos_ms) => {
            let clamped = if state.duration_ms > 0 {
                pos_ms.min(state.duration_ms)
            } else {
                pos_ms
            };
            state.progress_ms = clamped;
            if let Some(engine) = active.as_ref() {
                engine.player.seek(clamped);
            }
        }

        PlayerCommand::Next => {
            advance_queue(state, active, 1).await;
        }

        PlayerCommand::Prev => {
            if state.progress_ms > 3_000 {
                state.progress_ms = 0;
                if let Some(engine) = active.as_ref() {
                    engine.player.seek(0);
                }
            } else {
                advance_queue(state, active, -1).await;
            }
        }
    }

    false
}

async fn connect_librespot(
    access_token: String,
    initial_volume: u16,
) -> Result<(ActiveLibrespot, String), String> {
    let cache_root = auth::cache_dir();
    let cache = Cache::new(
        Some(cache_root.join("credentials")),
        Some(cache_root.join("volume")),
        Some(cache_root.join("audio")),
        Some(256 * 1024 * 1024),
    )
    .ok();

    let session_config = SessionConfig::default();
    let session = Session::new(session_config, cache);
    let credentials = Credentials::with_access_token(access_token);

    session.connect(credentials, true).await.map_err(|e| {
        format!("Spotify login failed (Premium account required for audio streaming): {e}")
    })?;

    let mixer_factory =
        mixer::find(None).ok_or_else(|| "No librespot audio mixer available".to_owned())?;
    let mixer = mixer_factory(MixerConfig::default())
        .map_err(|e| format!("Failed to initialize software mixer: {e}"))?;
    mixer.set_volume(initial_volume);

    let sink_builder = audio_backend::find(None)
        .ok_or_else(|| "No native audio backend (rodio) available".to_owned())?;

    let player_config = PlayerConfig {
        bitrate: Bitrate::Bitrate320,
        gapless: true,
        normalisation: true,
        position_update_interval: Some(Duration::from_millis(500)),
        ..PlayerConfig::default()
    };

    let player = Player::new(
        player_config,
        session.clone(),
        mixer.get_soft_volume(),
        move || (sink_builder)(None, AudioFormat::default()),
    );
    let events = player.get_player_event_channel();
    let username = session.username();

    Ok((
        ActiveLibrespot {
            session,
            player,
            mixer,
            events,
        },
        if username.is_empty() {
            "Spotify Listener".to_owned()
        } else {
            username
        },
    ))
}

async fn play_raw_uri(uri: &str, state: &mut PlayerState, active: &mut Option<ActiveLibrespot>) {
    let parsed_uri = match parse_spotify_uri(uri) {
        Ok(u) => u,
        Err(err) => {
            state.last_error = Some(err);
            return;
        }
    };

    // Look up track metadata in existing queue or demo library first.
    if let Some(existing) = state.queue.iter().find(|t| t.uri == uri).cloned() {
        load_and_play_track(existing, state, active).await;
        return;
    }

    if state.demo_mode {
        let lib = demo_library();
        if let Some(demo_match) = lib
            .tracks_by_playlist
            .iter()
            .flat_map(|(_, ts)| ts.iter())
            .find(|t| t.uri == uri)
            .cloned()
        {
            load_and_play_track(demo_match, state, active).await;
            return;
        }
    }

    // If connected to librespot, enrich metadata via librespot-metadata directly.
    let mut track = TrackInfo {
        id: uri.rsplit(':').next().unwrap_or(uri).to_owned(),
        uri: uri.to_owned(),
        title: "Loading track...".to_owned(),
        artist: "Spotify".to_owned(),
        album: String::new(),
        duration_ms: 0,
        cover_url: None,
        explicit: false,
        track_number: 1,
        palette_rgb: accent_from_seed(uri),
    };

    if let Some(engine) = active.as_ref() {
        if let Ok(meta) = MetaTrack::get(&engine.session, &parsed_uri).await {
            let artists = meta
                .artists
                .iter()
                .map(|a| a.name.as_str())
                .collect::<Vec<_>>()
                .join(", ");
            track.title = meta.name;
            track.artist = if artists.is_empty() {
                "Unknown Artist".to_owned()
            } else {
                artists
            };
            track.album = meta.album.name;
            track.duration_ms = meta.duration.max(0) as u32;
            track.palette_rgb = accent_from_seed(&track.album);
        }
    }

    load_and_play_track(track, state, active).await;
}

async fn load_and_play_track(
    track: TrackInfo,
    state: &mut PlayerState,
    active: &mut Option<ActiveLibrespot>,
) {
    state.last_error = None;
    state.duration_ms = track.duration_ms;
    state.progress_ms = 0;

    if let Some(engine) = active.as_ref() {
        match parse_spotify_uri(&track.uri) {
            Ok(uri) => {
                state.is_loading = true;
                state.is_playing = true;
                state.status = format!("Streaming: {} — {}", track.title, track.artist);
                state.current_track = Some(track);
                engine.player.load(uri, true, 0);
            }
            Err(err) => {
                state.last_error = Some(err);
                state.is_playing = false;
            }
        }
    } else if state.demo_mode {
        state.is_loading = false;
        state.is_playing = true;
        state.status = format!("Demo Preview: {} — {}", track.title, track.artist);
        state.current_track = Some(track);
    } else {
        state.current_track = Some(track);
        state.is_playing = false;
        state.last_error = Some(
            "Sign in with Spotify Premium (or click Try Demo Mode) to start playback".to_owned(),
        );
    }
}

async fn advance_queue(
    state: &mut PlayerState,
    active: &mut Option<ActiveLibrespot>,
    delta: isize,
) {
    if state.queue.is_empty() {
        state.is_playing = false;
        return;
    }
    let len = state.queue.len() as isize;
    let current = state.queue_index.unwrap_or(0) as isize;
    let next_idx = (current + delta).rem_euclid(len) as usize;
    state.queue_index = Some(next_idx);
    let next_track = state.queue[next_idx].clone();
    load_and_play_track(next_track, state, active).await;
}

async fn handle_librespot_event(
    event: PlayerEvent,
    state: &mut PlayerState,
    active: &mut Option<ActiveLibrespot>,
) {
    match event {
        PlayerEvent::Loading { .. } => {
            state.is_loading = true;
        }
        PlayerEvent::Playing { position_ms, .. } => {
            state.is_loading = false;
            state.is_playing = true;
            state.progress_ms = position_ms;
            if let Some(t) = &state.current_track {
                state.status = format!("Playing: {} — {}", t.title, t.artist);
            }
        }
        PlayerEvent::Paused { position_ms, .. } => {
            state.is_loading = false;
            state.is_playing = false;
            state.progress_ms = position_ms;
            state.status = "Paused".to_owned();
        }
        PlayerEvent::Stopped { .. } => {
            state.is_loading = false;
            state.is_playing = false;
            state.progress_ms = 0;
        }
        PlayerEvent::PositionChanged { position_ms, .. }
        | PlayerEvent::PositionCorrection { position_ms, .. }
        | PlayerEvent::Seeked { position_ms, .. } => {
            state.progress_ms = position_ms;
        }
        PlayerEvent::VolumeChanged { volume } => {
            state.volume = volume;
        }
        PlayerEvent::TrackChanged { audio_item } => {
            let (artist, album) = match &audio_item.unique_fields {
                UniqueFields::Track { artists, album, .. } => {
                    let names = artists
                        .0
                        .iter()
                        .map(|a| a.name.as_str())
                        .collect::<Vec<_>>()
                        .join(", ");
                    (names, album.clone())
                }
                UniqueFields::Episode { show_name, .. } => {
                    (show_name.clone(), "Podcast".to_owned())
                }
                UniqueFields::Local { artists, album, .. } => (
                    artists.clone().unwrap_or_else(|| "Local".to_owned()),
                    album.clone().unwrap_or_default(),
                ),
            };
            let cover_url = audio_item.covers.first().map(|c| c.url.clone());
            state.duration_ms = audio_item.duration_ms;
            state.current_track = Some(TrackInfo {
                id: audio_item
                    .uri
                    .rsplit(':')
                    .next()
                    .unwrap_or(&audio_item.uri)
                    .to_owned(),
                uri: audio_item.uri,
                title: audio_item.name,
                artist,
                album: album.clone(),
                duration_ms: audio_item.duration_ms,
                cover_url,
                explicit: audio_item.is_explicit,
                track_number: 1,
                palette_rgb: accent_from_seed(&album),
            });
        }
        PlayerEvent::EndOfTrack { .. } => {
            advance_queue(state, active, 1).await;
        }
        PlayerEvent::Unavailable { track_id, .. } => {
            state.is_loading = false;
            state.is_playing = false;
            state.last_error = Some(format!("Track unavailable for playback: {track_id:?}"));
        }
        PlayerEvent::SessionConnected { user_name, .. } => {
            state.connected = true;
            if !user_name.is_empty() {
                state.username = Some(user_name);
            }
        }
        PlayerEvent::SessionDisconnected { .. } => {
            state.connected = false;
            state.is_playing = false;
            state.status = "Spotify session disconnected".to_owned();
        }
        _ => {}
    }
}
