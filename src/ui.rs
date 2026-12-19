//! Native GPU-accelerated `egui` UI for SpotiRust.
//!
//! Designed around a dark studio audio-console aesthetic with custom vector
//! controls, procedural vinyl artwork medallions, an ambient spectrum meter,
//! and zero blocking work on the UI thread.

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::time::{Duration, Instant};

use eframe::egui::{
    self, Align, Color32, ColorImage, CornerRadius, FontId, Frame, Id, Key, Layout, Margin, Pos2,
    Rect, RichText, ScrollArea, Sense, Stroke, TextureHandle, TextureOptions, Ui, Vec2,
};
use tokio::sync::mpsc;

use crate::api::{
    demo_library, format_duration_ms, search_demo_tracks, DemoLibrary, PlaylistSummary, TrackInfo,
    UserProfile, LIKED_SONGS_PLAYLIST_ID,
};
use crate::auth::{self, StoredAuth, DEFAULT_REDIRECT_URI};
use crate::player::{PlayerCommand, PlayerState, DEFAULT_VOLUME};

// ---------------------------------------------------------------------------
// Palette & Visual Constants
// ---------------------------------------------------------------------------

const BG_VOID: Color32 = Color32::from_rgb(7, 10, 15);
const BG_DECK: Color32 = Color32::from_rgb(13, 18, 25);
const BG_PANEL: Color32 = Color32::from_rgb(18, 25, 36);
const BG_ELEVATED: Color32 = Color32::from_rgb(24, 34, 48);
const BG_HOVER: Color32 = Color32::from_rgb(28, 40, 56);
const BORDER_SUBTLE: Color32 = Color32::from_rgb(31, 43, 59);
const BORDER_BRIGHT: Color32 = Color32::from_rgb(48, 66, 90);

const EMERALD: Color32 = Color32::from_rgb(29, 185, 84);
const EMERALD_GLOW: Color32 = Color32::from_rgb(44, 230, 109);
const EMERALD_SOFT: Color32 = Color32::from_rgb(15, 42, 26);
const RUST_EMBER: Color32 = Color32::from_rgb(249, 115, 22);
const RUST_SOFT: Color32 = Color32::from_rgb(48, 25, 12);
const DANGER: Color32 = Color32::from_rgb(244, 63, 94);

const TEXT_PRI: Color32 = Color32::from_rgb(241, 245, 249);
const TEXT_SEC: Color32 = Color32::from_rgb(148, 163, 184);
const TEXT_DIM: Color32 = Color32::from_rgb(100, 116, 139);

#[inline]
fn mk_stroke(width: f32, color: Color32) -> Stroke {
    Stroke::new(width, color)
}

// ---------------------------------------------------------------------------
// Async API Bridge Messages (UI <-> Tokio API Task)
// ---------------------------------------------------------------------------

/// Requests dispatched from the UI thread to the background Spotify Web API task.
#[derive(Debug, Clone)]
pub enum ApiCommand {
    /// Attempt to restore persisted OAuth credentials on startup.
    RestoreSession,
    /// Launch interactive browser PKCE login for `client_id`.
    LoginPkce {
        client_id: String,
        redirect_uri: String,
    },
    /// Authenticate with a manually pasted OAuth Bearer token.
    LoginManualToken {
        access_token: String,
        client_id: String,
    },
    /// Refresh playlists for the active session.
    RefreshPlaylists,
    /// Load tracks inside a playlist (or Liked Songs).
    LoadPlaylistTracks { playlist_id: String },
    /// Search tracks via Spotify Web API.
    SearchTracks { query: String },
    /// Download remote cover art bytes for a track/playlist thumbnail.
    FetchCoverArt { url: String },
    /// Sign out and delete saved OAuth tokens.
    SignOut,
}

/// Responses pushed from the background Spotify Web API task to the UI thread.
#[derive(Debug)]
pub enum ApiEvent {
    /// No local OAuth session was saved at startup.
    NoSavedSession,
    /// OAuth login / restore succeeded; carries fresh token + profile.
    AuthReady {
        auth: StoredAuth,
        profile: UserProfile,
    },
    /// Auth flow failed with a user-readable error.
    AuthFailed(String),
    /// User's playlists fetched.
    PlaylistsLoaded(Vec<PlaylistSummary>),
    /// Playlist tracks fetched.
    PlaylistTracksLoaded {
        playlist_id: String,
        tracks: Vec<TrackInfo>,
    },
    /// Search results fetched.
    SearchResults {
        query: String,
        tracks: Vec<TrackInfo>,
    },
    /// Decoded RGBA cover image ready for GPU texture upload.
    CoverArtLoaded {
        url: String,
        width: usize,
        height: usize,
        rgba: Vec<u8>,
    },
    /// Non-fatal API notice/error.
    ApiError(String),
    /// Signed out cleanly.
    SignedOut,
}

/// Runtime launch options passed from CLI arguments.
#[derive(Debug, Clone, Default)]
pub struct LaunchConfig {
    pub demo_mode: bool,
    pub screenshot_path: Option<PathBuf>,
}

// ---------------------------------------------------------------------------
// Main eframe Application State
// ---------------------------------------------------------------------------

pub struct SpotiRustApp {
    player_tx: mpsc::Sender<PlayerCommand>,
    player_rx: mpsc::UnboundedReceiver<PlayerState>,
    api_tx: mpsc::Sender<ApiCommand>,
    api_rx: mpsc::UnboundedReceiver<ApiEvent>,

    player: PlayerState,
    profile: Option<UserProfile>,
    playlists: Vec<PlaylistSummary>,
    selected_playlist_id: Option<String>,
    tracks: Vec<TrackInfo>,

    search_query: String,
    last_submitted_search: String,
    search_dirty_since: Option<Instant>,
    showing_search: bool,
    search_results: Vec<TrackInfo>,
    is_fetching_tracks: bool,

    // Demo data cache for instant offline mode
    demo_lib: DemoLibrary,

    // Auth modal inputs & state
    show_auth_modal: bool,
    client_id_input: String,
    redirect_uri_input: String,
    manual_token_input: String,
    show_manual_token_box: bool,
    auth_busy: bool,
    notice_banner: Option<(String, bool)>, // (message, is_error)

    // Volume mute memory
    muted_prev_volume: u16,

    // Remote cover textures cache (bounded so RAM stays tiny)
    cover_textures: HashMap<String, TextureHandle>,
    cover_requested: HashSet<String>,

    // Animation & screenshot helpers
    started_at: Instant,
    frame_count: u64,
    screenshot_path: Option<PathBuf>,
    screenshot_requested: bool,
    focus_search_next_frame: bool,
}

impl SpotiRustApp {
    pub fn new(
        cc: &eframe::CreationContext<'_>,
        player_tx: mpsc::Sender<PlayerCommand>,
        player_rx: mpsc::UnboundedReceiver<PlayerState>,
        api_tx: mpsc::Sender<ApiCommand>,
        api_rx: mpsc::UnboundedReceiver<ApiEvent>,
        launch: LaunchConfig,
    ) -> Self {
        apply_spotirust_theme(&cc.egui_ctx);

        let demo_lib = demo_library();
        let mut app = Self {
            player_tx,
            player_rx,
            api_tx,
            api_rx,
            player: PlayerState::default(),
            profile: None,
            playlists: Vec::new(),
            selected_playlist_id: None,
            tracks: Vec::new(),
            search_query: String::new(),
            last_submitted_search: String::new(),
            search_dirty_since: None,
            showing_search: false,
            search_results: Vec::new(),
            is_fetching_tracks: false,
            demo_lib,
            show_auth_modal: false,
            client_id_input: std::env::var("SPOTIFY_CLIENT_ID").unwrap_or_default(),
            redirect_uri_input: DEFAULT_REDIRECT_URI.to_owned(),
            manual_token_input: String::new(),
            show_manual_token_box: false,
            auth_busy: false,
            notice_banner: None,
            muted_prev_volume: DEFAULT_VOLUME,
            cover_textures: HashMap::new(),
            cover_requested: HashSet::new(),
            started_at: Instant::now(),
            frame_count: 0,
            screenshot_path: launch.screenshot_path,
            screenshot_requested: false,
            focus_search_next_frame: false,
        };

        if launch.demo_mode {
            app.activate_demo_mode();
        } else {
            let _ = app.api_tx.try_send(ApiCommand::RestoreSession);
        }

        app
    }

    fn activate_demo_mode(&mut self) {
        self.show_auth_modal = false;
        self.auth_busy = false;
        self.showing_search = false;
        self.search_query.clear();
        self.last_submitted_search.clear();
        self.playlists = self.demo_lib.playlists.clone();
        self.selected_playlist_id = Some("demo_midnight_coding".to_owned());
        self.tracks = self
            .demo_lib
            .tracks_by_playlist
            .iter()
            .find(|(id, _)| id == "demo_midnight_coding")
            .map(|(_, t)| t.clone())
            .unwrap_or_default();
        self.profile = Some(UserProfile {
            id: "demo".to_owned(),
            display_name: "Demo Listener".to_owned(),
            product: "preview".to_owned(),
            country: None,
        });
        self.notice_banner = None;
        let _ = self.player_tx.try_send(PlayerCommand::EnableDemoMode);
    }

    fn drain_channels(&mut self, ctx: &egui::Context) {
        // Drain latest player state snapshots (keep the freshest one).
        while let Ok(next_state) = self.player_rx.try_recv() {
            if let Some(track) = &next_state.current_track {
                if let Some(url) = &track.cover_url {
                    self.request_cover_if_needed(url);
                }
            }
            self.player = next_state;
        }

        // Drain Spotify Web API & OAuth events.
        while let Ok(evt) = self.api_rx.try_recv() {
            match evt {
                ApiEvent::NoSavedSession => {
                    if !self.player.demo_mode {
                        self.show_auth_modal = true;
                    }
                }
                ApiEvent::AuthReady { auth, profile } => {
                    self.auth_busy = false;
                    self.show_auth_modal = false;
                    self.client_id_input = auth.client_id.clone();
                    self.profile = Some(profile.clone());
                    self.notice_banner = Some((
                        format!(
                            "Signed in as {} — connecting native audio engine...",
                            profile.display_name
                        ),
                        false,
                    ));
                    let _ = self.player_tx.try_send(PlayerCommand::Connect {
                        access_token: auth.access_token,
                    });
                    let _ = self.api_tx.try_send(ApiCommand::RefreshPlaylists);
                }
                ApiEvent::AuthFailed(msg) => {
                    self.auth_busy = false;
                    self.notice_banner = Some((msg, true));
                }
                ApiEvent::PlaylistsLoaded(list) => {
                    let first_id = list.first().map(|p| p.id.clone());
                    self.playlists = list;
                    if self.selected_playlist_id.is_none() {
                        if let Some(id) = first_id {
                            self.select_playlist(&id);
                        }
                    }
                }
                ApiEvent::PlaylistTracksLoaded {
                    playlist_id,
                    tracks,
                } => {
                    self.is_fetching_tracks = false;
                    if self.selected_playlist_id.as_deref() == Some(playlist_id.as_str()) {
                        for t in tracks.iter().take(18) {
                            if let Some(url) = &t.cover_url {
                                self.request_cover_if_needed(url);
                            }
                        }
                        self.tracks = tracks;
                    }
                }
                ApiEvent::SearchResults { query, tracks } => {
                    self.is_fetching_tracks = false;
                    if query == self.last_submitted_search {
                        for t in tracks.iter().take(18) {
                            if let Some(url) = &t.cover_url {
                                self.request_cover_if_needed(url);
                            }
                        }
                        self.search_results = tracks;
                        self.showing_search = true;
                    }
                }
                ApiEvent::CoverArtLoaded {
                    url,
                    width,
                    height,
                    rgba,
                } => {
                    // Cap cached cover textures to keep GPU & RAM footprint lean.
                    if self.cover_textures.len() >= 48 {
                        self.cover_textures.clear();
                        self.cover_requested.clear();
                    }
                    let img = ColorImage::from_rgba_unmultiplied([width, height], &rgba);
                    let handle = ctx.load_texture(url.clone(), img, TextureOptions::LINEAR);
                    self.cover_textures.insert(url, handle);
                }
                ApiEvent::ApiError(msg) => {
                    self.is_fetching_tracks = false;
                    self.notice_banner = Some((msg, true));
                }
                ApiEvent::SignedOut => {
                    self.profile = None;
                    self.playlists.clear();
                    self.tracks.clear();
                    self.search_results.clear();
                    self.selected_playlist_id = None;
                    self.showing_search = false;
                    self.show_auth_modal = true;
                    self.notice_banner = Some(("Signed out of Spotify".to_owned(), false));
                    let _ = self.player_tx.try_send(PlayerCommand::Disconnect);
                }
            }
        }
    }

    fn request_cover_if_needed(&mut self, url: &str) {
        if url.is_empty()
            || self.cover_textures.contains_key(url)
            || !self.cover_requested.insert(url.to_owned())
        {
            return;
        }
        let _ = self.api_tx.try_send(ApiCommand::FetchCoverArt {
            url: url.to_owned(),
        });
    }

    fn select_playlist(&mut self, playlist_id: &str) {
        self.selected_playlist_id = Some(playlist_id.to_owned());
        self.showing_search = false;
        if self.player.demo_mode {
            self.tracks = self
                .demo_lib
                .tracks_by_playlist
                .iter()
                .find(|(id, _)| id == playlist_id)
                .map(|(_, t)| t.clone())
                .unwrap_or_default();
        } else {
            self.is_fetching_tracks = true;
            let _ = self.api_tx.try_send(ApiCommand::LoadPlaylistTracks {
                playlist_id: playlist_id.to_owned(),
            });
        }
    }

    fn trigger_search(&mut self) {
        let query = self.search_query.trim().to_owned();
        self.search_dirty_since = None;
        if query.is_empty() {
            self.showing_search = false;
            self.search_results.clear();
            self.last_submitted_search.clear();
            return;
        }

        self.last_submitted_search = query.clone();
        if self.player.demo_mode {
            self.search_results = search_demo_tracks(&self.demo_lib, &query);
            self.showing_search = true;
        } else {
            self.is_fetching_tracks = true;
            self.showing_search = true;
            let _ = self.api_tx.try_send(ApiCommand::SearchTracks { query });
        }
    }

    fn handle_keyboard_shortcuts(&mut self, ctx: &egui::Context) {
        if self.show_auth_modal {
            if ctx.input(|i| i.key_pressed(Key::Escape)) {
                self.show_auth_modal = false;
            }
            return;
        }

        if ctx.input(|i| i.modifiers.command && i.key_pressed(Key::F)) {
            self.focus_search_next_frame = true;
        }

        // Only handle transport hotkeys when no text field holds keyboard focus.
        if ctx.wants_keyboard_input() {
            return;
        }

        if ctx.input(|i| i.key_pressed(Key::Space)) {
            let _ = self.player_tx.try_send(PlayerCommand::TogglePlayPause);
        } else if ctx.input(|i| i.key_pressed(Key::ArrowRight)) {
            let target = self.player.progress_ms.saturating_add(10_000);
            let _ = self.player_tx.try_send(PlayerCommand::Seek(target));
        } else if ctx.input(|i| i.key_pressed(Key::ArrowLeft)) {
            let target = self.player.progress_ms.saturating_sub(10_000);
            let _ = self.player_tx.try_send(PlayerCommand::Seek(target));
        }
    }

    fn handle_screenshot_hook(&mut self, ctx: &egui::Context) {
        let Some(path) = self.screenshot_path.clone() else {
            return;
        };

        // Wait a short warm-up window so layout & fonts settle before capturing.
        if !self.screenshot_requested && self.frame_count >= 18 {
            self.screenshot_requested = true;
            ctx.send_viewport_cmd(egui::ViewportCommand::Screenshot(Default::default()));
        }

        let captured = ctx.input(|i| {
            i.events.iter().find_map(|ev| match ev {
                egui::Event::Screenshot { image, .. } => Some(image.clone()),
                _ => None,
            })
        });

        if let Some(color_image) = captured {
            let w = color_image.width() as u32;
            let h = color_image.height() as u32;
            let mut rgba = Vec::with_capacity((w * h * 4) as usize);
            for pixel in &color_image.pixels {
                rgba.extend_from_slice(&pixel.to_array());
            }
            if let Some(parent) = path.parent() {
                let _ = std::fs::create_dir_all(parent);
            }
            let _ = image::save_buffer(&path, &rgba, w, h, image::ColorType::Rgba8);
            self.screenshot_path = None;
            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
        }
    }

    // -----------------------------------------------------------------------
    // UI Panels
    // -----------------------------------------------------------------------

    fn render_top_bar(&mut self, ctx: &egui::Context) {
        egui::TopBottomPanel::top("spotirust_top_deck")
            .exact_height(60.0)
            .frame(
                Frame::new()
                    .fill(BG_DECK)
                    .inner_margin(Margin::symmetric(16, 10))
                    .stroke(mk_stroke(1.0, BORDER_SUBTLE)),
            )
            .show(ctx, |ui| {
                ui.horizontal_centered(|ui| {
                    // Brand emblem + wordmark
                    let (badge_rect, _) = ui.allocate_exact_size(Vec2::splat(30.0), Sense::hover());
                    paint_brand_emblem(ui.painter(), badge_rect, self.elapsed_secs());

                    ui.add_space(6.0);
                    ui.label(
                        RichText::new("SPOTIRUST")
                            .font(FontId::proportional(16.5))
                            .strong()
                            .color(TEXT_PRI),
                    );
                    pill_badge(ui, "NATIVE", RUST_EMBER, RUST_SOFT);

                    ui.add_space(20.0);

                    // Instant search bar
                    let search_w = (ui.available_width() - 330.0).clamp(220.0, 500.0);
                    Frame::new()
                        .fill(BG_PANEL)
                        .corner_radius(CornerRadius::same(18))
                        .stroke(mk_stroke(1.0, BORDER_BRIGHT))
                        .inner_margin(Margin::symmetric(12, 6))
                        .show(ui, |ui| {
                            ui.set_width(search_w);
                            ui.horizontal_centered(|ui| {
                                let (icon_r, _) =
                                    ui.allocate_exact_size(Vec2::splat(16.0), Sense::hover());
                                paint_search_icon(ui.painter(), icon_r, TEXT_SEC);
                                ui.add_space(4.0);

                                let search_id = Id::new("spotirust_search_input");
                                let te = egui::TextEdit::singleline(&mut self.search_query)
                                    .id(search_id)
                                    .frame(false)
                                    .desired_width((search_w - 56.0).max(120.0))
                                    .hint_text(
                                        RichText::new("Search tracks, artists, albums (Ctrl+F)...")
                                            .color(TEXT_DIM),
                                    )
                                    .text_color(TEXT_PRI);
                                let resp = ui.add(te);

                                if self.focus_search_next_frame {
                                    resp.request_focus();
                                    self.focus_search_next_frame = false;
                                }

                                if resp.changed() {
                                    self.search_dirty_since = Some(Instant::now());
                                }
                                if resp.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter)) {
                                    self.trigger_search();
                                }

                                if !self.search_query.is_empty() {
                                    let clear = ui.add(
                                        egui::Button::new(
                                            RichText::new("x").size(12.0).color(TEXT_SEC),
                                        )
                                        .frame(false),
                                    );
                                    if clear.clicked() {
                                        self.search_query.clear();
                                        self.trigger_search();
                                    }
                                }
                            });
                        });

                    // Right telemetry & account actions
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        let account_label = if self.player.connected {
                            self.profile
                                .as_ref()
                                .map(|p| p.display_name.clone())
                                .or_else(|| self.player.username.clone())
                                .unwrap_or_else(|| "Connected".to_owned())
                        } else if self.player.demo_mode {
                            "Connect Spotify".to_owned()
                        } else {
                            "Sign In".to_owned()
                        };

                        let btn_fill = if self.player.connected {
                            BG_ELEVATED
                        } else {
                            EMERALD
                        };
                        let btn_text = if self.player.connected {
                            TEXT_PRI
                        } else {
                            BG_VOID
                        };

                        if ui
                            .add(
                                egui::Button::new(
                                    RichText::new(account_label)
                                        .size(12.5)
                                        .strong()
                                        .color(btn_text),
                                )
                                .fill(btn_fill)
                                .corner_radius(CornerRadius::same(16))
                                .min_size(Vec2::new(112.0, 30.0)),
                            )
                            .clicked()
                        {
                            self.show_auth_modal = true;
                        }

                        ui.add_space(8.0);

                        if self.player.connected {
                            pill_badge(
                                ui,
                                &format!("{} KBPS LIVE", self.player.bitrate_kbps),
                                EMERALD_GLOW,
                                EMERALD_SOFT,
                            );
                        } else if self.player.demo_mode {
                            pill_badge(ui, "DEMO PREVIEW", EMERALD_GLOW, EMERALD_SOFT);
                        } else {
                            pill_badge(ui, "OFFLINE", TEXT_SEC, BG_PANEL);
                        }
                    });
                });
            });
    }

    fn render_sidebar(&mut self, ctx: &egui::Context) {
        let mut clicked_playlist: Option<String> = None;
        let mut request_refresh = false;
        let mut request_auth = false;
        let mut request_demo = false;

        egui::SidePanel::left("spotirust_library_rail")
            .exact_width(248.0)
            .resizable(false)
            .frame(
                Frame::new()
                    .fill(BG_DECK)
                    .inner_margin(Margin::symmetric(12, 14))
                    .stroke(mk_stroke(1.0, BORDER_SUBTLE)),
            )
            .show(ctx, |ui| {
                ui.horizontal(|ui| {
                    ui.label(
                        RichText::new("YOUR LIBRARY")
                            .size(11.5)
                            .strong()
                            .color(TEXT_DIM),
                    );
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        if !self.player.demo_mode
                            && self.profile.is_some()
                            && ui
                                .add(
                                    egui::Button::new(
                                        RichText::new("Sync").size(11.0).color(TEXT_SEC),
                                    )
                                    .fill(BG_PANEL)
                                    .corner_radius(CornerRadius::same(10)),
                                )
                                .clicked()
                        {
                            request_refresh = true;
                        }
                    });
                });

                ui.add_space(10.0);

                let list_h = (ui.available_height() - 126.0).max(120.0);
                ScrollArea::vertical()
                    .id_salt("playlist_rail_scroll")
                    .max_height(list_h)
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        if self.playlists.is_empty() {
                            Frame::new()
                                .fill(BG_PANEL)
                                .corner_radius(CornerRadius::same(10))
                                .inner_margin(Margin::same(12))
                                .show(ui, |ui| {
                                    ui.label(
                                        RichText::new("No playlists loaded yet")
                                            .size(12.5)
                                            .strong()
                                            .color(TEXT_PRI),
                                    );
                                    ui.add_space(4.0);
                                    ui.label(
                                        RichText::new(
                                            "Sign in with Spotify or try offline Demo Mode to browse.",
                                        )
                                        .size(11.5)
                                        .color(TEXT_SEC),
                                    );
                                });
                        } else {
                            for pl in &self.playlists {
                                let is_selected = !self.showing_search
                                    && self.selected_playlist_id.as_deref() == Some(pl.id.as_str());
                                if render_playlist_row(ui, pl, is_selected) {
                                    clicked_playlist = Some(pl.id.clone());
                                }
                                ui.add_space(4.0);
                            }
                        }
                    });

                // Bottom Engine Telemetry Card inside the rail
                ui.with_layout(Layout::bottom_up(Align::LEFT), |ui| {
                    Frame::new()
                        .fill(BG_PANEL)
                        .corner_radius(CornerRadius::same(12))
                        .stroke(mk_stroke(1.0, BORDER_SUBTLE))
                        .inner_margin(Margin::same(11))
                        .show(ui, |ui| {
                            ui.set_width(ui.available_width());
                            ui.with_layout(Layout::top_down(Align::LEFT), |ui| {
                                ui.horizontal(|ui| {
                                    let (dot_r, _) =
                                        ui.allocate_exact_size(Vec2::splat(10.0), Sense::hover());
                                    let dot_col = if self.player.connected || self.player.demo_mode
                                    {
                                        EMERALD_GLOW
                                    } else {
                                        RUST_EMBER
                                    };
                                    ui.painter().circle_filled(dot_r.center(), 4.0, dot_col);
                                    ui.label(
                                        RichText::new("AUDIO ENGINE")
                                            .size(10.5)
                                            .strong()
                                            .color(TEXT_DIM),
                                    );
                                });
                                ui.add_space(4.0);
                                ui.label(
                                    RichText::new(format!(
                                        "librespot + {}  |  {} kbps",
                                        self.player.audio_backend, self.player.bitrate_kbps
                                    ))
                                    .size(11.5)
                                    .color(TEXT_PRI),
                                );
                                ui.label(
                                    RichText::new("Pure Rust GPU UI  |  Zero Electron")
                                        .size(10.5)
                                        .color(TEXT_SEC),
                                );
                                ui.add_space(8.0);
                                ui.horizontal(|ui| {
                                    if self.player.demo_mode {
                                        if ui
                                            .add(
                                                egui::Button::new(
                                                    RichText::new("Connect Real Account")
                                                        .size(11.0)
                                                        .strong()
                                                        .color(BG_VOID),
                                                )
                                                .fill(EMERALD)
                                                .corner_radius(CornerRadius::same(8)),
                                            )
                                            .clicked()
                                        {
                                            request_auth = true;
                                        }
                                    } else if !self.player.connected
                                        && ui
                                            .add(
                                                egui::Button::new(
                                                    RichText::new("Try Demo Mode")
                                                        .size(11.0)
                                                        .color(TEXT_PRI),
                                                )
                                                .fill(BG_ELEVATED)
                                                .corner_radius(CornerRadius::same(8)),
                                            )
                                            .clicked()
                                    {
                                        request_demo = true;
                                    }
                                });
                            });
                        });
                });
            });

        if let Some(id) = clicked_playlist {
            self.select_playlist(&id);
        }
        if request_refresh {
            let _ = self.api_tx.try_send(ApiCommand::RefreshPlaylists);
        }
        if request_auth {
            self.show_auth_modal = true;
        }
        if request_demo {
            self.activate_demo_mode();
        }
    }

    fn render_center_stage(&mut self, ctx: &egui::Context) {
        let mut play_index: Option<usize> = None;
        let mut dismiss_banner = false;

        egui::CentralPanel::default()
            .frame(
                Frame::new()
                    .fill(BG_VOID)
                    .inner_margin(Margin::symmetric(20, 16)),
            )
            .show(ctx, |ui| {
                // Optional error/status notice banner
                if let Some((msg, is_err)) = self.notice_banner.clone() {
                    let (bg, border, text_col) = if is_err {
                        (
                            Color32::from_rgb(48, 16, 26),
                            DANGER,
                            Color32::from_rgb(254, 205, 211),
                        )
                    } else {
                        (
                            Color32::from_rgb(14, 38, 25),
                            EMERALD,
                            Color32::from_rgb(187, 247, 208),
                        )
                    };
                    Frame::new()
                        .fill(bg)
                        .corner_radius(CornerRadius::same(10))
                        .stroke(mk_stroke(1.0, border))
                        .inner_margin(Margin::symmetric(12, 8))
                        .show(ui, |ui| {
                            ui.horizontal(|ui| {
                                ui.label(RichText::new(msg).size(12.0).color(text_col));
                                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                    if ui
                                        .add(
                                            egui::Button::new(
                                                RichText::new("Dismiss").size(11.0).color(text_col),
                                            )
                                            .frame(false),
                                        )
                                        .clicked()
                                    {
                                        dismiss_banner = true;
                                    }
                                });
                            });
                        });
                    ui.add_space(10.0);
                }

                if let Some(err) = self.player.last_error.clone() {
                    Frame::new()
                        .fill(Color32::from_rgb(48, 16, 26))
                        .corner_radius(CornerRadius::same(10))
                        .stroke(mk_stroke(1.0, DANGER))
                        .inner_margin(Margin::symmetric(12, 8))
                        .show(ui, |ui| {
                            ui.label(
                                RichText::new(format!("Playback notice: {err}"))
                                    .size(12.0)
                                    .color(Color32::from_rgb(254, 205, 211)),
                            );
                        });
                    ui.add_space(10.0);
                }

                let active_tracks: Vec<TrackInfo> = if self.showing_search {
                    self.search_results.clone()
                } else {
                    self.tracks.clone()
                };

                // Hero Playlist / Search Deck Header
                let (hero_kicker, hero_title, hero_sub, hero_rgb) = if self.showing_search {
                    (
                        "INSTANT SEARCH",
                        format!("\"{}\"", self.last_submitted_search),
                        format!("{} matching tracks found", active_tracks.len()),
                        [56, 189, 248],
                    )
                } else if let Some(pl) = self
                    .selected_playlist_id
                    .as_deref()
                    .and_then(|id| self.playlists.iter().find(|p| p.id == id))
                {
                    let total_ms: u32 = active_tracks.iter().map(|t| t.duration_ms).sum();
                    let mins = total_ms / 60_000;
                    let kicker = if pl.is_liked_songs {
                        "SAVED COLLECTION"
                    } else {
                        "PLAYLIST"
                    };
                    let desc = if pl.description.is_empty() {
                        format!(
                            "Curated by {}  |  {} tracks  |  {} min",
                            pl.owner,
                            active_tracks.len(),
                            mins
                        )
                    } else {
                        format!(
                            "{}  |  {} tracks  |  {} min",
                            pl.description,
                            active_tracks.len(),
                            mins
                        )
                    };
                    let rgb = active_tracks
                        .first()
                        .map(|t| t.palette_rgb)
                        .unwrap_or([29, 185, 84]);
                    (kicker, pl.name.clone(), desc, rgb)
                } else {
                    (
                        "SPOTIRUST CONSOLE",
                        "Ultra-Lightweight Native Spotify".to_owned(),
                        "Sign in with Spotify or launch Demo Mode to stream tracks.".to_owned(),
                        [29, 185, 84],
                    )
                };

                Frame::new()
                    .fill(BG_DECK)
                    .corner_radius(CornerRadius::same(16))
                    .stroke(mk_stroke(1.0, BORDER_SUBTLE))
                    .inner_margin(Margin::symmetric(18, 16))
                    .show(ui, |ui| {
                        ui.set_width(ui.available_width());
                        ui.horizontal(|ui| {
                            // Procedural Vinyl / Cover Art Medallion
                            let (art_rect, _) =
                                ui.allocate_exact_size(Vec2::splat(92.0), Sense::hover());
                            let first_cover = active_tracks
                                .first()
                                .and_then(|t| t.cover_url.as_deref())
                                .and_then(|u| self.cover_textures.get(u));
                            paint_vinyl_medallion(
                                ui.painter(),
                                art_rect,
                                Color32::from_rgb(hero_rgb[0], hero_rgb[1], hero_rgb[2]),
                                first_cover,
                                if self.player.is_playing {
                                    self.elapsed_secs()
                                } else {
                                    0.0
                                },
                            );

                            ui.add_space(16.0);

                            ui.vertical(|ui| {
                                ui.label(
                                    RichText::new(hero_kicker)
                                        .size(11.0)
                                        .strong()
                                        .color(EMERALD_GLOW),
                                );
                                ui.add_space(2.0);
                                ui.label(
                                    RichText::new(hero_title)
                                        .size(25.0)
                                        .strong()
                                        .color(TEXT_PRI),
                                );
                                ui.add_space(4.0);
                                ui.label(RichText::new(hero_sub).size(12.5).color(TEXT_SEC));
                                ui.add_space(10.0);

                                ui.horizontal(|ui| {
                                    let play_btn = ui.add_enabled(
                                        !active_tracks.is_empty(),
                                        egui::Button::new(
                                            RichText::new("PLAY DECK")
                                                .size(12.0)
                                                .strong()
                                                .color(BG_VOID),
                                        )
                                        .fill(EMERALD)
                                        .corner_radius(CornerRadius::same(18))
                                        .min_size(Vec2::new(112.0, 32.0)),
                                    );
                                    if play_btn.clicked() {
                                        play_index = Some(0);
                                    }

                                    ui.add_space(8.0);
                                    let status_pill = if self.is_fetching_tracks {
                                        "Loading tracks..."
                                    } else {
                                        self.player.status.as_str()
                                    };
                                    ui.label(RichText::new(status_pill).size(11.5).color(TEXT_DIM));
                                });
                            });
                        });
                    });

                ui.add_space(14.0);

                // Table Column Header Row (pixel-aligned with track rows below)
                let avail_w = ui.available_width();
                let col_idx_w = 38.0;
                let col_time_w = 64.0;
                let col_album_w = (avail_w * 0.28).clamp(130.0, 260.0);
                let col_title_w =
                    (avail_w - col_idx_w - col_album_w - col_time_w - 36.0).max(160.0);

                let (hdr_rect, _) =
                    ui.allocate_exact_size(Vec2::new(avail_w, 22.0), Sense::hover());
                let h_inner = hdr_rect.shrink2(Vec2::new(12.0, 0.0));
                let hx_idx = h_inner.left();
                let hx_title = hx_idx + col_idx_w;
                let hx_album = hx_title + col_title_w + 10.0;
                let hx_time = h_inner.right() - 8.0;
                let h_font = FontId::proportional(11.0);
                ui.painter().text(
                    Pos2::new(hx_idx + 8.0, h_inner.center().y),
                    egui::Align2::LEFT_CENTER,
                    "#",
                    h_font.clone(),
                    TEXT_DIM,
                );
                ui.painter().text(
                    Pos2::new(hx_title, h_inner.center().y),
                    egui::Align2::LEFT_CENTER,
                    "TITLE / ARTIST",
                    h_font.clone(),
                    TEXT_DIM,
                );
                ui.painter().text(
                    Pos2::new(hx_album, h_inner.center().y),
                    egui::Align2::LEFT_CENTER,
                    "ALBUM",
                    h_font.clone(),
                    TEXT_DIM,
                );
                ui.painter().text(
                    Pos2::new(hx_time, h_inner.center().y),
                    egui::Align2::RIGHT_CENTER,
                    "TIME",
                    h_font,
                    TEXT_DIM,
                );

                ui.painter().hline(
                    ui.max_rect().x_range(),
                    ui.cursor().top(),
                    mk_stroke(1.0, BORDER_SUBTLE),
                );
                ui.add_space(6.0);

                // Scrollable Track List
                let current_uri = self
                    .player
                    .current_track
                    .as_ref()
                    .map(|t| t.uri.as_str())
                    .unwrap_or("");
                let anim_t = self.elapsed_secs();

                ScrollArea::vertical()
                    .id_salt("spotirust_track_deck")
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        if active_tracks.is_empty() {
                            ui.add_space(40.0);
                            ui.vertical_centered(|ui| {
                                let msg = if self.is_fetching_tracks {
                                    "Fetching tracks from Spotify..."
                                } else if self.showing_search {
                                    "No tracks matched your search."
                                } else {
                                    "Select a playlist from the left rail to start listening."
                                };
                                ui.label(RichText::new(msg).size(14.0).color(TEXT_SEC));
                            });
                        } else {
                            for (idx, track) in active_tracks.iter().enumerate() {
                                let is_current = track.uri == current_uri;
                                let row_h = 52.0;
                                let (rect, resp) = ui.allocate_exact_size(
                                    Vec2::new(ui.available_width(), row_h),
                                    Sense::click(),
                                );

                                let bg = if is_current {
                                    Color32::from_rgb(16, 36, 26)
                                } else if resp.hovered() {
                                    BG_HOVER
                                } else if idx % 2 == 0 {
                                    Color32::from_rgb(11, 15, 22)
                                } else {
                                    BG_VOID
                                };

                                ui.painter().rect_filled(rect, CornerRadius::same(10), bg);
                                if is_current {
                                    ui.painter().rect_stroke(
                                        rect,
                                        CornerRadius::same(10),
                                        mk_stroke(1.0, EMERALD),
                                        egui::StrokeKind::Inside,
                                    );
                                    // Neon left accent bar
                                    let bar = Rect::from_min_size(
                                        Pos2::new(rect.left() + 2.0, rect.top() + 10.0),
                                        Vec2::new(3.0, rect.height() - 20.0),
                                    );
                                    ui.painter().rect_filled(
                                        bar,
                                        CornerRadius::same(2),
                                        EMERALD_GLOW,
                                    );
                                }

                                let inner = rect.shrink2(Vec2::new(12.0, 6.0));
                                let x_idx = inner.left();
                                let x_title = x_idx + col_idx_w;
                                let x_album = x_title + col_title_w + 10.0;
                                let x_time = inner.right() - col_time_w;

                                // Track # or live mini EQ
                                let idx_rect = Rect::from_min_size(
                                    Pos2::new(x_idx, inner.top()),
                                    Vec2::new(col_idx_w - 6.0, inner.height()),
                                );
                                if is_current && self.player.is_playing {
                                    paint_mini_equalizer(ui.painter(), idx_rect, anim_t);
                                } else {
                                    ui.painter().text(
                                        idx_rect.left_center() + Vec2::new(6.0, 0.0),
                                        egui::Align2::LEFT_CENTER,
                                        format!("{:02}", idx + 1),
                                        FontId::monospace(12.0),
                                        if is_current { EMERALD_GLOW } else { TEXT_DIM },
                                    );
                                }

                                // Mini track color swatch / cover art thumbnail
                                let thumb_rect = Rect::from_min_size(
                                    Pos2::new(x_title, inner.center().y - 16.0),
                                    Vec2::splat(32.0),
                                );
                                let cover_tex = track
                                    .cover_url
                                    .as_deref()
                                    .and_then(|u| self.cover_textures.get(u));
                                paint_track_thumb(
                                    ui.painter(),
                                    thumb_rect,
                                    Color32::from_rgb(
                                        track.palette_rgb[0],
                                        track.palette_rgb[1],
                                        track.palette_rgb[2],
                                    ),
                                    cover_tex,
                                );

                                // Title + Artist
                                let text_x = x_title + 42.0;
                                let title_max_chars =
                                    ((col_title_w - 46.0) / 7.5).max(16.0) as usize;
                                ui.painter().text(
                                    Pos2::new(text_x, inner.center().y - 8.5),
                                    egui::Align2::LEFT_CENTER,
                                    truncate_text(&track.title, title_max_chars),
                                    FontId::proportional(13.5),
                                    if is_current { EMERALD_GLOW } else { TEXT_PRI },
                                );
                                ui.painter().text(
                                    Pos2::new(text_x, inner.center().y + 9.5),
                                    egui::Align2::LEFT_CENTER,
                                    truncate_text(&track.artist, title_max_chars + 4),
                                    FontId::proportional(11.5),
                                    TEXT_SEC,
                                );

                                // Album column
                                let album_max_chars = (col_album_w / 7.2).max(12.0) as usize;
                                ui.painter().text(
                                    Pos2::new(x_album, inner.center().y),
                                    egui::Align2::LEFT_CENTER,
                                    truncate_text(&track.album, album_max_chars),
                                    FontId::proportional(12.0),
                                    TEXT_SEC,
                                );

                                // Duration column
                                ui.painter().text(
                                    Pos2::new(x_time + col_time_w - 8.0, inner.center().y),
                                    egui::Align2::RIGHT_CENTER,
                                    track.duration_label(),
                                    FontId::monospace(12.0),
                                    if is_current { EMERALD_GLOW } else { TEXT_DIM },
                                );

                                if resp.clicked() {
                                    play_index = Some(idx);
                                }
                                ui.add_space(3.0);
                            }
                        }
                    });

                if let Some(start_index) = play_index {
                    if !active_tracks.is_empty() {
                        let _ = self.player_tx.try_send(PlayerCommand::PlayQueue {
                            tracks: active_tracks,
                            start_index,
                        });
                    }
                }
            });

        if dismiss_banner {
            self.notice_banner = None;
        }
    }

    fn render_bottom_console(&mut self, ctx: &egui::Context) {
        let anim_t = self.elapsed_secs();

        egui::TopBottomPanel::bottom("spotirust_playback_console")
            .exact_height(96.0)
            .frame(
                Frame::new()
                    .fill(BG_DECK)
                    .inner_margin(Margin::symmetric(18, 12))
                    .stroke(mk_stroke(1.0, BORDER_SUBTLE)),
            )
            .show(ctx, |ui| {
                let full_rect = ui.max_rect();
                let total_w = full_rect.width();
                let left_w = (total_w * 0.30).clamp(240.0, 350.0);
                let right_w = (total_w * 0.24).clamp(195.0, 270.0);
                let center_w = (total_w - left_w - right_w - 24.0).max(260.0);

                ui.horizontal_centered(|ui| {
                    // LEFT: Now Playing disc + track info + ambient spectrum bars
                    ui.allocate_ui_with_layout(
                        Vec2::new(left_w, 70.0),
                        Layout::left_to_right(Align::Center),
                        |ui| {
                            let (disc_rect, _) =
                                ui.allocate_exact_size(Vec2::splat(56.0), Sense::hover());
                            let (rgb, cover_tex) = match &self.player.current_track {
                                Some(t) => (
                                    Color32::from_rgb(
                                        t.palette_rgb[0],
                                        t.palette_rgb[1],
                                        t.palette_rgb[2],
                                    ),
                                    t.cover_url
                                        .as_deref()
                                        .and_then(|u| self.cover_textures.get(u)),
                                ),
                                None => (EMERALD, None),
                            };
                            paint_vinyl_medallion(
                                ui.painter(),
                                disc_rect,
                                rgb,
                                cover_tex,
                                if self.player.is_playing { anim_t } else { 0.0 },
                            );

                            ui.add_space(10.0);
                            ui.vertical(|ui| {
                                ui.add_space(4.0);
                                let (title, artist) = match &self.player.current_track {
                                    Some(t) => (t.title.as_str(), t.artist.as_str()),
                                    None => ("Nothing Playing", "Pick a track to start streaming"),
                                };
                                ui.label(
                                    RichText::new(truncate_text(title, 26))
                                        .size(13.5)
                                        .strong()
                                        .color(TEXT_PRI),
                                );
                                ui.label(
                                    RichText::new(truncate_text(artist, 28))
                                        .size(11.5)
                                        .color(TEXT_SEC),
                                );
                                ui.add_space(4.0);
                                let (spec_rect, _) = ui.allocate_exact_size(
                                    Vec2::new((left_w - 78.0).max(110.0), 14.0),
                                    Sense::hover(),
                                );
                                paint_spectrum_strip(
                                    ui.painter(),
                                    spec_rect,
                                    self.player.is_playing,
                                    anim_t,
                                );
                            });
                        },
                    );

                    ui.add_space(12.0);

                    // CENTER: Prev / Play-Pause / Next + Seek Bar
                    ui.allocate_ui_with_layout(
                        Vec2::new(center_w, 72.0),
                        Layout::top_down(Align::Center),
                        |ui| {
                            // Transport buttons row
                            ui.horizontal(|ui| {
                                let buttons_w = 136.0;
                                let pad = ((center_w - buttons_w) * 0.5).max(0.0);
                                ui.add_space(pad);

                                if paint_transport_button(ui, TransportIcon::Prev, false, 34.0) {
                                    let _ = self.player_tx.try_send(PlayerCommand::Prev);
                                }
                                ui.add_space(14.0);
                                if paint_transport_button(
                                    ui,
                                    if self.player.is_playing {
                                        TransportIcon::Pause
                                    } else {
                                        TransportIcon::Play
                                    },
                                    true,
                                    40.0,
                                ) {
                                    let _ = self.player_tx.try_send(PlayerCommand::TogglePlayPause);
                                }
                                ui.add_space(14.0);
                                if paint_transport_button(ui, TransportIcon::Next, false, 34.0) {
                                    let _ = self.player_tx.try_send(PlayerCommand::Next);
                                }
                            });

                            ui.add_space(6.0);

                            // Interactive Seek / Progress Scrubber
                            ui.horizontal(|ui| {
                                ui.label(
                                    RichText::new(format_duration_ms(self.player.progress_ms))
                                        .font(FontId::monospace(11.0))
                                        .color(TEXT_SEC),
                                );

                                let bar_w = (center_w - 92.0).max(120.0);
                                let ratio = self.player.progress_ratio();
                                if let Some(new_ratio) =
                                    paint_slider_bar(ui, bar_w, ratio, EMERALD_GLOW, true)
                                {
                                    if self.player.duration_ms > 0 {
                                        let seek_ms =
                                            (new_ratio * self.player.duration_ms as f32) as u32;
                                        let _ =
                                            self.player_tx.try_send(PlayerCommand::Seek(seek_ms));
                                    }
                                }

                                ui.label(
                                    RichText::new(format_duration_ms(self.player.duration_ms))
                                        .font(FontId::monospace(11.0))
                                        .color(TEXT_SEC),
                                );
                            });
                        },
                    );

                    ui.add_space(12.0);

                    // RIGHT: Mute + Volume Slider + Queue Status
                    ui.allocate_ui_with_layout(
                        Vec2::new(right_w, 70.0),
                        Layout::right_to_left(Align::Center),
                        |ui| {
                            let vol_pct =
                                ((self.player.volume_ratio() * 100.0).round() as u32).min(100);
                            ui.label(
                                RichText::new(format!("{vol_pct:3}%"))
                                    .font(FontId::monospace(11.0))
                                    .color(TEXT_SEC),
                            );

                            let vol_bar_w = (right_w - 118.0).clamp(76.0, 128.0);
                            if let Some(new_vol_ratio) = paint_slider_bar(
                                ui,
                                vol_bar_w,
                                self.player.volume_ratio(),
                                RUST_EMBER,
                                false,
                            ) {
                                let vol_u16 = (new_vol_ratio * f32::from(u16::MAX)).round() as u16;
                                let _ = self.player_tx.try_send(PlayerCommand::SetVolume(vol_u16));
                            }

                            ui.add_space(4.0);
                            let (spk_rect, spk_resp) =
                                ui.allocate_exact_size(Vec2::splat(26.0), Sense::click());
                            paint_speaker_icon(
                                ui.painter(),
                                spk_rect,
                                self.player.volume == 0,
                                spk_resp.hovered(),
                            );
                            if spk_resp.clicked() {
                                if self.player.volume > 0 {
                                    self.muted_prev_volume = self.player.volume;
                                    let _ = self.player_tx.try_send(PlayerCommand::SetVolume(0));
                                } else {
                                    let restore = self.muted_prev_volume.max(16_384);
                                    let _ =
                                        self.player_tx.try_send(PlayerCommand::SetVolume(restore));
                                }
                            }

                            if !self.player.queue.is_empty() {
                                ui.add_space(6.0);
                                let pos = self.player.queue_index.unwrap_or(0) + 1;
                                pill_badge(
                                    ui,
                                    &format!("Q {pos}/{}", self.player.queue.len()),
                                    TEXT_SEC,
                                    BG_PANEL,
                                );
                            }
                        },
                    );
                });
            });
    }

    fn render_auth_modal(&mut self, ctx: &egui::Context) {
        if !self.show_auth_modal {
            return;
        }

        // Dim background scrim
        let screen = ctx.screen_rect();
        egui::Area::new(Id::new("spotirust_modal_scrim"))
            .fixed_pos(screen.min)
            .order(egui::Order::Middle)
            .show(ctx, |ui| {
                ui.allocate_exact_size(screen.size(), Sense::click());
                ui.painter().rect_filled(
                    screen,
                    CornerRadius::ZERO,
                    Color32::from_black_alpha(175),
                );
            });

        egui::Window::new("Connect to Spotify")
            .id(Id::new("spotirust_auth_window"))
            .collapsible(false)
            .resizable(false)
            .title_bar(false)
            .anchor(egui::Align2::CENTER_CENTER, Vec2::ZERO)
            .fixed_size(Vec2::new(500.0, 410.0))
            .order(egui::Order::Foreground)
            .frame(
                Frame::new()
                    .fill(BG_DECK)
                    .corner_radius(CornerRadius::same(16))
                    .stroke(mk_stroke(1.2, BORDER_BRIGHT))
                    .inner_margin(Margin::same(22)),
            )
            .show(ctx, |ui| {
                ui.horizontal(|ui| {
                    let (emblem, _) = ui.allocate_exact_size(Vec2::splat(30.0), Sense::hover());
                    paint_brand_emblem(ui.painter(), emblem, self.elapsed_secs());
                    ui.add_space(6.0);
                    ui.vertical(|ui| {
                        ui.label(
                            RichText::new("Connect Spotify Account")
                                .size(18.0)
                                .strong()
                                .color(TEXT_PRI),
                        );
                        ui.label(
                            RichText::new("OAuth 2.0 PKCE + native librespot 320 kbps playback")
                                .size(11.5)
                                .color(TEXT_SEC),
                        );
                    });
                    ui.with_layout(Layout::right_to_left(Align::TOP), |ui| {
                        if ui
                            .add(
                                egui::Button::new(RichText::new("Close").size(11.5).color(TEXT_SEC))
                                    .fill(BG_PANEL)
                                    .corner_radius(CornerRadius::same(8)),
                            )
                            .clicked()
                        {
                            self.show_auth_modal = false;
                        }
                    });
                });

                ui.add_space(14.0);

                // Section 1: OAuth PKCE
                Frame::new()
                    .fill(BG_PANEL)
                    .corner_radius(CornerRadius::same(12))
                    .stroke(mk_stroke(1.0, BORDER_SUBTLE))
                    .inner_margin(Margin::same(14))
                    .show(ui, |ui| {
                        ui.label(
                            RichText::new("1. Spotify Developer App Client ID (PKCE)")
                                .size(12.5)
                                .strong()
                                .color(TEXT_PRI),
                        );
                        ui.add_space(4.0);
                        ui.label(
                            RichText::new(
                                "Create a free app at developer.spotify.com and add Redirect URI:",
                            )
                            .size(11.0)
                            .color(TEXT_SEC),
                        );
                        ui.label(
                            RichText::new(DEFAULT_REDIRECT_URI)
                                .font(FontId::monospace(11.5))
                                .color(EMERALD_GLOW),
                        );
                        ui.add_space(8.0);

                        ui.add(
                            egui::TextEdit::singleline(&mut self.client_id_input)
                                .desired_width(f32::INFINITY)
                                .hint_text("Paste your 32-char Spotify Client ID..."),
                        );
                        ui.add_space(10.0);

                        ui.horizontal(|ui| {
                            let label = if self.auth_busy {
                                "Waiting for browser callback..."
                            } else {
                                "Sign In With Spotify (Browser)"
                            };
                            let btn = ui.add_enabled(
                                !self.auth_busy && !self.client_id_input.trim().is_empty(),
                                egui::Button::new(
                                    RichText::new(label).size(12.5).strong().color(BG_VOID),
                                )
                                .fill(EMERALD)
                                .corner_radius(CornerRadius::same(10))
                                .min_size(Vec2::new(210.0, 34.0)),
                            );
                            if btn.clicked() {
                                self.auth_busy = true;
                                self.notice_banner = Some((
                                    "Opened Spotify sign-in in your browser. Complete login to return here.".to_owned(),
                                    false,
                                ));
                                let _ = self.api_tx.try_send(ApiCommand::LoginPkce {
                                    client_id: self.client_id_input.trim().to_owned(),
                                    redirect_uri: self.redirect_uri_input.trim().to_owned(),
                                });
                            }

                            if self.player.connected {
                                ui.add_space(8.0);
                                if ui
                                    .add(
                                        egui::Button::new(
                                            RichText::new("Sign Out")
                                                .size(12.0)
                                                .color(Color32::from_rgb(254, 205, 211)),
                                        )
                                        .fill(Color32::from_rgb(76, 20, 34))
                                        .corner_radius(CornerRadius::same(10))
                                        .min_size(Vec2::new(88.0, 34.0)),
                                    )
                                    .clicked()
                                {
                                    let _ = self.api_tx.try_send(ApiCommand::SignOut);
                                }
                            }
                        });
                    });

                ui.add_space(10.0);

                // Section 2: Manual OAuth Token toggle
                ui.horizontal(|ui| {
                    if ui
                        .add(
                            egui::Button::new(
                                RichText::new(if self.show_manual_token_box {
                                    "Hide manual OAuth token input"
                                } else {
                                    "Or paste an OAuth access token directly..."
                                })
                                .size(11.5)
                                .color(TEXT_SEC),
                            )
                            .frame(false),
                        )
                        .clicked()
                    {
                        self.show_manual_token_box = !self.show_manual_token_box;
                    }
                });

                if self.show_manual_token_box {
                    ui.add_space(4.0);
                    ui.horizontal(|ui| {
                        ui.add(
                            egui::TextEdit::singleline(&mut self.manual_token_input)
                                .password(true)
                                .desired_width(330.0)
                                .hint_text("Bearer OAuth token..."),
                        );
                        if ui
                            .add_enabled(
                                !self.manual_token_input.trim().is_empty(),
                                egui::Button::new(
                                    RichText::new("Connect").size(12.0).color(TEXT_PRI),
                                )
                                .fill(BG_ELEVATED)
                                .corner_radius(CornerRadius::same(8)),
                            )
                            .clicked()
                        {
                            self.auth_busy = true;
                            let _ = self.api_tx.try_send(ApiCommand::LoginManualToken {
                                access_token: self.manual_token_input.trim().to_owned(),
                                client_id: self.client_id_input.trim().to_owned(),
                            });
                            self.manual_token_input.clear();
                        }
                    });
                }

                ui.add_space(12.0);

                // Section 3: Instant Offline Demo Mode
                Frame::new()
                    .fill(Color32::from_rgb(15, 28, 22))
                    .corner_radius(CornerRadius::same(12))
                    .stroke(mk_stroke(1.0, Color32::from_rgb(28, 86, 52)))
                    .inner_margin(Margin::same(12))
                    .show(ui, |ui| {
                        ui.horizontal(|ui| {
                            ui.vertical(|ui| {
                                ui.label(
                                    RichText::new("Want to explore right away?")
                                        .size(12.5)
                                        .strong()
                                        .color(TEXT_PRI),
                                );
                                ui.label(
                                    RichText::new(
                                        "Try the full UI, instant search, playlists & controls offline.",
                                    )
                                    .size(11.0)
                                    .color(TEXT_SEC),
                                );
                            });
                            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                if ui
                                    .add(
                                        egui::Button::new(
                                            RichText::new("Launch Demo Mode")
                                                .size(12.0)
                                                .strong()
                                                .color(EMERALD_GLOW),
                                        )
                                        .fill(BG_PANEL)
                                        .stroke(mk_stroke(1.0, EMERALD))
                                        .corner_radius(CornerRadius::same(10))
                                        .min_size(Vec2::new(136.0, 32.0)),
                                    )
                                    .clicked()
                                {
                                    self.activate_demo_mode();
                                }
                            });
                        });
                    });

                ui.add_space(8.0);
                ui.label(
                    RichText::new(format!(
                        "Credentials stored locally at: {}",
                        auth::auth_file_path().display()
                    ))
                    .size(10.0)
                    .color(TEXT_DIM),
                );
            });
    }

    fn elapsed_secs(&self) -> f32 {
        self.started_at.elapsed().as_secs_f32()
    }
}

impl eframe::App for SpotiRustApp {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.frame_count = self.frame_count.saturating_add(1);

        self.drain_channels(ctx);

        // Debounced instant search (320ms after typing stops).
        if let Some(since) = self.search_dirty_since {
            if since.elapsed() >= Duration::from_millis(320) {
                self.trigger_search();
            } else {
                ctx.request_repaint_after(Duration::from_millis(120));
            }
        }

        self.handle_keyboard_shortcuts(ctx);
        self.render_top_bar(ctx);
        self.render_bottom_console(ctx);
        self.render_sidebar(ctx);
        self.render_center_stage(ctx);
        self.render_auth_modal(ctx);
        self.handle_screenshot_hook(ctx);

        // Ultra-low CPU repaint cadence: ~25 FPS while playing, calm 2 Hz when idle.
        if self.player.is_playing || self.screenshot_path.is_some() {
            ctx.request_repaint_after(Duration::from_millis(40));
        } else {
            ctx.request_repaint_after(Duration::from_millis(500));
        }
    }

    fn on_exit(&mut self, _gl: Option<&eframe::glow::Context>) {
        let _ = self.player_tx.try_send(PlayerCommand::Shutdown);
    }
}

// ---------------------------------------------------------------------------
// Theme & Custom Vector Painting Helpers (Zero Broken Glyphs)
// ---------------------------------------------------------------------------

fn apply_spotirust_theme(ctx: &egui::Context) {
    let mut visuals = egui::Visuals::dark();
    visuals.window_fill = BG_DECK;
    visuals.panel_fill = BG_VOID;
    visuals.faint_bg_color = BG_PANEL;
    visuals.extreme_bg_color = Color32::from_rgb(9, 13, 20);
    visuals.selection.bg_fill = EMERALD_SOFT;
    visuals.selection.stroke = mk_stroke(1.0, EMERALD);
    visuals.widgets.noninteractive.bg_fill = BG_PANEL;
    visuals.widgets.noninteractive.fg_stroke = mk_stroke(1.0, TEXT_PRI);
    visuals.widgets.inactive.bg_fill = BG_PANEL;
    visuals.widgets.inactive.bg_stroke = mk_stroke(1.0, BORDER_SUBTLE);
    visuals.widgets.inactive.fg_stroke = mk_stroke(1.0, TEXT_PRI);
    visuals.widgets.hovered.bg_fill = BG_HOVER;
    visuals.widgets.hovered.bg_stroke = mk_stroke(1.0, BORDER_BRIGHT);
    visuals.widgets.hovered.fg_stroke = mk_stroke(1.0, TEXT_PRI);
    visuals.widgets.active.bg_fill = BG_ELEVATED;
    visuals.widgets.active.bg_stroke = mk_stroke(1.0, EMERALD);
    visuals.widgets.active.fg_stroke = mk_stroke(1.0, TEXT_PRI);
    ctx.set_visuals(visuals);
}

fn pill_badge(ui: &mut Ui, label: &str, text_color: Color32, fill: Color32) {
    let galley =
        ui.painter()
            .layout_no_wrap(label.to_owned(), FontId::proportional(10.5), text_color);
    let pad = Vec2::new(10.0, 4.0);
    let size = Vec2::new(galley.size().x + pad.x * 2.0, 22.0);
    let (rect, _) = ui.allocate_exact_size(size, Sense::hover());
    ui.painter().rect_filled(rect, CornerRadius::same(11), fill);
    ui.painter().rect_stroke(
        rect,
        CornerRadius::same(11),
        mk_stroke(1.0, text_color.gamma_multiply(0.55)),
        egui::StrokeKind::Inside,
    );
    let text_pos = Pos2::new(
        rect.center().x - galley.size().x * 0.5,
        rect.center().y - galley.size().y * 0.5,
    );
    ui.painter().galley(text_pos, galley, text_color);
}

fn render_playlist_row(ui: &mut Ui, pl: &PlaylistSummary, selected: bool) -> bool {
    let row_h = 46.0;
    let (rect, resp) =
        ui.allocate_exact_size(Vec2::new(ui.available_width(), row_h), Sense::click());

    let fill = if selected {
        Color32::from_rgb(18, 38, 28)
    } else if resp.hovered() {
        BG_HOVER
    } else {
        Color32::TRANSPARENT
    };
    ui.painter().rect_filled(rect, CornerRadius::same(10), fill);
    if selected {
        ui.painter().rect_stroke(
            rect,
            CornerRadius::same(10),
            mk_stroke(1.0, EMERALD.gamma_multiply(0.7)),
            egui::StrokeKind::Inside,
        );
        let strip = Rect::from_min_size(
            Pos2::new(rect.left() + 2.0, rect.top() + 9.0),
            Vec2::new(3.0, rect.height() - 18.0),
        );
        ui.painter()
            .rect_filled(strip, CornerRadius::same(2), EMERALD_GLOW);
    }

    // Left icon badge
    let badge = Rect::from_min_size(
        Pos2::new(rect.left() + 10.0, rect.center().y - 14.0),
        Vec2::splat(28.0),
    );
    if pl.is_liked_songs || pl.id == LIKED_SONGS_PLAYLIST_ID {
        ui.painter()
            .rect_filled(badge, CornerRadius::same(7), Color32::from_rgb(42, 26, 78));
        paint_heart_icon(ui.painter(), badge, EMERALD_GLOW);
    } else {
        let seed_rgb = crate::api::accent_from_seed(&pl.name);
        let tint = Color32::from_rgb(seed_rgb[0], seed_rgb[1], seed_rgb[2]);
        ui.painter()
            .rect_filled(badge, CornerRadius::same(7), tint.gamma_multiply(0.22));
        ui.painter()
            .circle_stroke(badge.center(), 7.5, mk_stroke(1.6, tint));
        ui.painter().circle_filled(badge.center(), 2.2, tint);
    }

    // Playlist name & metadata
    let tx = badge.right() + 10.0;
    ui.painter().text(
        Pos2::new(tx, rect.center().y - 7.5),
        egui::Align2::LEFT_CENTER,
        truncate_text(&pl.name, 20),
        FontId::proportional(13.0),
        if selected { EMERALD_GLOW } else { TEXT_PRI },
    );
    let sub = if pl.track_count > 0 {
        format!(
            "{}  |  {} tracks",
            truncate_text(&pl.owner, 12),
            pl.track_count
        )
    } else {
        truncate_text(&pl.owner, 22)
    };
    ui.painter().text(
        Pos2::new(tx, rect.center().y + 8.5),
        egui::Align2::LEFT_CENTER,
        sub,
        FontId::proportional(10.5),
        TEXT_DIM,
    );

    resp.clicked()
}

fn paint_brand_emblem(painter: &egui::Painter, rect: Rect, t: f32) {
    let c = rect.center();
    let r = rect.width().min(rect.height()) * 0.48;
    painter.circle_filled(c, r, Color32::from_rgb(13, 24, 20));
    painter.circle_stroke(c, r, mk_stroke(2.0, EMERALD));
    painter.circle_stroke(c, r * 0.66, mk_stroke(1.4, RUST_EMBER));
    // Three stylized sound-wave arcs/bars inside the ring
    let bars = [0.46f32, 0.72, 0.54];
    for (i, &h_mul) in bars.iter().enumerate() {
        let x = c.x + (i as f32 - 1.0) * 4.5;
        let pulse = 0.88 + 0.12 * (t * 2.4 + i as f32).sin();
        let half_h = r * 0.44 * h_mul * pulse;
        painter.line_segment(
            [Pos2::new(x, c.y - half_h), Pos2::new(x, c.y + half_h)],
            mk_stroke(2.2, EMERALD_GLOW),
        );
    }
}

fn paint_search_icon(painter: &egui::Painter, rect: Rect, color: Color32) {
    let c = rect.center() - Vec2::new(1.5, 1.5);
    painter.circle_stroke(c, 5.0, mk_stroke(1.6, color));
    painter.line_segment(
        [c + Vec2::new(3.6, 3.6), c + Vec2::new(7.2, 7.2)],
        mk_stroke(1.8, color),
    );
}

fn paint_heart_icon(painter: &egui::Painter, rect: Rect, color: Color32) {
    let c = rect.center();
    painter.circle_filled(c + Vec2::new(-3.2, -1.8), 3.6, color);
    painter.circle_filled(c + Vec2::new(3.2, -1.8), 3.6, color);
    painter.add(egui::Shape::convex_polygon(
        vec![
            c + Vec2::new(-6.6, -0.8),
            c + Vec2::new(6.6, -0.8),
            c + Vec2::new(0.0, 6.6),
        ],
        color,
        Stroke::NONE,
    ));
}

fn paint_vinyl_medallion(
    painter: &egui::Painter,
    rect: Rect,
    accent: Color32,
    texture: Option<&TextureHandle>,
    spin_time: f32,
) {
    if let Some(tex) = texture {
        painter.image(
            tex.id(),
            rect,
            Rect::from_min_max(Pos2::ZERO, Pos2::new(1.0, 1.0)),
            Color32::WHITE,
        );
        painter.rect_stroke(
            rect,
            CornerRadius::same(10),
            mk_stroke(1.5, accent.gamma_multiply(0.8)),
            egui::StrokeKind::Inside,
        );
        return;
    }

    let c = rect.center();
    let r = rect.width().min(rect.height()) * 0.48;
    // Outer soft glow ring
    painter.circle_filled(c, r, Color32::from_rgb(10, 14, 20));
    painter.circle_stroke(c, r, mk_stroke(2.0, accent));
    // Vinyl grooves
    painter.circle_stroke(c, r * 0.80, mk_stroke(1.0, BORDER_BRIGHT));
    painter.circle_stroke(c, r * 0.64, mk_stroke(1.0, BORDER_SUBTLE));
    // Rotating metallic highlight spoke
    let angle = spin_time * 1.4;
    let dir = Vec2::new(angle.cos(), angle.sin());
    painter.line_segment(
        [c + dir * (r * 0.36), c + dir * (r * 0.88)],
        mk_stroke(2.0, accent.gamma_multiply(0.7)),
    );
    // Inner colored label + spindle
    painter.circle_filled(c, r * 0.36, accent.gamma_multiply(0.85));
    painter.circle_filled(c, r * 0.12, BG_VOID);
}

fn paint_track_thumb(
    painter: &egui::Painter,
    rect: Rect,
    accent: Color32,
    texture: Option<&TextureHandle>,
) {
    if let Some(tex) = texture {
        painter.image(
            tex.id(),
            rect,
            Rect::from_min_max(Pos2::ZERO, Pos2::new(1.0, 1.0)),
            Color32::WHITE,
        );
        painter.rect_stroke(
            rect,
            CornerRadius::same(6),
            mk_stroke(1.0, BORDER_BRIGHT),
            egui::StrokeKind::Inside,
        );
        return;
    }
    painter.rect_filled(rect, CornerRadius::same(6), accent.gamma_multiply(0.22));
    painter.rect_stroke(
        rect,
        CornerRadius::same(6),
        mk_stroke(1.0, accent.gamma_multiply(0.65)),
        egui::StrokeKind::Inside,
    );
    painter.circle_stroke(rect.center(), 7.5, mk_stroke(1.4, accent));
    painter.circle_filled(rect.center(), 2.2, accent);
}

fn paint_mini_equalizer(painter: &egui::Painter, rect: Rect, t: f32) {
    let base_y = rect.bottom() - 10.0;
    let max_h = 16.0;
    for i in 0..3 {
        let phase = t * (6.2 + i as f32 * 1.7) + i as f32 * 1.3;
        let h = 4.0 + ((phase.sin() * 0.5 + 0.5) * (max_h - 4.0));
        let x = rect.left() + 6.0 + i as f32 * 5.0;
        let bar = Rect::from_min_max(Pos2::new(x, base_y - h), Pos2::new(x + 3.0, base_y));
        painter.rect_filled(bar, CornerRadius::same(1), EMERALD_GLOW);
    }
}

fn paint_spectrum_strip(painter: &egui::Painter, rect: Rect, playing: bool, t: f32) {
    let bars = 16usize;
    let gap = 3.0;
    let bar_w = ((rect.width() - gap * (bars as f32 - 1.0)) / bars as f32).max(2.0);
    for i in 0..bars {
        let norm_i = i as f32 / bars as f32;
        let amp = if playing {
            let w1 = (t * 5.2 + i as f32 * 0.72).sin() * 0.5 + 0.5;
            let w2 = (t * 3.1 - i as f32 * 0.45).cos() * 0.5 + 0.5;
            (0.22 + 0.78 * (w1 * 0.65 + w2 * 0.35)).clamp(0.18, 1.0)
        } else {
            0.16
        };
        let h = (rect.height() * amp).max(2.0);
        let x = rect.left() + i as f32 * (bar_w + gap);
        let bar = Rect::from_min_max(
            Pos2::new(x, rect.bottom() - h),
            Pos2::new(x + bar_w, rect.bottom()),
        );
        let col = if playing {
            if norm_i > 0.72 {
                RUST_EMBER
            } else {
                EMERALD_GLOW
            }
        } else {
            BORDER_BRIGHT
        };
        painter.rect_filled(bar, CornerRadius::same(1), col);
    }
}

#[derive(Clone, Copy)]
enum TransportIcon {
    Prev,
    Play,
    Pause,
    Next,
}

fn paint_transport_button(ui: &mut Ui, icon: TransportIcon, primary: bool, size: f32) -> bool {
    let (rect, resp) = ui.allocate_exact_size(Vec2::splat(size), Sense::click());
    let c = rect.center();
    let r = size * 0.48;

    let bg = if primary {
        if resp.hovered() {
            EMERALD_GLOW
        } else {
            EMERALD
        }
    } else if resp.hovered() {
        BG_HOVER
    } else {
        BG_PANEL
    };

    ui.painter().circle_filled(c, r, bg);
    if !primary {
        ui.painter()
            .circle_stroke(c, r, mk_stroke(1.0, BORDER_BRIGHT));
    }

    let fg = if primary { BG_VOID } else { TEXT_PRI };
    match icon {
        TransportIcon::Play => {
            ui.painter().add(egui::Shape::convex_polygon(
                vec![
                    c + Vec2::new(-5.0, -7.5),
                    c + Vec2::new(8.0, 0.0),
                    c + Vec2::new(-5.0, 7.5),
                ],
                fg,
                Stroke::NONE,
            ));
        }
        TransportIcon::Pause => {
            let left = Rect::from_center_size(c + Vec2::new(-4.2, 0.0), Vec2::new(3.8, 13.5));
            let right = Rect::from_center_size(c + Vec2::new(4.2, 0.0), Vec2::new(3.8, 13.5));
            ui.painter().rect_filled(left, CornerRadius::same(1), fg);
            ui.painter().rect_filled(right, CornerRadius::same(1), fg);
        }
        TransportIcon::Prev => {
            let bar = Rect::from_center_size(c + Vec2::new(-6.0, 0.0), Vec2::new(2.4, 11.0));
            ui.painter().rect_filled(bar, CornerRadius::same(1), fg);
            ui.painter().add(egui::Shape::convex_polygon(
                vec![
                    c + Vec2::new(6.0, -6.0),
                    c + Vec2::new(-3.5, 0.0),
                    c + Vec2::new(6.0, 6.0),
                ],
                fg,
                Stroke::NONE,
            ));
        }
        TransportIcon::Next => {
            let bar = Rect::from_center_size(c + Vec2::new(6.0, 0.0), Vec2::new(2.4, 11.0));
            ui.painter().rect_filled(bar, CornerRadius::same(1), fg);
            ui.painter().add(egui::Shape::convex_polygon(
                vec![
                    c + Vec2::new(-6.0, -6.0),
                    c + Vec2::new(3.5, 0.0),
                    c + Vec2::new(-6.0, 6.0),
                ],
                fg,
                Stroke::NONE,
            ));
        }
    }

    resp.clicked()
}

/// Custom-painted interactive horizontal slider (seek bar or volume bar).
fn paint_slider_bar(
    ui: &mut Ui,
    width: f32,
    value: f32,
    accent: Color32,
    show_thumb_always: bool,
) -> Option<f32> {
    let clamped = value.clamp(0.0, 1.0);
    let (rect, resp) = ui.allocate_exact_size(Vec2::new(width, 18.0), Sense::click_and_drag());
    let track_h = 5.0;
    let track = Rect::from_min_max(
        Pos2::new(rect.left(), rect.center().y - track_h * 0.5),
        Pos2::new(rect.right(), rect.center().y + track_h * 0.5),
    );
    ui.painter()
        .rect_filled(track, CornerRadius::same(3), BG_ELEVATED);

    let fill_x = track.left() + track.width() * clamped;
    let filled = Rect::from_min_max(track.min, Pos2::new(fill_x, track.max.y));
    ui.painter()
        .rect_filled(filled, CornerRadius::same(3), accent);

    if show_thumb_always || resp.hovered() || resp.dragged() {
        let thumb_r = if resp.hovered() || resp.dragged() {
            6.5
        } else {
            4.8
        };
        ui.painter()
            .circle_filled(Pos2::new(fill_x, track.center().y), thumb_r, TEXT_PRI);
        ui.painter().circle_stroke(
            Pos2::new(fill_x, track.center().y),
            thumb_r,
            mk_stroke(1.5, accent),
        );
    }

    if resp.clicked() || resp.dragged() {
        resp.interact_pointer_pos()
            .map(|pos| ((pos.x - track.left()) / track.width().max(1.0)).clamp(0.0, 1.0))
    } else {
        None
    }
}

fn paint_speaker_icon(painter: &egui::Painter, rect: Rect, muted: bool, hovered: bool) {
    let c = rect.center();
    let col = if muted {
        DANGER
    } else if hovered {
        TEXT_PRI
    } else {
        TEXT_SEC
    };
    let box_r = Rect::from_center_size(c + Vec2::new(-5.0, 0.0), Vec2::new(4.5, 7.0));
    painter.rect_filled(box_r, CornerRadius::same(1), col);
    painter.add(egui::Shape::convex_polygon(
        vec![
            c + Vec2::new(-3.0, -3.5),
            c + Vec2::new(2.5, -7.5),
            c + Vec2::new(2.5, 7.5),
            c + Vec2::new(-3.0, 3.5),
        ],
        col,
        Stroke::NONE,
    ));
    if muted {
        painter.line_segment(
            [c + Vec2::new(5.0, -4.0), c + Vec2::new(10.0, 4.0)],
            mk_stroke(1.8, DANGER),
        );
        painter.line_segment(
            [c + Vec2::new(10.0, -4.0), c + Vec2::new(5.0, 4.0)],
            mk_stroke(1.8, DANGER),
        );
    } else {
        painter.line_segment(
            [c + Vec2::new(5.5, -3.5), c + Vec2::new(5.5, 3.5)],
            mk_stroke(1.6, col),
        );
        painter.line_segment(
            [c + Vec2::new(8.5, -5.5), c + Vec2::new(8.5, 5.5)],
            mk_stroke(1.6, col),
        );
    }
}

fn truncate_text(s: &str, max_chars: usize) -> String {
    let count = s.chars().count();
    if count <= max_chars {
        s.to_owned()
    } else {
        let mut out: String = s.chars().take(max_chars.saturating_sub(3)).collect();
        out.push_str("...");
        out
    }
}
