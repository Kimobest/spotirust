<p align="center">
  <img src="assets/banner.png" alt="SpotiRust — Ultra-Lightweight Native Spotify Client in Rust" width="100%">
</p>

<p align="center">
  <img src="https://img.shields.io/badge/Language-100%25_Rust-F97316?style=for-the-badge&logo=rust&logoColor=white" alt="100% Rust">
  <img src="https://img.shields.io/badge/Audio-librespot_320_kbps-1DB954?style=for-the-badge&logo=spotify&logoColor=white" alt="librespot 320 kbps">
  <img src="https://img.shields.io/badge/RAM-~25--40_MB-38BDF8?style=for-the-badge" alt="Low RAM">
  <img src="https://img.shields.io/badge/Platforms-Windows_|_macOS_|_Linux-64748B?style=for-the-badge" alt="Cross-Platform">
  <a href="https://github.com/Kimobest/spotirust/releases/latest"><img src="https://img.shields.io/github/v/release/Kimobest/spotirust?style=for-the-badge&color=1DB954" alt="Latest Release"></a>
</p>

<h1 align="center">SpotiRust</h1>

<p align="center">
  <strong>An ultra-lightweight, native Spotify Desktop client built in 100% Rust.</strong><br>
  Zero Electron. Zero Chromium WebViews. Instant startup, ~25–40 MB RAM, and crisp 320 kbps native audio.
</p>

---

## Live Preview

<p align="center">
  <img src="assets/demo.gif" alt="SpotiRust Live Demo" width="90%">
</p>

<p align="center">
  <em>Watch the full 1080p narrated walkthrough: <a href="assets/spotirust-demo.mp4"><strong>assets/spotirust-demo.mp4</strong></a></em>
</p>

### Native GPU Audio Console

<p align="center">
  <img src="assets/app-preview.png" alt="SpotiRust Native egui Console" width="92%">
</p>

---

## Why SpotiRust?

The official desktop Spotify app bundles a full Chromium browser via Electron, regularly consuming **400–800 MB of RAM** and spiking CPU even while sitting idle. **SpotiRust** replaces the entire stack with native Rust:

| Metric | Official Spotify Desktop | **SpotiRust** |
|---|---|---|
| **Runtime** | Electron / Chromium / JS | **100% Native Rust binary** |
| **Memory Footprint** | ~450 – 850 MB RAM | **~25 – 40 MB RAM** |
| **Cold Startup** | 3 – 6 seconds | **Instant (< 0.3s)** |
| **Audio Engine** | Bundled CEF / binary | **`librespot` + `rodio` (320 kbps)** |
| **UI Threading** | Shared JS main loop | **GPU `egui` decoupled from Tokio via `mpsc`** |
| **Idle CPU** | Background renderer threads | **Near 0% (calm repaint throttling)** |

---

## Features

- **Native 320 kbps Audio Streaming:** Built on `librespot-core`, `librespot-playback` (`rodio` backend), and `librespot-metadata` with gapless playback and loudness normalization.
- **Zero-Freeze Decoupled Architecture:** Multi-threaded `tokio` runtime handles audio streaming, Spotify Web API queries, OAuth handshakes, and cover-art decoding completely off the UI thread over `tokio::sync::mpsc` channels.
- **OAuth 2.0 PKCE Sign-In + Auto-Refresh:** Secure browser login via loopback `http://127.0.0.1:8888/callback` (no client secret needed) with automatic token persistence and silent refresh across launches.
- **Instant Search & Full Library:** Browse **Liked Songs**, user playlists, and search Spotify's entire catalog with debounced live queries.
- **Bespoke Dark Studio Console UI:** Custom vector-drawn transport controls, interactive seek/volume scrubbers, procedural vinyl medallions, live ambient spectrum bars, and keyboard shortcuts (`Space` Play/Pause, `Ctrl+F` Search, `Left`/`Right` ±10s seek).
- **Instant Offline Demo Mode:** Try the full interface immediately without credentials using `--demo` or clicking **Launch Demo Mode**.

---

## Download

Grab the native installer or portable binary for your platform from the **[Releases Page](https://github.com/Kimobest/spotirust/releases/latest)**:

| Platform | Package | Notes |
|---|---|---|
| **Windows (Installer)** | `SpotiRust-0.1.0-Setup.exe` | Standard Windows wizard installer with Start Menu & optional Desktop shortcut |
| **Windows (Portable)** | `SpotiRust-windows-x86_64.exe` | Standalone `.exe` with embedded icon — double-click and run |
| **macOS (Apple Silicon)** | `SpotiRust-macos-arm64.dmg` | Native `SpotiRust.app` bundle — drag into Applications |
| **Linux (Debian / Ubuntu)** | `spotirust_0.1.0_amd64.deb` | Installs `/usr/bin/spotirust` with app icon & desktop launcher |
| **Linux (Portable)** | `spotirust-linux-x86_64.tar.gz` | Standalone binary archive |
| **Verification** | `SHA256SUMS.txt` | SHA-256 checksums for every release artifact |

---

## Quick Start (Spotify OAuth PKCE Setup)

> **Note:** Native audio playback via `librespot` requires a **Spotify Premium** account. You can also explore the full interface offline anytime using **Demo Mode**.

1. Go to the [Spotify Developer Dashboard](https://developer.spotify.com/dashboard) and click **Create App**.
2. Add the following **Redirect URI** (exact match):
   ```text
   http://127.0.0.1:8888/callback
   ```
3. Copy your app's **Client ID**.
4. Open **SpotiRust**, paste your Client ID, and click **Sign In With Spotify (Browser)**.
5. Approve in your browser — SpotiRust saves and refreshes your OAuth tokens locally so you don't need to sign in again.

You can also pass your Client ID via environment variable:
```powershell
$env:SPOTIFY_CLIENT_ID = "your_32_char_client_id"
.\SpotiRust.exe
```

Or launch directly in offline preview mode:
```powershell
.\SpotiRust.exe --demo
```

---

## Architecture

```text
spotirust/
├── Cargo.toml           # Release-optimized (opt-level=3, LTO, strip=true)
├── build.rs             # Embeds icon.ico & PE metadata on Windows
├── src/
│   ├── main.rs          # Tokio multi-thread runtime, channel wiring, eframe launch
│   ├── auth.rs          # OAuth 2.0 PKCE browser flow, loopback callback, token persistence
│   ├── api.rs           # Spotify Web API client (playlists, search, tracks) + Demo catalog
│   ├── player.rs        # librespot Session + Player (rodio) listening to PlayerCommand
│   └── ui.rs            # Native dark-themed GPU egui audio console
└── tests/
    └── core_tests.rs    # PKCE, OAuth callback, JSON parsing & async player channel tests
```

```text
+-----------------------+     mpsc::Sender<PlayerCommand>     +----------------------------+
|   Native egui UI      | ----------------------------------> |   Tokio Audio Worker       |
|   (Main GPU Thread)   | <---------------------------------- |   librespot + rodio sink   |
|                       |    mpsc::Unbounded<PlayerState>     +----------------------------+
|   ~25 FPS playing     |
|   ~2 Hz idle          |     mpsc::Sender<ApiCommand>        +----------------------------+
|                       | ----------------------------------> |   Tokio Web API Worker     |
|                       | <---------------------------------- |   reqwest + rustls + PKCE  |
+-----------------------+       mpsc::Unbounded<ApiEvent>     +----------------------------+
```

---

## Building From Source

### Prerequisites
- Rust stable toolchain (`1.80+`)
- **Linux only:** ALSA & X11/OpenGL dev headers:
  ```bash
  sudo apt-get install libasound2-dev pkg-config libxcb-render0-dev libxcb-shape0-dev libxcb-xfixes0-dev libxkbcommon-dev libgl1-mesa-dev
  ```

### Compile & Run
```bash
git clone https://github.com/Kimobest/spotirust.git
cd spotirust
cargo run --release
# Or test instantly in offline demo mode:
cargo run --release -- --demo
```

### Run Tests & Lints
```bash
cargo clippy --all-targets -- -D warnings
cargo test --all-targets
```

---

## License

MIT License — see [LICENSE](LICENSE) for details.
