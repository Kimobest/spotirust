#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

//! Entry point for SpotiRust: spins up the multi-threaded Tokio runtime, wires
//! `mpsc` channels between the UI thread and both async workers (audio engine +
//! Spotify Web API), embeds the window icon, and launches the native `eframe` window.

use std::path::PathBuf;
use std::sync::Arc;

use eframe::egui;
use tokio::sync::mpsc;

use spotirust::api::SpotifyApi;
use spotirust::auth::{self, StoredAuth};
use spotirust::player;
use spotirust::ui::{ApiCommand, ApiEvent, LaunchConfig, SpotiRustApp};

const ICON_PNG: &[u8] = include_bytes!("../assets/icon-64.png");

fn parse_launch_args() -> LaunchConfig {
    let mut cfg = LaunchConfig::default();
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--demo" => cfg.demo_mode = true,
            "--screenshot" => {
                if let Some(path) = args.next() {
                    cfg.screenshot_path = Some(PathBuf::from(path));
                }
            }
            _ => {}
        }
    }
    cfg
}

fn load_window_icon() -> Option<egui::IconData> {
    let img = image::load_from_memory(ICON_PNG).ok()?.into_rgba8();
    let (width, height) = img.dimensions();
    Some(egui::IconData {
        rgba: img.into_raw(),
        width,
        height,
    })
}

/// Spawns the decoupled Spotify Web API & OAuth background task on Tokio.
fn spawn_api_worker(
    runtime: &tokio::runtime::Handle,
) -> (mpsc::Sender<ApiCommand>, mpsc::UnboundedReceiver<ApiEvent>) {
    let (cmd_tx, mut cmd_rx) = mpsc::channel::<ApiCommand>(32);
    let (evt_tx, evt_rx) = mpsc::unbounded_channel::<ApiEvent>();

    runtime.spawn(async move {
        let api = match SpotifyApi::new() {
            Ok(client) => client,
            Err(err) => {
                let _ = evt_tx.send(ApiEvent::ApiError(format!(
                    "Failed to initialize HTTPS client: {err}"
                )));
                return;
            }
        };

        let mut session_auth: Option<StoredAuth> = None;

        while let Some(cmd) = cmd_rx.recv().await {
            match cmd {
                ApiCommand::RestoreSession => match auth::load_auth() {
                    Ok(Some(saved)) => {
                        match auth::ensure_valid_auth(saved, api.http_client()).await {
                            Ok(fresh) => match api.get_current_user(&fresh.access_token).await {
                                Ok(profile) => {
                                    session_auth = Some(fresh.clone());
                                    let _ = evt_tx.send(ApiEvent::AuthReady {
                                        auth: fresh,
                                        profile,
                                    });
                                }
                                Err(_) => {
                                    let _ = evt_tx.send(ApiEvent::NoSavedSession);
                                }
                            },
                            Err(_) => {
                                let _ = evt_tx.send(ApiEvent::NoSavedSession);
                            }
                        }
                    }
                    _ => {
                        let _ = evt_tx.send(ApiEvent::NoSavedSession);
                    }
                },

                ApiCommand::LoginPkce {
                    client_id,
                    redirect_uri,
                } => {
                    match auth::login_with_pkce(&client_id, &redirect_uri, api.http_client()).await
                    {
                        Ok(fresh) => match api.get_current_user(&fresh.access_token).await {
                            Ok(profile) => {
                                session_auth = Some(fresh.clone());
                                let _ = evt_tx.send(ApiEvent::AuthReady {
                                    auth: fresh,
                                    profile,
                                });
                            }
                            Err(e) => {
                                let _ = evt_tx.send(ApiEvent::AuthFailed(format!(
                                    "Token received, but profile lookup failed: {e}"
                                )));
                            }
                        },
                        Err(e) => {
                            let _ = evt_tx.send(ApiEvent::AuthFailed(e.to_string()));
                        }
                    }
                }

                ApiCommand::LoginManualToken {
                    access_token,
                    client_id,
                } => {
                    let stored = StoredAuth::from_manual_token(access_token, client_id);
                    match api.get_current_user(&stored.access_token).await {
                        Ok(profile) => {
                            let _ = auth::save_auth(&stored);
                            session_auth = Some(stored.clone());
                            let _ = evt_tx.send(ApiEvent::AuthReady {
                                auth: stored,
                                profile,
                            });
                        }
                        Err(e) => {
                            let _ = evt_tx.send(ApiEvent::AuthFailed(format!(
                                "Manual token validation failed: {e}"
                            )));
                        }
                    }
                }

                ApiCommand::RefreshPlaylists => {
                    if let Some(token) = valid_token(&mut session_auth, &api).await {
                        match api.get_user_playlists(&token).await {
                            Ok(list) => {
                                let _ = evt_tx.send(ApiEvent::PlaylistsLoaded(list));
                            }
                            Err(e) => {
                                let _ = evt_tx.send(ApiEvent::ApiError(e.to_string()));
                            }
                        }
                    }
                }

                ApiCommand::LoadPlaylistTracks { playlist_id } => {
                    if let Some(token) = valid_token(&mut session_auth, &api).await {
                        match api.get_playlist_tracks(&token, &playlist_id).await {
                            Ok(tracks) => {
                                let _ = evt_tx.send(ApiEvent::PlaylistTracksLoaded {
                                    playlist_id,
                                    tracks,
                                });
                            }
                            Err(e) => {
                                let _ = evt_tx.send(ApiEvent::ApiError(e.to_string()));
                            }
                        }
                    }
                }

                ApiCommand::SearchTracks { query } => {
                    if let Some(token) = valid_token(&mut session_auth, &api).await {
                        match api.search_tracks(&token, &query, 25).await {
                            Ok(tracks) => {
                                let _ = evt_tx.send(ApiEvent::SearchResults { query, tracks });
                            }
                            Err(e) => {
                                let _ = evt_tx.send(ApiEvent::ApiError(e.to_string()));
                            }
                        }
                    }
                }

                ApiCommand::FetchCoverArt { url } => {
                    let api_clone = api.clone();
                    let evt_clone = evt_tx.clone();
                    tokio::spawn(async move {
                        if let Ok(bytes) = api_clone.fetch_image_bytes(&url).await {
                            if let Ok(img) = image::load_from_memory(&bytes) {
                                let resized = img.thumbnail(128, 128).into_rgba8();
                                let (w, h) = resized.dimensions();
                                let _ = evt_clone.send(ApiEvent::CoverArtLoaded {
                                    url,
                                    width: w as usize,
                                    height: h as usize,
                                    rgba: resized.into_raw(),
                                });
                            }
                        }
                    });
                }

                ApiCommand::SignOut => {
                    session_auth = None;
                    let _ = auth::clear_auth();
                    let _ = evt_tx.send(ApiEvent::SignedOut);
                }
            }
        }
    });

    (cmd_tx, evt_rx)
}

async fn valid_token(session_auth: &mut Option<StoredAuth>, api: &SpotifyApi) -> Option<String> {
    let current = session_auth.clone()?;
    match auth::ensure_valid_auth(current, api.http_client()).await {
        Ok(fresh) => {
            let token = fresh.access_token.clone();
            *session_auth = Some(fresh);
            Some(token)
        }
        Err(_) => session_auth.as_ref().map(|a| a.access_token.clone()),
    }
}

fn main() -> eframe::Result<()> {
    let launch = parse_launch_args();

    // Multi-threaded Tokio runtime completely decoupled from the UI thread.
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .thread_name("spotirust-tokio")
        .enable_all()
        .build()
        .expect("failed to initialize Tokio runtime");

    let (player_tx, player_rx) = player::spawn_player_worker(runtime.handle(), launch.demo_mode);
    let (api_tx, api_rx) = spawn_api_worker(runtime.handle());

    let mut viewport = egui::ViewportBuilder::default()
        .with_title("SpotiRust")
        .with_inner_size([1240.0, 780.0])
        .with_min_inner_size([920.0, 620.0]);

    if let Some(icon) = load_window_icon() {
        viewport = viewport.with_icon(Arc::new(icon));
    }

    let options = eframe::NativeOptions {
        viewport,
        ..Default::default()
    };

    let result = eframe::run_native(
        "SpotiRust",
        options,
        Box::new(move |cc| {
            Ok(Box::new(SpotiRustApp::new(
                cc, player_tx, player_rx, api_tx, api_rx, launch,
            )))
        }),
    );

    // Keep Tokio alive until the native window exits, then shut down gracefully.
    runtime.shutdown_timeout(std::time::Duration::from_secs(2));
    result
}
