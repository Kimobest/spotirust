use std::time::Duration;

use spotirust::api::{
    demo_library, format_duration_ms, parse_playlist_items_json, parse_playlists_json,
    parse_tracks_search_json, parse_user_profile_json, search_demo_tracks,
};
use spotirust::auth::{
    bind_addr_from_redirect, build_authorize_url, generate_pkce_pair, load_auth_from,
    parse_callback_request, pkce_challenge, save_auth_to, AuthError, StoredAuth,
    DEFAULT_REDIRECT_URI,
};
use spotirust::player::{parse_spotify_uri, run_player_loop, PlayerCommand, PlayerState};
use tempfile::tempdir;
use tokio::sync::mpsc;

#[test]
fn pkce_challenge_matches_rfc7636_vector() {
    // Official RFC 7636 Appendix B test vector.
    let verifier = "dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk";
    let expected = "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM";
    assert_eq!(pkce_challenge(verifier), expected);

    let pair_a = generate_pkce_pair();
    let pair_b = generate_pkce_pair();
    assert_ne!(pair_a.verifier, pair_b.verifier);
    assert_eq!(pkce_challenge(&pair_a.verifier), pair_a.challenge);
}

#[test]
fn authorize_url_and_callback_validation_work() {
    let url = build_authorize_url("test_client_123", DEFAULT_REDIRECT_URI, "chal_abc", "st_99")
        .expect("valid authorize URL");
    assert!(url.contains("client_id=test_client_123"));
    assert!(url.contains("code_challenge_method=S256"));
    assert!(url.contains("code_challenge=chal_abc"));
    assert!(url.contains("state=st_99"));

    assert_eq!(
        bind_addr_from_redirect(DEFAULT_REDIRECT_URI).unwrap(),
        "127.0.0.1:8888"
    );

    let code = parse_callback_request("GET /callback?code=AQD12345&state=st_99 HTTP/1.1", "st_99")
        .expect("valid callback");
    assert_eq!(code, "AQD12345");

    let mismatch =
        parse_callback_request("GET /callback?code=AQD12345&state=wrong HTTP/1.1", "st_99");
    assert!(matches!(mismatch, Err(AuthError::StateMismatch)));

    let denied = parse_callback_request(
        "GET /callback?error=access_denied&state=st_99 HTTP/1.1",
        "st_99",
    );
    assert!(matches!(denied, Err(AuthError::AuthorizationDenied(_))));
}

#[test]
fn auth_persistence_roundtrip_and_expiry() {
    let dir = tempdir().expect("temp dir");
    let file = dir.path().join("auth_tokens.json");

    assert!(load_auth_from(&file).unwrap().is_none());

    let auth = StoredAuth {
        client_id: "cid_demo".to_owned(),
        redirect_uri: DEFAULT_REDIRECT_URI.to_owned(),
        access_token: "tok_secret_123".to_owned(),
        refresh_token: Some("ref_456".to_owned()),
        expires_at_unix: 100, // in the past -> expired
        scope: "streaming".to_owned(),
    };
    assert!(auth.is_expired());
    assert!(auth.can_refresh());

    save_auth_to(&file, &auth).expect("save auth");
    let loaded = load_auth_from(&file).expect("load auth").expect("present");
    assert_eq!(loaded, auth);
}

#[test]
fn spotify_web_api_json_parsers_handle_real_payloads() {
    let profile_json = r#"{
        "id": "kareem_dev",
        "display_name": "Kareem",
        "product": "premium",
        "country": "EG"
    }"#;
    let profile = parse_user_profile_json(profile_json).expect("profile");
    assert_eq!(profile.display_name, "Kareem");
    assert_eq!(profile.product, "premium");

    let playlists_json = r#"{
        "items": [
            {
                "id": "pl_1",
                "name": "Rust Night Drive",
                "description": "Fast beats",
                "owner": { "display_name": "Kareem" },
                "tracks": { "total": 42 },
                "images": [{ "url": "https://i.scdn.co/image/demo" }]
            },
            null
        ]
    }"#;
    let playlists = parse_playlists_json(playlists_json).expect("playlists");
    assert_eq!(playlists.len(), 1);
    assert_eq!(playlists[0].name, "Rust Night Drive");
    assert_eq!(playlists[0].track_count, 42);

    let items_json = r#"{
        "items": [
            {
                "track": {
                    "id": "4cOdK2wGLETKBW3PvgPWqT",
                    "uri": "spotify:track:4cOdK2wGLETKBW3PvgPWqT",
                    "name": "Zero-Cost Melody",
                    "duration_ms": 214000,
                    "explicit": false,
                    "track_number": 3,
                    "artists": [{ "name": "Ferris" }, { "name": "Tokio" }],
                    "album": { "name": "Cargo Release", "images": [] }
                }
            },
            { "track": null }
        ]
    }"#;
    let tracks = parse_playlist_items_json(items_json).expect("playlist items");
    assert_eq!(tracks.len(), 1);
    assert_eq!(tracks[0].artist, "Ferris, Tokio");
    assert_eq!(tracks[0].duration_label(), "3:34");
    assert_eq!(format_duration_ms(65_000), "1:05");

    let search_json = r#"{
        "tracks": {
            "items": [
                {
                    "id": "3n3Ppam7vgaVa1iaRUc9Lp",
                    "uri": "spotify:track:3n3Ppam7vgaVa1iaRUc9Lp",
                    "name": "Native Groove",
                    "duration_ms": 185000,
                    "artists": [{ "name": "Rustacean" }],
                    "album": { "name": "Low RAM", "images": [] }
                }
            ]
        }
    }"#;
    let found = parse_tracks_search_json(search_json).expect("search");
    assert_eq!(found.len(), 1);
    assert_eq!(found[0].title, "Native Groove");
}

#[test]
fn spotify_uri_parser_and_demo_search_work() {
    assert!(parse_spotify_uri("spotify:track:4cOdK2wGLETKBW3PvgPWqT").is_ok());
    assert!(parse_spotify_uri("not-a-valid-uri").is_err());

    let lib = demo_library();
    assert!(lib.playlists.len() >= 4);
    let hits = search_demo_tracks(&lib, "tokio");
    assert!(!hits.is_empty());
    assert!(hits.iter().any(|t| t.title.contains("Tokio")));
}

async fn drain_latest(rx: &mut mpsc::UnboundedReceiver<PlayerState>) -> PlayerState {
    let mut latest = tokio::time::timeout(Duration::from_secs(2), rx.recv())
        .await
        .expect("player state timeout")
        .expect("player channel closed");
    while let Ok(newer) = rx.try_recv() {
        latest = newer;
    }
    latest
}

#[tokio::test]
async fn player_command_channel_controls_demo_playback() {
    let (cmd_tx, cmd_rx) = mpsc::channel(32);
    let (state_tx, mut state_rx) = mpsc::unbounded_channel();

    let worker = tokio::spawn(run_player_loop(cmd_rx, state_tx, true));

    let init = drain_latest(&mut state_rx).await;
    assert!(init.demo_mode);
    assert!(init.is_playing);
    assert!(init.current_track.is_some());
    let first_uri = init.current_track.as_ref().unwrap().uri.clone();

    cmd_tx.send(PlayerCommand::Pause).await.unwrap();
    let paused = drain_latest(&mut state_rx).await;
    assert!(!paused.is_playing);

    cmd_tx.send(PlayerCommand::SetVolume(32_768)).await.unwrap();
    let vol_state = drain_latest(&mut state_rx).await;
    assert_eq!(vol_state.volume, 32_768);

    cmd_tx.send(PlayerCommand::Seek(42_000)).await.unwrap();
    let seeked = drain_latest(&mut state_rx).await;
    assert_eq!(seeked.progress_ms, 42_000);

    cmd_tx.send(PlayerCommand::Next).await.unwrap();
    let next = drain_latest(&mut state_rx).await;
    assert!(next.is_playing);
    assert_ne!(next.current_track.as_ref().unwrap().uri, first_uri);

    cmd_tx
        .send(PlayerCommand::Play(first_uri.clone()))
        .await
        .unwrap();
    let played = drain_latest(&mut state_rx).await;
    assert_eq!(played.current_track.as_ref().unwrap().uri, first_uri);

    cmd_tx.send(PlayerCommand::Shutdown).await.unwrap();
    worker.await.expect("clean shutdown");
}
