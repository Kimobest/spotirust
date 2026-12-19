//! Spotify Web API client (playlists, liked songs, track search, and cover art)
//! plus an offline curated Demo Library for instant UI exploration.

use std::time::Duration;

use reqwest::header::{ACCEPT, AUTHORIZATION};
use serde::{Deserialize, Serialize};
use thiserror::Error;

const SPOTIFY_API_BASE: &str = "https://api.spotify.com/v1";

/// Virtual playlist ID used for the user's Saved / Liked Songs collection.
pub const LIKED_SONGS_PLAYLIST_ID: &str = "__liked_songs__";

/// Errors produced when communicating with the Spotify Web API.
#[derive(Debug, Error)]
pub enum ApiError {
    #[error("Spotify session expired or unauthorized (HTTP 401); please sign in again")]
    Unauthorized,
    #[error("Spotify API rate limit hit; retry after {0}s")]
    RateLimited(u64),
    #[error("Spotify Web API returned HTTP {status}: {body}")]
    HttpStatus { status: u16, body: String },
    #[error("Network request failed: {0}")]
    Network(#[from] reqwest::Error),
    #[error("Failed to parse Spotify JSON payload: {0}")]
    Parse(#[from] serde_json::Error),
}

/// Authenticated Spotify user profile summary.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct UserProfile {
    pub id: String,
    pub display_name: String,
    pub product: String,
    pub country: Option<String>,
}

/// Playlist entry displayed in the left sidebar rail.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct PlaylistSummary {
    pub id: String,
    pub name: String,
    pub description: String,
    pub owner: String,
    pub track_count: usize,
    pub cover_url: Option<String>,
    pub is_liked_songs: bool,
}

/// Normalized track metadata shared across API responses, search, queue, and UI.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct TrackInfo {
    pub id: String,
    pub uri: String,
    pub title: String,
    pub artist: String,
    pub album: String,
    pub duration_ms: u32,
    pub cover_url: Option<String>,
    pub explicit: bool,
    pub track_number: u32,
    /// Accent RGB used for procedural artwork badges before/without remote cover downloads.
    pub palette_rgb: [u8; 3],
}

impl TrackInfo {
    /// Formats duration as `M:SS`.
    pub fn duration_label(&self) -> String {
        format_duration_ms(self.duration_ms)
    }
}

/// Formats milliseconds as `M:SS` (e.g. `214000` -> `"3:34"`).
pub fn format_duration_ms(ms: u32) -> String {
    let total_secs = ms / 1000;
    let mins = total_secs / 60;
    let secs = total_secs % 60;
    format!("{mins}:{secs:02}")
}

/// Deterministic accent color derived from a string seed (album or track title).
pub fn accent_from_seed(seed: &str) -> [u8; 3] {
    const PALETTE: [[u8; 3]; 8] = [
        [29, 185, 84],  // Emerald Pulse
        [249, 115, 22], // Rust Ember
        [56, 189, 248], // Cyan Wave
        [168, 85, 247], // Violet Synth
        [244, 63, 94],  // Crimson Vinyl
        [234, 179, 8],  // Amber Glow
        [20, 184, 166], // Teal Studio
        [99, 102, 241], // Indigo Night
    ];
    let hash = seed.bytes().fold(2166136261u32, |acc, b| {
        (acc ^ u32::from(b)).wrapping_mul(16777619)
    });
    PALETTE[(hash as usize) % PALETTE.len()]
}

/// Lightweight Spotify Web API client backed by `reqwest` + `rustls`.
#[derive(Clone)]
pub struct SpotifyApi {
    http: reqwest::Client,
}

impl SpotifyApi {
    /// Builds a new `SpotifyApi` with sensible timeouts and rustls TLS.
    pub fn new() -> Result<Self, ApiError> {
        let http = reqwest::Client::builder()
            .user_agent(concat!("SpotiRust/", env!("CARGO_PKG_VERSION")))
            .timeout(Duration::from_secs(15))
            .build()?;
        Ok(Self { http })
    }

    /// Exposes the underlying `reqwest::Client` so auth flows reuse the same TLS pool.
    pub fn http_client(&self) -> &reqwest::Client {
        &self.http
    }

    async fn get_json_text(&self, token: &str, url: &str) -> Result<String, ApiError> {
        let resp = self
            .http
            .get(url)
            .header(AUTHORIZATION, format!("Bearer {token}"))
            .header(ACCEPT, "application/json")
            .send()
            .await?;

        let status = resp.status();
        if status.as_u16() == 401 {
            return Err(ApiError::Unauthorized);
        }
        if status.as_u16() == 429 {
            let retry_after = resp
                .headers()
                .get("retry-after")
                .and_then(|v| v.to_str().ok())
                .and_then(|s| s.parse::<u64>().ok())
                .unwrap_or(5);
            return Err(ApiError::RateLimited(retry_after));
        }

        let body = resp.text().await?;
        if !status.is_success() {
            return Err(ApiError::HttpStatus {
                status: status.as_u16(),
                body,
            });
        }

        Ok(body)
    }

    /// Fetches the current authenticated Spotify user profile (`/v1/me`).
    pub async fn get_current_user(&self, token: &str) -> Result<UserProfile, ApiError> {
        let body = self
            .get_json_text(token, &format!("{SPOTIFY_API_BASE}/me"))
            .await?;
        parse_user_profile_json(&body)
    }

    /// Fetches the user's playlists (`/v1/me/playlists`) with Liked Songs pinned first.
    pub async fn get_user_playlists(&self, token: &str) -> Result<Vec<PlaylistSummary>, ApiError> {
        let body = self
            .get_json_text(token, &format!("{SPOTIFY_API_BASE}/me/playlists?limit=50"))
            .await?;
        let mut playlists = parse_playlists_json(&body)?;
        playlists.insert(
            0,
            PlaylistSummary {
                id: LIKED_SONGS_PLAYLIST_ID.to_owned(),
                name: "Liked Songs".to_owned(),
                description: "Your saved tracks collection".to_owned(),
                owner: "You".to_owned(),
                track_count: 0,
                cover_url: None,
                is_liked_songs: true,
            },
        );
        Ok(playlists)
    }

    /// Fetches the user's Liked Songs (`/v1/me/tracks`).
    pub async fn get_liked_songs(
        &self,
        token: &str,
        limit: usize,
    ) -> Result<Vec<TrackInfo>, ApiError> {
        let clamped = limit.clamp(1, 50);
        let body = self
            .get_json_text(
                token,
                &format!("{SPOTIFY_API_BASE}/me/tracks?limit={clamped}"),
            )
            .await?;
        parse_playlist_items_json(&body)
    }

    /// Fetches tracks inside a playlist (or Liked Songs when `LIKED_SONGS_PLAYLIST_ID`).
    pub async fn get_playlist_tracks(
        &self,
        token: &str,
        playlist_id: &str,
    ) -> Result<Vec<TrackInfo>, ApiError> {
        if playlist_id == LIKED_SONGS_PLAYLIST_ID {
            return self.get_liked_songs(token, 50).await;
        }
        let url = format!("{SPOTIFY_API_BASE}/playlists/{playlist_id}/tracks?limit=100");
        let body = self.get_json_text(token, &url).await?;
        parse_playlist_items_json(&body)
    }

    /// Searches Spotify's catalog for tracks matching `query`.
    pub async fn search_tracks(
        &self,
        token: &str,
        query: &str,
        limit: usize,
    ) -> Result<Vec<TrackInfo>, ApiError> {
        let trimmed = query.trim();
        if trimmed.is_empty() {
            return Ok(Vec::new());
        }
        let clamped = limit.clamp(1, 50);
        let mut url = url::Url::parse(&format!("{SPOTIFY_API_BASE}/search"))
            .expect("valid static search URL");
        url.query_pairs_mut()
            .append_pair("q", trimmed)
            .append_pair("type", "track")
            .append_pair("limit", &clamped.to_string());

        let body = self.get_json_text(token, url.as_str()).await?;
        parse_tracks_search_json(&body)
    }

    /// Downloads raw image bytes for a cover art thumbnail.
    pub async fn fetch_image_bytes(&self, url: &str) -> Result<Vec<u8>, ApiError> {
        let resp = self.http.get(url).send().await?;
        if !resp.status().is_success() {
            return Err(ApiError::HttpStatus {
                status: resp.status().as_u16(),
                body: "cover art download failed".to_owned(),
            });
        }
        Ok(resp.bytes().await?.to_vec())
    }
}

// ---------------------------------------------------------------------------
// Raw Spotify Web API JSON deserialization models & parsers
// ---------------------------------------------------------------------------

#[derive(Deserialize)]
struct RawUserProfile {
    id: String,
    display_name: Option<String>,
    product: Option<String>,
    country: Option<String>,
}

#[derive(Deserialize)]
struct RawImage {
    url: String,
}

#[derive(Deserialize)]
struct RawOwner {
    display_name: Option<String>,
    id: Option<String>,
}

#[derive(Deserialize)]
struct RawPlaylistTracksRef {
    total: Option<usize>,
}

#[derive(Deserialize)]
struct RawPlaylistItem {
    id: String,
    name: String,
    description: Option<String>,
    owner: Option<RawOwner>,
    tracks: Option<RawPlaylistTracksRef>,
    #[serde(default)]
    images: Vec<RawImage>,
}

#[derive(Deserialize)]
struct RawPlaylistsPage {
    #[serde(default)]
    items: Vec<Option<RawPlaylistItem>>,
}

#[derive(Deserialize)]
struct RawArtist {
    name: String,
}

#[derive(Deserialize)]
struct RawAlbum {
    name: String,
    #[serde(default)]
    images: Vec<RawImage>,
}

#[derive(Deserialize)]
struct RawTrack {
    id: Option<String>,
    uri: String,
    name: String,
    duration_ms: u32,
    #[serde(default)]
    explicit: bool,
    #[serde(default)]
    track_number: u32,
    #[serde(default)]
    artists: Vec<RawArtist>,
    album: Option<RawAlbum>,
}

#[derive(Deserialize)]
struct RawWrappedTrackItem {
    track: Option<RawTrack>,
}

#[derive(Deserialize)]
struct RawWrappedTracksPage {
    #[serde(default)]
    items: Vec<RawWrappedTrackItem>,
}

#[derive(Deserialize)]
struct RawSearchTracksContainer {
    #[serde(default)]
    items: Vec<RawTrack>,
}

#[derive(Deserialize)]
struct RawSearchResponse {
    tracks: Option<RawSearchTracksContainer>,
}

fn convert_raw_track(raw: RawTrack, index_fallback: u32) -> Option<TrackInfo> {
    if raw.uri.is_empty() || raw.name.is_empty() {
        return None;
    }
    let artist = if raw.artists.is_empty() {
        "Unknown Artist".to_owned()
    } else {
        raw.artists
            .iter()
            .map(|a| a.name.as_str())
            .collect::<Vec<_>>()
            .join(", ")
    };
    let (album, cover_url) = match raw.album {
        Some(al) => {
            let cover = al
                .images
                .get(1)
                .or_else(|| al.images.first())
                .map(|img| img.url.clone());
            (al.name, cover)
        }
        None => ("Single".to_owned(), None),
    };
    let id = raw
        .id
        .unwrap_or_else(|| raw.uri.rsplit(':').next().unwrap_or("unknown").to_owned());
    let palette_rgb = accent_from_seed(&album);

    Some(TrackInfo {
        id,
        uri: raw.uri,
        title: raw.name,
        artist,
        album,
        duration_ms: raw.duration_ms,
        cover_url,
        explicit: raw.explicit,
        track_number: if raw.track_number > 0 {
            raw.track_number
        } else {
            index_fallback
        },
        palette_rgb,
    })
}

/// Parses `/v1/me` JSON into a `UserProfile`.
pub fn parse_user_profile_json(json: &str) -> Result<UserProfile, ApiError> {
    let raw: RawUserProfile = serde_json::from_str(json)?;
    Ok(UserProfile {
        display_name: raw.display_name.unwrap_or_else(|| raw.id.clone()),
        id: raw.id,
        product: raw.product.unwrap_or_else(|| "free".to_owned()),
        country: raw.country,
    })
}

/// Parses `/v1/me/playlists` JSON into a vector of `PlaylistSummary`.
pub fn parse_playlists_json(json: &str) -> Result<Vec<PlaylistSummary>, ApiError> {
    let page: RawPlaylistsPage = serde_json::from_str(json)?;
    let out = page
        .items
        .into_iter()
        .flatten()
        .map(|p| {
            let owner = p
                .owner
                .and_then(|o| o.display_name.or(o.id))
                .unwrap_or_else(|| "Spotify".to_owned());
            PlaylistSummary {
                id: p.id,
                name: p.name,
                description: p.description.unwrap_or_default(),
                owner,
                track_count: p.tracks.and_then(|t| t.total).unwrap_or(0),
                cover_url: p.images.first().map(|i| i.url.clone()),
                is_liked_songs: false,
            }
        })
        .collect();
    Ok(out)
}

/// Parses `/v1/playlists/{id}/tracks` or `/v1/me/tracks` JSON into `TrackInfo` items.
pub fn parse_playlist_items_json(json: &str) -> Result<Vec<TrackInfo>, ApiError> {
    let page: RawWrappedTracksPage = serde_json::from_str(json)?;
    let out = page
        .items
        .into_iter()
        .enumerate()
        .filter_map(|(idx, item)| {
            item.track
                .and_then(|t| convert_raw_track(t, (idx + 1) as u32))
        })
        .collect();
    Ok(out)
}

/// Parses `/v1/search?type=track` JSON into `TrackInfo` items.
pub fn parse_tracks_search_json(json: &str) -> Result<Vec<TrackInfo>, ApiError> {
    let resp: RawSearchResponse = serde_json::from_str(json)?;
    let out = resp
        .tracks
        .map(|container| {
            container
                .items
                .into_iter()
                .enumerate()
                .filter_map(|(idx, t)| convert_raw_track(t, (idx + 1) as u32))
                .collect()
        })
        .unwrap_or_default();
    Ok(out)
}

// ---------------------------------------------------------------------------
// Curated Offline Demo Library (--demo mode)
// ---------------------------------------------------------------------------

/// Offline demo playlists + tracks so anyone can test SpotiRust immediately without credentials.
pub struct DemoLibrary {
    pub playlists: Vec<PlaylistSummary>,
    pub tracks_by_playlist: Vec<(String, Vec<TrackInfo>)>,
}

fn demo_track(
    id: &str,
    title: &str,
    artist: &str,
    album: &str,
    duration_ms: u32,
    track_number: u32,
    palette_rgb: [u8; 3],
) -> TrackInfo {
    TrackInfo {
        id: id.to_owned(),
        uri: format!("spotify:track:{id}"),
        title: title.to_owned(),
        artist: artist.to_owned(),
        album: album.to_owned(),
        duration_ms,
        cover_url: None,
        explicit: false,
        track_number,
        palette_rgb,
    }
}

/// Builds the curated offline demo library.
pub fn demo_library() -> DemoLibrary {
    let midnight_coding = vec![
        demo_track(
            "4cOdK2wGLETKBW3PvgPWqT",
            "Zero-Cost Abstractions",
            "Ferrous Pulse",
            "Cargo Release Sessions",
            224_000,
            1,
            [29, 185, 84],
        ),
        demo_track(
            "3n3Ppam7vgaVa1iaRUc9Lp",
            "Borrow Checker Blues",
            "Lifetime Collective",
            "Safe Memory Vol. 2",
            198_000,
            2,
            [249, 115, 22],
        ),
        demo_track(
            "7qiZfU4dY1lWllzX7mPBI3",
            "Async Tokio Midnight",
            "Channel Drift",
            "Non-Blocking Echoes",
            246_000,
            3,
            [56, 189, 248],
        ),
        demo_track(
            "0VjIjW4GlUZAMYd2vXMi3b",
            "Neon Framebuffer",
            "Immediate Mode",
            "60 FPS Dreams",
            211_000,
            4,
            [168, 85, 247],
        ),
        demo_track(
            "2Fxmhks0bxGSBdJ92vM42m",
            "320 kbps Ogg Horizon",
            "Librespot Ensemble",
            "Native Audio Craft",
            262_000,
            5,
            [20, 184, 166],
        ),
        demo_track(
            "1BxfuPKGuaTgP7aM0Bbdwr",
            "Stack Frame Serenity",
            "Ferrous Pulse",
            "Cargo Release Sessions",
            189_000,
            6,
            [234, 179, 8],
        ),
    ];

    let synthwave_drive = vec![
        demo_track(
            "5HCyWlXZPP0y6Gqq8TgA20",
            "Cairo Rain Overdrive",
            "Nile Analog",
            "Outrun Delta",
            234_000,
            1,
            [244, 63, 94],
        ),
        demo_track(
            "6habFhsOp2NvshLv26DqMb",
            "Chrome Horizon 1986",
            "Tape Deck Runners",
            "Laser Telemetry",
            258_000,
            2,
            [168, 85, 247],
        ),
        demo_track(
            "4Dvkj6JhhA12EX05fT7y2e",
            "Turbocharged Arpeggio",
            "Vector Highway",
            "Nightshift FM",
            205_000,
            3,
            [56, 189, 248],
        ),
        demo_track(
            "0e7ipj03S05BNilyu5bRzt",
            "Obsidian Streetlights",
            "Nile Analog",
            "Outrun Delta",
            241_000,
            4,
            [249, 115, 22],
        ),
    ];

    let deep_focus = vec![
        demo_track(
            "2takcwOaAZWiXQijPHIx7B",
            "Sub-30MB Quiet Room",
            "Minimalist Core",
            "Low Overhead",
            274_000,
            1,
            [20, 184, 166],
        ),
        demo_track(
            "3KkXRkHbMCARz0aVfEt68P",
            "Binary Raindrops",
            "Acoustic Compiler",
            "Cold Start 0.2s",
            218_000,
            2,
            [99, 102, 241],
        ),
        demo_track(
            "7MXVkk9YMctZqd1Srtv4MB",
            "Monochrome Piano Loop",
            "Minimalist Core",
            "Low Overhead",
            195_000,
            3,
            [29, 185, 84],
        ),
        demo_track(
            "1zi7xx7UVEFkmKfv06H8x0",
            "Threads in Harmony",
            "Acoustic Compiler",
            "Cold Start 0.2s",
            231_000,
            4,
            [56, 189, 248],
        ),
    ];

    let liked = vec![
        midnight_coding[0].clone(),
        synthwave_drive[0].clone(),
        midnight_coding[2].clone(),
        deep_focus[0].clone(),
        synthwave_drive[1].clone(),
        midnight_coding[4].clone(),
        deep_focus[1].clone(),
    ];

    let playlists = vec![
        PlaylistSummary {
            id: LIKED_SONGS_PLAYLIST_ID.to_owned(),
            name: "Liked Songs".to_owned(),
            description: "Hand-picked favorites in Demo Preview".to_owned(),
            owner: "Demo Listener".to_owned(),
            track_count: liked.len(),
            cover_url: None,
            is_liked_songs: true,
        },
        PlaylistSummary {
            id: "demo_midnight_coding".to_owned(),
            name: "Midnight Rust Coding".to_owned(),
            description: "Zero-distraction beats for shipping native code".to_owned(),
            owner: "SpotiRust".to_owned(),
            track_count: midnight_coding.len(),
            cover_url: None,
            is_liked_songs: false,
        },
        PlaylistSummary {
            id: "demo_synthwave_drive".to_owned(),
            name: "Neon Synthwave Drive".to_owned(),
            description: "Analog arpeggios and late-night cruising".to_owned(),
            owner: "SpotiRust".to_owned(),
            track_count: synthwave_drive.len(),
            cover_url: None,
            is_liked_songs: false,
        },
        PlaylistSummary {
            id: "demo_deep_focus".to_owned(),
            name: "Deep Focus Beats".to_owned(),
            description: "Ambient minimalism while keeping RAM under 30 MB".to_owned(),
            owner: "SpotiRust".to_owned(),
            track_count: deep_focus.len(),
            cover_url: None,
            is_liked_songs: false,
        },
    ];

    let tracks_by_playlist = vec![
        (LIKED_SONGS_PLAYLIST_ID.to_owned(), liked),
        ("demo_midnight_coding".to_owned(), midnight_coding),
        ("demo_synthwave_drive".to_owned(), synthwave_drive),
        ("demo_deep_focus".to_owned(), deep_focus),
    ];

    DemoLibrary {
        playlists,
        tracks_by_playlist,
    }
}

/// Filters all offline demo tracks matching `query` (case-insensitive across title, artist, album).
pub fn search_demo_tracks(library: &DemoLibrary, query: &str) -> Vec<TrackInfo> {
    let needle = query.trim().to_lowercase();
    if needle.is_empty() {
        return Vec::new();
    }
    let mut seen = std::collections::HashSet::new();
    let mut results = Vec::new();
    for (_, tracks) in &library.tracks_by_playlist {
        for track in tracks {
            if !seen.insert(track.uri.clone()) {
                continue;
            }
            if track.title.to_lowercase().contains(&needle)
                || track.artist.to_lowercase().contains(&needle)
                || track.album.to_lowercase().contains(&needle)
            {
                results.push(track.clone());
            }
        }
    }
    results
}
