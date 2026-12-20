# MiroTalk Music — Native Windows Low-Latency Client (Rust)

A native Windows desktop client written in Rust for **MiroTalk P2P** music and voice lessons. It connects directly to the same MiroTalk server (e.g. `https://meet.nuritagami.com`) and WebRTC peer sessions as browser participants—so **the teacher can run this native Windows app while students stay in Chrome, Edge, or Safari with zero downloads**.

## Why a Native Windows Client?

Browsers add audio latency on Windows through the shared OS audio mixer, WebRTC AEC/AGC/NS pipelines, 20 ms default Opus ptime, and an adaptive jitter buffer that commonly sits at 40–80 ms. This client eliminates the Windows-side browser audio overhead:

- **Native WASAPI Exclusive Mode (with automatic Shared fallback):** Bypasses the Windows audio mixer for ~3–5 ms hardware periods (`wasapi` crate, event-driven `EventsExclusive` → `EventsShared`).
- **Pure-Rust Opus Restricted Low-Delay (`opus1`):** 48 kHz, 10 ms frames (`480` samples), 128 kbps CBR, DTX off, FEC off — matching MiroTalk's `applyMusicOpusSdp` negotiation (`ptime=10`, `maxptime=10`, `minptime=10`, `maxaveragebitrate=128000`, `cbr=1`, `usedtx=0`, `useinbandfec=0`).
- **Tunable Minimal Audio Jitter Buffer:** Configurable from **10 ms to 60 ms** (default **10 ms**) with automatic Opus Packet Loss Concealment (PLC) on underruns.
- **Native WebRTC (`webrtc-rs`) + H.264 Video (`openh264` + Windows Media Foundation `nokhwa`):** Speaks MiroTalk's exact Socket.IO v4 signaling protocol (`join`, `serverInfo`, `addPeer` with Coturn STUN/TURN `iceServers`, `relaySDP`/`sessionDescription`, `relayICE`/`iceCandidate`, `removePeer`, `peerStatus`) and `"chat"` `RTCDataChannel` messages.
- **MiroTalk-Styled Dark UI (Tauri v2 / WebView2):** Familiar dark glassmorphism lobby, video stage, bottom control toolbar, live WASAPI & jitter HUD, audio/camera device picker, and in-call chat drawer.

## Workspace Layout

```text
clients/windows/
├── Cargo.toml           # Workspace root (Rust 2024 edition)
├── core/                # mirotalk-win-core: signaling, WebRTC, WASAPI, Opus, H.264, jitter buffer
│   └── src/
│       ├── audio.rs     # Opus RestrictedLowDelay + Windows WASAPI Exclusive/Shared engine
│       ├── jitter.rs    # Minimal-latency RTP sequence-ordered jitter buffer
│       ├── sdp.rs       # Music Opus SDP munger (10 ms ptime, 128 kbps CBR)
│       ├── session.rs   # MiroTalkController + WebRTC RTCPeerConnection + DataChannel orchestration
│       ├── settings.rs  # %APPDATA%\MiroTalkMusic\settings.json persistence
│       ├── signaling.rs # Async Engine.IO v4 / Socket.IO v4 WebSocket client
│       └── video.rs     # OpenH264 Baseline codec, RFC 6184 depacketizer, Windows Media Foundation camera
├── app/                 # mirotalk-win-app: Tauri v2 Windows desktop shell
│   ├── src/main.rs      # IPC command bridge & event emitter
│   ├── tauri.conf.json  # Window, CSP, and NSIS/MSI bundle configuration
│   └── icons/           # App icons derived from MiroTalk PWA icon
└── ui/                  # Static WebView2 frontend (zero JS bundler required)
    ├── index.html       # Lobby, call stage, toolbar, Settings <dialog>, Chat popover
    ├── styles.css       # MiroTalk dark palette and responsive video grid
    └── app.js           # Tauri invoke/listen wiring, canvas frame rendering, a11y fallbacks
```

## Download a Prebuilt Windows `.exe` (No Rust Required)

Every push and pull request modifying `clients/windows/` runs the **Windows Native Client** GitHub Actions workflow on `windows-latest`:

1. Open the **Actions** tab (or the PR checks) on GitHub and click the latest **Windows Native Client** workflow run.
2. Under **Artifacts**, download **`mirotalk-music-windows-x64`**.
3. Extract and run `mirotalk-win-app.exe` on Windows 10/11 (WebView2 Runtime is built into Windows 11 and modern Windows 10).

## Building Locally on Windows 10 / 11

### Prerequisites

1. **Rust (stable, >= 1.98):** Install via [rustup.rs](https://rustup.rs/) with the `x86_64-pc-windows-msvc` toolchain.
2. **Visual Studio Build Tools 2022** with the **Desktop development with C++** workload (needed by `openh264-sys2` and Tauri).
3. **WebView2 Runtime** (preinstalled on Windows 11 and updated Windows 10).

### Run / Build Commands

```powershell
cd clients\windows

# Run unit tests (SDP munging, jitter buffer, Opus 10 ms roundtrip, OpenH264 & RFC 6184)
cargo test --workspace

# Run in development mode
cargo run -p mirotalk-win-app

# Build optimized standalone executable (output: target\release\mirotalk-win-app.exe)
cargo build --release -p mirotalk-win-app
```

*(Optional)* To build an NSIS/MSI Windows installer via Tauri CLI:

```powershell
cargo install tauri-cli --version "^2"
cd clients\windows\app
cargo tauri build
```

## Low-Latency Audio Tips for Music Lessons

- **Use wired headphones** on Windows: raw music mode disables browser echo cancellation and noise suppression so singing and instruments are never clipped or gated.
- **Enable WASAPI Exclusive Mode** (enabled by default in Settings). If another app is holding the audio device or the driver does not support exclusive 48 kHz, the app automatically falls back to low-latency WASAPI Shared mode and displays the active mode (`WASAPI Exclusive` vs `WASAPI Shared`) in the top HUD.
- **Check Windows Sound Settings** if Exclusive Mode falls back: *Sound Settings → More sound settings → Device Properties → Advanced* → enable *"Allow applications to take exclusive control of this device"*.
- **Target Jitter Buffer:** Start at **10 ms** on Ethernet or strong Wi-Fi. Raise to **20–30 ms** in Settings only if you hear clicks/dropouts on unstable student Wi-Fi.

## Built-in YouTube / YouTube Music Player

Click the **Music note** button in the call toolbar and **search for a song by name** or paste any `youtube.com` / `music.youtube.com` link (recorded tracks up to 30 minutes).

- **Fast official search (optional):** Set `YOUTUBE_API_KEY` on your MiroTalk server (`.env`) to serve instant searches from `GET /api/v1/youtube/search?q=...` (keeps the API key on the server, 10-minute cache). If unset or quota-limited, the client automatically falls back to local `yt-dlp` search.
- **Sign in ahead of your lesson (recommended):** Open **Audio & Video Setup** (from the Lobby) or **Settings** (in a call) → **YouTube Backing Tracks** → **Sign in to YouTube**, sign in once, and close the popup. Cookies are saved locally to `%APPDATA%\MiroTalkMusic\cookies.txt` so you avoid mid-lesson bot checks.
- **Automatic recovery on bot checks:** If YouTube still asks to confirm you're not a bot when loading a track, click **Sign in to YouTube** in the Music Bar, sign in, and close the window — the track retries automatically.

- **Keeps WASAPI Exclusive Mode active:** Audio is decoded in Rust to 48 kHz stereo PCM and mixed directly into both your local headphone output (`0 ms` local delay) and the outgoing WebRTC audio sent to the student — even when your microphone is muted.
- **Zero student setup or ads:** Students listen directly inside their regular browser call with no logins, subscriptions, or YouTube embeds.
- **One-time automatic setup:** On first play, the client automatically downloads standalone `yt-dlp.exe` and `deno.exe` (into `%APPDATA%\MiroTalkMusic\bin\`) and caches decoded tracks under `%APPDATA%\MiroTalkMusic\cache\` (up to 500 MB, oldest evicted automatically).
