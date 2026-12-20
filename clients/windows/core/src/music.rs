//! Built-in YouTube / YouTube Music backing-track engine and real-time 48 kHz dual-head mixer.
//!
//! Decodes tracks to 48 kHz interleaved stereo PCM (`i16`) and mixes them in real time into both:
//! - The instructor's local WASAPI Exclusive (or RAW Shared) playback buffer (`0 ms` delay — Option 1), and
//! - The outgoing WebRTC Opus capture stream sent to the student (even when the mic is muted).

use crate::audio::{MusicOpusDecoder, OPUS_SAMPLE_RATE, SincResampler};
use anyhow::{Context, Result, anyhow};
use futures_util::StreamExt;
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::fmt;
use std::fs::{self, File};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};
use symphonia::core::audio::SampleBuffer;
use symphonia::core::codecs::{CODEC_TYPE_NULL, CODEC_TYPE_OPUS, DecoderOptions};
use symphonia::core::errors::Error as SymphoniaError;
use symphonia::core::formats::FormatOptions;
use symphonia::core::io::MediaSourceStream;
use symphonia::core::meta::MetadataOptions;
use symphonia::core::probe::Hint;
use tokio::io::AsyncWriteExt;
use tokio::sync::Mutex as AsyncMutex;
use tracing::{debug, info, warn};
use url::Url;

const MAX_TRACK_SECONDS: usize = 30 * 60;
const MAX_TRACK_FRAMES: usize = MAX_TRACK_SECONDS * OPUS_SAMPLE_RATE as usize;
const FADE_IN_FRAMES: usize = 240; // 5 ms ramp @ 48 kHz to prevent clicks
const CAPTURE_DRIFT_GUARD_FRAMES: usize = 1920; // 40 ms @ 48 kHz
const MAX_CACHE_BYTES: u64 = 500 * 1024 * 1024; // 500 MB
const AUDIO_EXTENSIONS: &[&str] = &["webm", "m4a", "opus", "ogg", "mp4", "mp3", "wav", "flac"];

const YTDLP_URL: &str = "https://github.com/yt-dlp/yt-dlp/releases/latest/download/yt-dlp.exe";
const DENO_ZIP_URL: &str =
    "https://github.com/denoland/deno/releases/latest/download/deno-x86_64-pc-windows-msvc.zip";

#[cfg(target_os = "windows")]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

static TOOL_BOOTSTRAP_LOCK: AsyncMutex<()> = AsyncMutex::const_new(());

fn is_valid_video_id(id: &str) -> bool {
    id.len() == 11
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

/// Validate a YouTube or YouTube Music URL and extract its 11-character video ID.
pub fn extract_youtube_video_id(input: &str) -> Result<String> {
    let invalid = || anyhow!("Please paste a valid YouTube or YouTube Music link.");
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return Err(invalid());
    }

    let lower = trimmed.to_ascii_lowercase();
    let candidate = if lower.starts_with("http://") || lower.starts_with("https://") {
        trimmed.to_string()
    } else if lower.starts_with("youtube.com")
        || lower.starts_with("music.youtube.com")
        || lower.starts_with("youtu.be")
        || lower.starts_with("www.")
        || lower.starts_with("m.youtube.com")
    {
        format!("https://{trimmed}")
    } else {
        return Err(invalid());
    };

    let parsed = Url::parse(&candidate).map_err(|_| invalid())?;
    let host = parsed.host_str().ok_or_else(invalid)?.to_ascii_lowercase();

    if host == "youtu.be" {
        let id = parsed.path_segments().and_then(|mut s| s.next()).unwrap_or("");
        return if is_valid_video_id(id) {
            Ok(id.to_string())
        } else {
            Err(invalid())
        };
    }

    let is_yt_host = matches!(
        host.as_str(),
        "youtube.com" | "www.youtube.com" | "m.youtube.com" | "music.youtube.com"
    );
    if !is_yt_host {
        return Err(invalid());
    }

    let path = parsed.path();
    if path == "/watch" || path == "/watch/" {
        for (k, v) in parsed.query_pairs() {
            if k == "v" && is_valid_video_id(&v) {
                return Ok(v.into_owned());
            }
        }
        return Err(invalid());
    }

    let segments: Vec<&str> = parsed.path_segments().map(|s| s.collect()).unwrap_or_default();
    if segments.len() >= 2 && matches!(segments[0], "shorts" | "embed" | "live") {
        let id = segments[1];
        if is_valid_video_id(id) {
            return Ok(id.to_string());
        }
    }

    Err(invalid())
}

/// Transparent soft clipper: passes `|x| <= 0.85` untouched and gently compresses peaks toward `0.99`.
#[inline]
pub fn soft_clip(x: f32) -> f32 {
    let a = x.abs();
    if a <= 0.85 {
        x
    } else {
        x.signum() * (0.85 + 0.14 * ((a - 0.85) / 0.14).tanh())
    }
}

#[inline]
fn f32_to_i16(s: f32) -> i16 {
    (s.clamp(-1.0, 1.0) * 32767.0).round() as i16
}

#[inline]
fn i16_to_f32(s: i16) -> f32 {
    s as f32 / 32768.0
}

pub struct DecodedTrack {
    pub id: String,
    pub title: String,
    pub artist: Option<String>,
    /// Interleaved 48 kHz stereo PCM (`[L, R, L, R, ...]`), length = `total_frames * 2`.
    pub pcm_48k_stereo: Vec<i16>,
    pub total_frames: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct MusicSearchResult {
    pub id: String,
    pub title: String,
    pub artist: Option<String>,
    pub duration_secs: Option<f64>,
    pub url: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct MusicSnapshot {
    /// `"idle" | "loading" | "playing" | "paused" | "error"`
    pub status: String,
    pub status_message: Option<String>,
    pub title: Option<String>,
    pub artist: Option<String>,
    pub position_secs: f64,
    pub duration_secs: f64,
    pub volume: f32,
    pub needs_auth: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct YoutubeAuthStatus {
    pub has_cookies: bool,
    pub signed_in: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct NetscapeCookie {
    pub domain: String,
    pub path: String,
    pub secure: bool,
    pub expires: u64,
    pub name: String,
    pub value: String,
}

#[derive(Debug, Clone)]
pub enum MusicLoadError {
    AuthRequired(String),
    Other(String),
}

impl fmt::Display for MusicLoadError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::AuthRequired(msg) | Self::Other(msg) => f.write_str(msg),
        }
    }
}

impl std::error::Error for MusicLoadError {}

#[derive(Debug, Clone)]
enum MusicStatus {
    Idle,
    Loading(String),
    Playing,
    Paused,
    Error(String),
    AuthRequired(String),
}

struct MusicInner {
    track: Option<Arc<DecodedTrack>>,
    status: MusicStatus,
    playback_pos: usize,
    capture_pos: usize,
    volume: f32,
    playback_fade: usize,
    capture_fade: usize,
}

/// Real-time thread-safe backing-track mixer with independent playback and capture read cursors.
pub struct MusicMixer {
    inner: Mutex<MusicInner>,
}

impl MusicMixer {
    pub fn new(initial_volume: f32) -> Self {
        let vol = if initial_volume.is_finite() {
            initial_volume.clamp(0.0, 1.0)
        } else {
            0.5
        };
        Self {
            inner: Mutex::new(MusicInner {
                track: None,
                status: MusicStatus::Idle,
                playback_pos: 0,
                capture_pos: 0,
                volume: vol,
                playback_fade: 0,
                capture_fade: 0,
            }),
        }
    }

    pub fn set_loading(&self, msg: impl Into<String>) {
        if let Ok(mut g) = self.inner.lock() {
            g.status = MusicStatus::Loading(msg.into());
        }
    }

    pub fn set_error(&self, msg: impl Into<String>) {
        if let Ok(mut g) = self.inner.lock() {
            g.status = MusicStatus::Error(msg.into());
        }
    }

    pub fn set_auth_required(&self, msg: impl Into<String>) {
        if let Ok(mut g) = self.inner.lock() {
            g.status = MusicStatus::AuthRequired(msg.into());
        }
    }

    pub fn load_track_and_play(&self, track: DecodedTrack) {
        if let Ok(mut g) = self.inner.lock() {
            g.track = Some(Arc::new(track));
            g.playback_pos = 0;
            g.capture_pos = 0;
            g.playback_fade = FADE_IN_FRAMES;
            g.capture_fade = FADE_IN_FRAMES;
            g.status = MusicStatus::Playing;
        }
    }

    pub fn set_playing(&self, playing: bool) {
        if let Ok(mut g) = self.inner.lock() {
            let Some(ref track) = g.track else {
                return;
            };
            if playing {
                if g.playback_pos >= track.total_frames {
                    g.playback_pos = 0;
                }
                g.capture_pos = g.playback_pos;
                g.playback_fade = FADE_IN_FRAMES;
                g.capture_fade = FADE_IN_FRAMES;
                g.status = MusicStatus::Playing;
            } else {
                g.capture_pos = g.playback_pos;
                g.status = MusicStatus::Paused;
            }
        }
    }

    pub fn seek_secs(&self, secs: f64) {
        if let Ok(mut g) = self.inner.lock() {
            let Some(ref track) = g.track else {
                return;
            };
            let clamped = if secs.is_finite() { secs.max(0.0) } else { 0.0 };
            let target = ((clamped * OPUS_SAMPLE_RATE as f64).round() as usize)
                .min(track.total_frames);
            g.playback_pos = target;
            g.capture_pos = target;
            g.playback_fade = FADE_IN_FRAMES;
            g.capture_fade = FADE_IN_FRAMES;
        }
    }

    pub fn set_volume(&self, vol: f32) {
        if let Ok(mut g) = self.inner.lock() {
            let v = if vol.is_finite() { vol } else { 0.5 };
            g.volume = v.clamp(0.0, 1.0);
        }
    }

    pub fn stop(&self) {
        if let Ok(mut g) = self.inner.lock() {
            g.track = None;
            g.status = MusicStatus::Idle;
            g.playback_pos = 0;
            g.capture_pos = 0;
            g.playback_fade = 0;
            g.capture_fade = 0;
        }
    }

    /// Re-align capture cursor to playback cursor after an audio device hot-swap.
    pub fn sync_capture_to_playback(&self) {
        if let Ok(mut g) = self.inner.lock() {
            g.capture_pos = g.playback_pos;
            g.capture_fade = FADE_IN_FRAMES;
        }
    }

    pub fn is_playing(&self) -> bool {
        self.inner
            .lock()
            .map(|g| matches!(g.status, MusicStatus::Playing) && g.track.is_some())
            .unwrap_or(false)
    }

    pub fn snapshot(&self) -> MusicSnapshot {
        let Ok(g) = self.inner.lock() else {
            return MusicSnapshot {
                status: "idle".into(),
                status_message: None,
                title: None,
                artist: None,
                position_secs: 0.0,
                duration_secs: 0.0,
                volume: 0.5,
                needs_auth: false,
            };
        };

        let (status, status_message, needs_auth) = match &g.status {
            MusicStatus::Idle => ("idle".to_string(), None, false),
            MusicStatus::Loading(m) => ("loading".to_string(), Some(m.clone()), false),
            MusicStatus::Playing => ("playing".to_string(), None, false),
            MusicStatus::Paused => ("paused".to_string(), None, false),
            MusicStatus::Error(m) => ("error".to_string(), Some(m.clone()), false),
            MusicStatus::AuthRequired(m) => ("error".to_string(), Some(m.clone()), true),
        };

        let (title, artist, duration_secs, position_secs) = match &g.track {
            Some(track) => {
                let rate = OPUS_SAMPLE_RATE as f64;
                let pos = g.playback_pos.min(track.total_frames) as f64 / rate;
                let dur = track.total_frames as f64 / rate;
                (Some(track.title.clone()), track.artist.clone(), dur, pos)
            }
            None => (None, None, 0.0, 0.0),
        };

        MusicSnapshot {
            status,
            status_message,
            title,
            artist,
            position_secs,
            duration_secs,
            volume: g.volume,
            needs_auth,
        }
    }

    /// Mix backing track into a 48 kHz interleaved stereo playback buffer, applying `voice_gain`
    /// to the incoming student voice first, then soft-clipping the combined sum.
    /// Supports arbitrary frame counts (e.g. 480 for 10 ms or 960 for 20 ms packets).
    pub fn mix_into_playback_stereo(&self, stereo_48k: &mut [f32], voice_gain: f32) {
        let frames = stereo_48k.len() / 2;
        if frames == 0 {
            return;
        }

        let job = self.inner.lock().ok().and_then(|mut g| {
            if !matches!(g.status, MusicStatus::Playing) {
                return None;
            }
            let track = g.track.as_ref()?.clone();
            let start = g.playback_pos.min(track.total_frames);
            let avail = track.total_frames.saturating_sub(start).min(frames);
            let vol = g.volume;
            let fade_rem = g.playback_fade;
            let next_pos = start + avail;
            g.playback_pos = next_pos;
            g.playback_fade = fade_rem.saturating_sub(avail);
            if next_pos >= track.total_frames {
                g.status = MusicStatus::Paused;
                g.playback_pos = track.total_frames;
                g.capture_pos = track.total_frames;
                g.playback_fade = 0;
                g.capture_fade = 0;
            }
            Some((track, start, avail, vol, fade_rem))
        });

        for s in stereo_48k.iter_mut() {
            *s *= voice_gain;
        }

        if let Some((track, start, avail, vol, fade_rem)) = job {
            for i in 0..avail {
                let fade = if fade_rem > i {
                    let done = FADE_IN_FRAMES.saturating_sub(fade_rem - i) + 1;
                    (done as f32 / FADE_IN_FRAMES as f32).min(1.0)
                } else {
                    1.0
                };
                let gain = vol * fade;
                let src = (start + i) * 2;
                let dst = i * 2;
                stereo_48k[dst] += i16_to_f32(track.pcm_48k_stereo[src]) * gain;
                stereo_48k[dst + 1] += i16_to_f32(track.pcm_48k_stereo[src + 1]) * gain;
            }
        }

        for s in stereo_48k.iter_mut() {
            *s = soft_clip(*s);
        }
    }

    /// Mix backing track into a 48 kHz mono or stereo capture buffer before Opus encoding.
    /// Keeps an independent read cursor guarded within 40 ms of `playback_pos`.
    pub fn mix_into_capture(&self, capture_48k: &mut [f32], channels: usize) {
        if channels == 0 || capture_48k.is_empty() {
            return;
        }
        let frames = capture_48k.len() / channels;
        if frames == 0 {
            return;
        }

        let job = self.inner.lock().ok().and_then(|mut g| {
            if !matches!(g.status, MusicStatus::Playing) {
                return None;
            }
            let track = g.track.as_ref()?.clone();
            if g.capture_pos.abs_diff(g.playback_pos) > CAPTURE_DRIFT_GUARD_FRAMES {
                g.capture_pos = g.playback_pos;
                g.capture_fade = FADE_IN_FRAMES;
            }
            let start = g.capture_pos.min(track.total_frames);
            let avail = track.total_frames.saturating_sub(start).min(frames);
            let vol = g.volume;
            let fade_rem = g.capture_fade;
            g.capture_pos = start + avail;
            g.capture_fade = fade_rem.saturating_sub(avail);
            Some((track, start, avail, vol, fade_rem))
        });

        let Some((track, start, avail, vol, fade_rem)) = job else {
            return;
        };

        for i in 0..avail {
            let fade = if fade_rem > i {
                let done = FADE_IN_FRAMES.saturating_sub(fade_rem - i) + 1;
                (done as f32 / FADE_IN_FRAMES as f32).min(1.0)
            } else {
                1.0
            };
            let gain = vol * fade;
            let src = (start + i) * 2;
            let l = i16_to_f32(track.pcm_48k_stereo[src]) * gain;
            let r = i16_to_f32(track.pcm_48k_stereo[src + 1]) * gain;
            if channels == 1 {
                capture_48k[i] = soft_clip(capture_48k[i] + (l + r) * 0.5);
            } else {
                let dst = i * channels;
                capture_48k[dst] = soft_clip(capture_48k[dst] + l);
                capture_48k[dst + 1] = soft_clip(capture_48k[dst + 1] + r);
            }
        }
    }
}

/// Decode any supported local audio container (WebM/Ogg Opus, M4A/AAC, MP3, WAV, FLAC, Vorbis)
/// into 48 kHz interleaved stereo `i16` PCM (capped at 30 minutes).
pub fn decode_audio_file_to_48k_stereo(path: &Path) -> Result<Vec<i16>> {
    let file = File::open(path).with_context(|| format!("Failed to open {}", path.display()))?;
    let mss = MediaSourceStream::new(Box::new(file), Default::default());

    let mut hint = Hint::new();
    if let Some(ext) = path.extension().and_then(|e| e.to_str()) {
        hint.with_extension(ext);
    }

    let probed = symphonia::default::get_probe()
        .format(
            &hint,
            mss,
            &FormatOptions::default(),
            &MetadataOptions::default(),
        )
        .map_err(|e| anyhow!("Unable to read audio format: {e}"))?;

    let mut format = probed.format;
    let track = format
        .tracks()
        .iter()
        .find(|t| t.codec_params.codec != CODEC_TYPE_NULL)
        .ok_or_else(|| anyhow!("No playable audio track found in file."))?;

    let track_id = track.id;
    let codec = track.codec_params.codec;
    let codec_params = track.codec_params.clone();
    let max_samples = MAX_TRACK_FRAMES * 2;
    let mut out: Vec<i16> = Vec::new();

    if codec == CODEC_TYPE_OPUS {
        let mut opus_dec = MusicOpusDecoder::new()?;
        let mut pre_skip_frames = codec_params.delay.unwrap_or(0) as usize;

        loop {
            let packet = match format.next_packet() {
                Ok(p) => p,
                Err(SymphoniaError::IoError(err))
                    if err.kind() == std::io::ErrorKind::UnexpectedEof =>
                {
                    break;
                }
                Err(SymphoniaError::ResetRequired) => break,
                Err(err) => {
                    debug!("Opus demux ended: {err}");
                    break;
                }
            };
            if packet.track_id() != track_id || packet.data.is_empty() {
                continue;
            }
            match opus_dec.decode_packet(Some(&packet.data)) {
                Ok(stereo_48k) => {
                    let frames = stereo_48k.len() / 2;
                    let skip = pre_skip_frames.min(frames);
                    pre_skip_frames -= skip;
                    for &s in &stereo_48k[skip * 2..] {
                        if out.len() >= max_samples {
                            break;
                        }
                        out.push(f32_to_i16(s));
                    }
                    if out.len() >= max_samples {
                        break;
                    }
                }
                Err(err) => {
                    debug!("Skipping corrupt Opus packet: {err}");
                }
            }
        }
    } else {
        let mut decoder = symphonia::default::get_codecs()
            .make(&codec_params, &DecoderOptions::default())
            .map_err(|e| anyhow!("Unsupported audio codec: {e}"))?;
        let mut resampler: Option<SincResampler> = None;

        loop {
            let packet = match format.next_packet() {
                Ok(p) => p,
                Err(SymphoniaError::IoError(err))
                    if err.kind() == std::io::ErrorKind::UnexpectedEof =>
                {
                    break;
                }
                Err(SymphoniaError::ResetRequired) => {
                    decoder.reset();
                    continue;
                }
                Err(err) => {
                    debug!("Audio demux ended: {err}");
                    break;
                }
            };
            if packet.track_id() != track_id {
                continue;
            }
            match decoder.decode(&packet) {
                Ok(decoded) => {
                    let spec = *decoded.spec();
                    let ch = spec.channels.count().max(1);
                    let src_rate = spec.rate;
                    let duration = decoded.capacity() as u64;
                    let mut sample_buf = SampleBuffer::<f32>::new(duration, spec);
                    sample_buf.copy_interleaved_ref(decoded);
                    let interleaved = sample_buf.samples();
                    let frames = interleaved.len() / ch;
                    if frames == 0 {
                        continue;
                    }

                    let mut stereo = Vec::with_capacity(frames * 2);
                    match ch {
                        1 => {
                            for &m in interleaved {
                                stereo.push(m);
                                stereo.push(m);
                            }
                        }
                        2 => stereo.extend_from_slice(interleaved),
                        n => {
                            for f in interleaved.chunks_exact(n) {
                                stereo.push(f[0]);
                                stereo.push(f[1]);
                            }
                        }
                    }

                    let rs = resampler
                        .get_or_insert_with(|| SincResampler::new(src_rate, OPUS_SAMPLE_RATE, 2));
                    let pcm_48k = rs.process(&stereo);
                    for s in pcm_48k {
                        if out.len() >= max_samples {
                            break;
                        }
                        out.push(f32_to_i16(s));
                    }
                    if out.len() >= max_samples {
                        break;
                    }
                }
                Err(SymphoniaError::IoError(_)) => break,
                Err(SymphoniaError::DecodeError(err)) => {
                    debug!("Skipping corrupt audio packet: {err}");
                }
                Err(err) => {
                    warn!("Unexpected decode error: {err}");
                    break;
                }
            }
        }
    }

    if out.is_empty() {
        return Err(anyhow!("Decoded audio track is empty."));
    }
    let aligned_len = (out.len() / 2) * 2;
    out.truncate(aligned_len);
    Ok(out)
}

fn storage_root() -> PathBuf {
    dirs::config_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join("MiroTalkMusic")
}

/// Location of the Netscape `cookies.txt` file exported from the built-in YouTube sign-in window.
pub fn cookies_txt_path() -> PathBuf {
    storage_root().join("cookies.txt")
}

const YOUTUBE_AUTH_COOKIE_NAMES: &[&str] = &[
    "LOGIN_INFO",
    "SID",
    "SAPISID",
    "__Secure-1PSID",
    "__Secure-3PSID",
    "__Secure-1PAPISID",
    "__Secure-3PAPISID",
];

pub fn parse_youtube_auth_status(cookies_txt: &str) -> YoutubeAuthStatus {
    let mut has_cookies = false;
    let mut signed_in = false;
    for line in cookies_txt.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        has_cookies = true;
        if let Some(name) = trimmed.split('\t').nth(5)
            && YOUTUBE_AUTH_COOKIE_NAMES.contains(&name)
        {
            signed_in = true;
        }
    }
    YoutubeAuthStatus {
        has_cookies,
        signed_in,
    }
}

pub fn youtube_auth_status() -> YoutubeAuthStatus {
    let Ok(raw) = fs::read_to_string(cookies_txt_path()) else {
        return YoutubeAuthStatus {
            has_cookies: false,
            signed_in: false,
        };
    };
    parse_youtube_auth_status(&raw)
}

pub fn has_saved_cookies() -> bool {
    youtube_auth_status().has_cookies
}

pub fn clear_youtube_cookies() -> Result<()> {
    let path = cookies_txt_path();
    if path.exists() {
        fs::remove_file(&path).context("Failed to remove cookies.txt")?;
    }
    Ok(())
}

const COOKIE_ROOT_DOMAINS: &[&str] = &["youtube.com", "google.com", "googlevideo.com", "ytimg.com"];

pub fn is_youtube_cookie_domain(domain: &str) -> bool {
    let bare = domain.trim().trim_start_matches('.').to_ascii_lowercase();
    COOKIE_ROOT_DOMAINS
        .iter()
        .any(|root| bare == *root || bare.ends_with(&format!(".{root}")))
}

fn sanitize_cookie_field(s: &str) -> String {
    s.chars()
        .filter(|c| *c != '\r' && *c != '\n' && *c != '\t')
        .collect()
}

/// Format cookies into Netscape `cookies.txt` format for `yt-dlp --cookies`.
/// Filters strictly to YouTube/Google domains, normalizes root domains to include subdomains,
/// and deduplicates by `(domain, path, name)`.
pub fn format_netscape_cookies(cookies: &[NetscapeCookie]) -> String {
    let mut out = String::from("# Netscape HTTP Cookie File\n");
    let mut seen: HashSet<(String, String, String)> = HashSet::new();

    for c in cookies {
        if !is_youtube_cookie_domain(&c.domain) {
            continue;
        }
        let raw_dom = sanitize_cookie_field(&c.domain)
            .trim()
            .to_ascii_lowercase();
        let bare = raw_dom.trim_start_matches('.');
        if bare.is_empty() {
            continue;
        }

        let is_root_or_dotted =
            raw_dom.starts_with('.') || COOKIE_ROOT_DOMAINS.iter().any(|r| bare == *r);
        let domain_col = if is_root_or_dotted {
            format!(".{bare}")
        } else {
            bare.to_string()
        };
        let include_subdomains = if is_root_or_dotted { "TRUE" } else { "FALSE" };

        let path_clean = {
            let p = sanitize_cookie_field(&c.path);
            if p.is_empty() { "/".to_string() } else { p }
        };
        let name_clean = sanitize_cookie_field(&c.name);
        if name_clean.is_empty() {
            continue;
        }
        let value_clean = sanitize_cookie_field(&c.value);

        if !seen.insert((domain_col.clone(), path_clean.clone(), name_clean.clone())) {
            continue;
        }

        let secure_col = if c.secure { "TRUE" } else { "FALSE" };
        out.push_str(&format!(
            "{domain_col}\t{include_subdomains}\t{path_clean}\t{secure_col}\t{}\t{name_clean}\t{value_clean}\n",
            c.expires
        ));
    }

    out
}

/// Write exported YouTube/Google cookies atomically to `cookies.txt` and return the saved count.
pub fn save_cookies_txt(cookies: &[NetscapeCookie]) -> Result<usize> {
    let content = format_netscape_cookies(cookies);
    let count = content
        .lines()
        .filter(|l| !l.trim().is_empty() && !l.starts_with('#'))
        .count();

    let dest = cookies_txt_path();
    if count == 0 {
        return Ok(0);
    }
    if let Some(parent) = dest.parent() {
        fs::create_dir_all(parent).context("Failed to create MiroTalkMusic directory")?;
    }
    let tmp = dest.with_extension("txt.tmp");
    fs::write(&tmp, content.as_bytes()).context("Failed to write temporary cookies file")?;
    fs::rename(&tmp, &dest).context("Failed to install cookies.txt")?;
    info!("Saved {count} YouTube/Google cookie(s) to {}", dest.display());
    Ok(count)
}

/// Detect whether `yt-dlp` stderr indicates a YouTube bot verification or sign-in requirement.
pub fn is_ytdlp_bot_or_auth_error(stderr: &str) -> bool {
    let lower = stderr.to_ascii_lowercase();
    const PATTERNS: &[&str] = &[
        "sign in to confirm",
        "not a bot",
        "use --cookies",
        "cookies-from-browser",
        "http error 403",
        "403: forbidden",
        "confirm your age",
        "age-restricted",
        "login_required",
        "please sign in",
    ];
    PATTERNS.iter().any(|p| lower.contains(p))
}

fn find_in_path(exe_name: &str) -> Option<PathBuf> {
    let path_var = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path_var) {
        let candidate = dir.join(exe_name);
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}

async fn download_to_file(url: &str, dest_tmp: &Path) -> Result<()> {
    let client = reqwest::Client::builder()
        .user_agent("MiroTalkMusic/0.1")
        .build()
        .context("Failed to initialize HTTPS client")?;

    let resp = client
        .get(url)
        .send()
        .await
        .with_context(|| format!("Download request failed for {url}"))?
        .error_for_status()
        .with_context(|| format!("Download returned an error for {url}"))?;

    let mut file = tokio::fs::File::create(dest_tmp)
        .await
        .with_context(|| format!("Failed to create {}", dest_tmp.display()))?;
    let mut stream = resp.bytes_stream();
    while let Some(chunk) = stream.next().await {
        let bytes = chunk.context("Network error while downloading YouTube helper")?;
        file.write_all(&bytes)
            .await
            .context("Disk write error while downloading YouTube helper")?;
    }
    file.flush().await?;
    Ok(())
}

fn extract_deno_exe_from_zip(zip_path: &Path, dest_tmp: &Path) -> Result<()> {
    let file = File::open(zip_path).context("Failed to open deno archive")?;
    let mut archive = zip::ZipArchive::new(file).context("Invalid deno zip archive")?;

    for i in 0..archive.len() {
        let mut entry = archive.by_index(i).context("Failed to read zip entry")?;
        let name = entry.name().to_string();
        if name == "deno.exe" || name.ends_with("/deno.exe") {
            let mut out = File::create(dest_tmp).context("Failed to create deno.exe temp file")?;
            std::io::copy(&mut entry, &mut out).context("Failed to unpack deno.exe")?;
            out.flush()?;
            return Ok(());
        }
    }
    Err(anyhow!("deno.exe not found inside downloaded archive"))
}

async fn ensure_yt_tools(
    bin_dir: &Path,
    on_status: &Arc<dyn Fn(String) + Send + Sync>,
) -> Result<(PathBuf, Option<PathBuf>)> {
    let _guard = TOOL_BOOTSTRAP_LOCK.lock().await;
    tokio::fs::create_dir_all(bin_dir)
        .await
        .context("Failed to create MiroTalkMusic/bin directory")?;

    let ytdlp_exe = if cfg!(target_os = "windows") {
        "yt-dlp.exe"
    } else {
        "yt-dlp"
    };
    let deno_exe = if cfg!(target_os = "windows") {
        "deno.exe"
    } else {
        "deno"
    };

    let ytdlp_local = bin_dir.join(ytdlp_exe);
    let ytdlp_path = if ytdlp_local.is_file() {
        ytdlp_local
    } else if let Some(found) = find_in_path(ytdlp_exe) {
        found
    } else {
        #[cfg(not(target_os = "windows"))]
        {
            return Err(anyhow!("yt-dlp not found in PATH."));
        }
        #[cfg(target_os = "windows")]
        {
            on_status("Setting up YouTube player (one-time download)...".into());
            let tmp = bin_dir.join("yt-dlp.exe.tmp");
            let res = download_to_file(YTDLP_URL, &tmp).await;
            if let Err(err) = res {
                let _ = tokio::fs::remove_file(&tmp).await;
                return Err(err.context("Could not download YouTube player (yt-dlp)."));
            }
            tokio::fs::rename(&tmp, &ytdlp_local)
                .await
                .context("Failed to install yt-dlp.exe")?;
            info!("Installed yt-dlp.exe to {}", ytdlp_local.display());
            ytdlp_local
        }
    };

    let deno_local = bin_dir.join(deno_exe);
    let deno_path = if deno_local.is_file() {
        Some(deno_local)
    } else if let Some(found) = find_in_path(deno_exe) {
        Some(found)
    } else {
        #[cfg(not(target_os = "windows"))]
        {
            None
        }
        #[cfg(target_os = "windows")]
        {
            on_status("Downloading YouTube helper (one-time setup)...".into());
            let zip_tmp = bin_dir.join("deno-download.zip.tmp");
            let exe_tmp = bin_dir.join("deno.exe.tmp");
            let dl_res = download_to_file(DENO_ZIP_URL, &zip_tmp).await;
            if let Err(err) = dl_res {
                let _ = tokio::fs::remove_file(&zip_tmp).await;
                warn!("Optional deno download failed (continuing without deno): {err}");
                None
            } else {
                let zip_clone = zip_tmp.clone();
                let exe_clone = exe_tmp.clone();
                let unpack = tokio::task::spawn_blocking(move || {
                    extract_deno_exe_from_zip(&zip_clone, &exe_clone)
                })
                .await
                .map_err(|e| anyhow!("deno unpack join error: {e}"));
                let _ = tokio::fs::remove_file(&zip_tmp).await;
                match unpack {
                    Ok(Ok(())) => {
                        if tokio::fs::rename(&exe_tmp, &deno_local).await.is_ok() {
                            info!("Installed deno.exe to {}", deno_local.display());
                            Some(deno_local)
                        } else {
                            let _ = tokio::fs::remove_file(&exe_tmp).await;
                            None
                        }
                    }
                    Ok(Err(err)) => {
                        let _ = tokio::fs::remove_file(&exe_tmp).await;
                        warn!("Failed to unpack deno.exe: {err}");
                        None
                    }
                    Err(err) => {
                        let _ = tokio::fs::remove_file(&exe_tmp).await;
                        warn!("{err}");
                        None
                    }
                }
            }
        }
    };

    Ok((ytdlp_path, deno_path))
}

fn find_cached_audio_file(cache_dir: &Path, video_id: &str, preferred_ext: Option<&str>) -> Option<PathBuf> {
    if let Some(ext) = preferred_ext {
        let p = cache_dir.join(format!("{video_id}.{ext}"));
        if p.is_file() {
            return Some(p);
        }
    }
    for ext in AUDIO_EXTENSIONS {
        let p = cache_dir.join(format!("{video_id}.{ext}"));
        if p.is_file() {
            return Some(p);
        }
    }
    None
}

fn read_info_json(path: &Path, video_id: &str) -> (String, Option<String>, Option<String>) {
    let Ok(raw) = fs::read_to_string(path) else {
        return (video_id.to_string(), None, None);
    };
    let Ok(val) = serde_json::from_str::<serde_json::Value>(&raw) else {
        return (video_id.to_string(), None, None);
    };

    let non_empty = |key: &str| -> Option<String> {
        val.get(key)
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToString::to_string)
    };

    let title = non_empty("title").unwrap_or_else(|| video_id.to_string());
    let artist = non_empty("artist")
        .or_else(|| non_empty("track"))
        .or_else(|| non_empty("uploader"))
        .or_else(|| non_empty("channel"));
    let ext = non_empty("ext");
    (title, artist, ext)
}

fn prune_cache_if_needed(cache_dir: &Path) {
    let Ok(read_dir) = fs::read_dir(cache_dir) else {
        return;
    };
    let mut files: Vec<(PathBuf, u64, SystemTime)> = Vec::new();
    let mut total: u64 = 0;

    for entry in read_dir.flatten() {
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        let Ok(meta) = entry.metadata() else {
            continue;
        };
        let len = meta.len();
        let mtime = meta.modified().unwrap_or(SystemTime::UNIX_EPOCH);
        total = total.saturating_add(len);
        files.push((path, len, mtime));
    }

    if total <= MAX_CACHE_BYTES {
        return;
    }

    files.sort_by_key(|(_, _, mtime)| *mtime);
    for (path, len, _) in files {
        if total <= MAX_CACHE_BYTES {
            break;
        }
        if fs::remove_file(&path).is_ok() {
            total = total.saturating_sub(len);
        }
    }
}

fn friendly_ytdlp_error(stderr: &str) -> String {
    let lower = stderr.to_ascii_lowercase();
    if lower.contains("private video") {
        return "This YouTube video is private and cannot be played.".into();
    }
    if lower.contains("video unavailable") || lower.contains("has been removed") {
        return "This YouTube video is unavailable.".into();
    }
    if lower.contains("live") || lower.contains("did not pass filter") {
        return "Only recorded tracks up to 30 minutes are supported (no live streams).".into();
    }
    if lower.contains("sign in to confirm") || lower.contains("age-restricted") {
        return "YouTube requires sign-in for this video; try another upload.".into();
    }
    if lower.contains("copyright") || lower.contains("blocked it") {
        return "This track is blocked on YouTube in your region.".into();
    }
    let last_line = stderr
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .last()
        .unwrap_or("Unknown error");
    format!("Could not load track from YouTube: {last_line}")
}

/// Parse newline-delimited JSON output from `yt-dlp --flat-playlist --dump-json`.
/// Filters out live streams, tracks without positive duration, tracks > 30 min, and duplicates.
pub fn parse_ytdlp_search_output(stdout: &str) -> Vec<MusicSearchResult> {
    let mut results = Vec::new();
    let mut seen = std::collections::HashSet::new();

    for line in stdout.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Ok(val) = serde_json::from_str::<serde_json::Value>(trimmed) else {
            continue;
        };

        let Some(id) = val.get("id").and_then(|v| v.as_str()).map(str::trim) else {
            continue;
        };
        if !is_valid_video_id(id) || !seen.insert(id.to_string()) {
            continue;
        }

        let Some(title) = val
            .get("title")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            continue;
        };

        let is_live = val.get("is_live").and_then(|v| v.as_bool()).unwrap_or(false)
            || val.get("live_status").and_then(|v| v.as_str()) == Some("is_live");
        if is_live {
            continue;
        }

        let Some(duration_secs) = val.get("duration").and_then(|v| v.as_f64()) else {
            continue;
        };
        if !duration_secs.is_finite()
            || duration_secs <= 0.0
            || duration_secs > MAX_TRACK_SECONDS as f64
        {
            continue;
        }

        let artist = val
            .get("channel")
            .and_then(|v| v.as_str())
            .or_else(|| val.get("uploader").and_then(|v| v.as_str()))
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToString::to_string);

        results.push(MusicSearchResult {
            id: id.to_string(),
            title: title.to_string(),
            artist,
            duration_secs: Some(duration_secs),
            url: format!("https://www.youtube.com/watch?v={id}"),
        });
    }

    results
}

#[derive(Deserialize)]
struct ServerSearchResponse {
    results: Vec<MusicSearchResult>,
}

/// Query the MiroTalk server's official YouTube Data API v3 proxy (`GET /api/v1/youtube/search`).
pub async fn search_youtube_via_server(
    server_url: &str,
    query: &str,
) -> Result<Vec<MusicSearchResult>> {
    let trimmed = query.trim();
    if trimmed.is_empty() {
        return Ok(Vec::new());
    }

    let base = server_url.trim().trim_end_matches('/');
    let mut endpoint = Url::parse(&format!("{base}/api/v1/youtube/search"))
        .context("Invalid server URL for YouTube search")?;
    endpoint.query_pairs_mut().append_pair("q", trimmed);

    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(6))
        .user_agent("MiroTalkMusic/0.1")
        .build()
        .context("Failed to initialize HTTPS client for YouTube search")?;

    let resp = client
        .get(endpoint)
        .send()
        .await
        .context("Server YouTube search request failed")?;

    if !resp.status().is_success() {
        return Err(anyhow!(
            "Server YouTube search returned HTTP {}",
            resp.status()
        ));
    }

    let text = resp
        .text()
        .await
        .context("Failed to read server YouTube search response")?;
    let parsed: ServerSearchResponse = serde_json::from_str(&text)
        .context("Invalid JSON from server YouTube search endpoint")?;
    Ok(parsed.results)
}

/// Search YouTube via auto-bootstrapped `yt-dlp` without requiring any API key.
pub async fn search_youtube(
    query: &str,
    on_status: Arc<dyn Fn(String) + Send + Sync>,
) -> Result<Vec<MusicSearchResult>> {
    let trimmed = query.trim();
    if trimmed.is_empty() {
        return Ok(Vec::new());
    }

    let bin_dir = storage_root().join("bin");
    let (ytdlp_path, deno_path) = ensure_yt_tools(&bin_dir, &on_status).await?;

    let mut path_entries: Vec<PathBuf> = vec![bin_dir.clone()];
    if let Some(d) = deno_path.as_ref().and_then(|p| p.parent()) {
        if d != bin_dir {
            path_entries.push(d.to_path_buf());
        }
    }
    if let Some(existing_path) = std::env::var_os("PATH") {
        path_entries.extend(std::env::split_paths(&existing_path));
    }
    let joined_path = std::env::join_paths(path_entries).ok();

    let search_spec = format!("ytsearch8:{trimmed}");
    let cookies_file = cookies_txt_path();
    let mut cmd = tokio::process::Command::new(&ytdlp_path);
    if has_saved_cookies() {
        cmd.arg("--cookies").arg(&cookies_file);
    }
    cmd.args([
        "--flat-playlist",
        "--dump-json",
        "--no-warnings",
        "--skip-download",
        &search_spec,
    ]);
    if let Some(jp) = joined_path {
        cmd.env("PATH", jp);
    }
    #[cfg(target_os = "windows")]
    cmd.creation_flags(CREATE_NO_WINDOW);

    let output = cmd
        .output()
        .await
        .context("Failed to start YouTube search (yt-dlp)")?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(anyhow!("{}", friendly_ytdlp_error(&stderr)));
    }

    let stdout = String::from_utf8_lossy(&output.stdout);
    Ok(parse_ytdlp_search_output(&stdout))
}

/// Download (if not cached) and decode a YouTube / YouTube Music link to 48 kHz stereo PCM.
pub async fn fetch_and_decode_youtube(
    url: &str,
    on_status: Arc<dyn Fn(String) + Send + Sync>,
) -> std::result::Result<DecodedTrack, MusicLoadError> {
    let video_id =
        extract_youtube_video_id(url).map_err(|e| MusicLoadError::Other(e.to_string()))?;
    let root = storage_root();
    let bin_dir = root.join("bin");
    let cache_dir = root.join("cache");

    tokio::fs::create_dir_all(&cache_dir)
        .await
        .map_err(|e| MusicLoadError::Other(format!("Failed to create MiroTalkMusic/cache directory: {e}")))?;

    let cache_dir_prune = cache_dir.clone();
    let _ = tokio::task::spawn_blocking(move || prune_cache_if_needed(&cache_dir_prune)).await;

    let info_path = cache_dir.join(format!("{video_id}.info.json"));
    let cached_audio = if info_path.is_file() {
        let (_, _, ext) = read_info_json(&info_path, &video_id);
        find_cached_audio_file(&cache_dir, &video_id, ext.as_deref())
    } else {
        None
    };

    let audio_path = if let Some(existing) = cached_audio {
        info!("Using cached YouTube track {}", existing.display());
        existing
    } else {
        let (ytdlp_path, deno_path) = ensure_yt_tools(&bin_dir, &on_status)
            .await
            .map_err(|e| MusicLoadError::Other(e.to_string()))?;
        on_status("Loading track from YouTube...".into());

        let mut path_entries: Vec<PathBuf> = vec![bin_dir.clone()];
        if let Some(d) = deno_path.as_ref().and_then(|p| p.parent()) {
            if d != bin_dir {
                path_entries.push(d.to_path_buf());
            }
        }
        if let Some(existing_path) = std::env::var_os("PATH") {
            path_entries.extend(std::env::split_paths(&existing_path));
        }
        let joined_path = std::env::join_paths(path_entries).ok();

        let output_template = cache_dir
            .join("%(id)s.%(ext)s")
            .to_string_lossy()
            .into_owned();
        let watch_url = format!("https://www.youtube.com/watch?v={video_id}");

        let cookies_file = cookies_txt_path();
        let used_cookies = has_saved_cookies();

        let mut cmd = tokio::process::Command::new(&ytdlp_path);
        if used_cookies {
            cmd.arg("--cookies").arg(&cookies_file);
        }
        cmd.args([
            "--no-playlist",
            "--no-part",
            "--no-warnings",
            "--match-filter",
            "!is_live & duration <= 1800",
            "-f",
            "bestaudio[acodec=opus][ext=webm]/bestaudio[ext=m4a]/bestaudio[ext=webm]/bestaudio",
            "--write-info-json",
            "-o",
            &output_template,
            &watch_url,
        ]);
        if let Some(jp) = joined_path {
            cmd.env("PATH", jp);
        }
        #[cfg(target_os = "windows")]
        cmd.creation_flags(CREATE_NO_WINDOW);

        let output = cmd
            .output()
            .await
            .map_err(|e| MusicLoadError::Other(format!("Failed to start YouTube player (yt-dlp): {e}")))?;

        let (_, _, ext) = read_info_json(&info_path, &video_id);
        let downloaded = find_cached_audio_file(&cache_dir, &video_id, ext.as_deref());

        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            if is_ytdlp_bot_or_auth_error(&stderr) {
                let msg = if used_cookies {
                    "Your YouTube sign-in expired. Click 'Sign in to YouTube', sign in, then close the window."
                } else {
                    "YouTube asked to verify you're not a bot. Click 'Sign in to YouTube', sign in, then close the window."
                };
                return Err(MusicLoadError::AuthRequired(msg.to_string()));
            }
            return Err(MusicLoadError::Other(friendly_ytdlp_error(&stderr)));
        }

        downloaded.ok_or_else(|| {
            let stdout = String::from_utf8_lossy(&output.stdout);
            if stdout.contains("does not pass filter") {
                MusicLoadError::Other(
                    "Only recorded tracks up to 30 minutes are supported (no live streams)."
                        .to_string(),
                )
            } else {
                MusicLoadError::Other(
                    "Could not find downloaded audio file for this YouTube link.".to_string(),
                )
            }
        })?
    };

    let (title, artist, _) = read_info_json(&info_path, &video_id);
    on_status("Preparing audio...".into());

    let audio_path_decode = audio_path.clone();
    let pcm_48k_stereo = tokio::task::spawn_blocking(move || {
        decode_audio_file_to_48k_stereo(&audio_path_decode)
    })
    .await
    .map_err(|e| MusicLoadError::Other(format!("Audio decoding thread failed: {e}")))?
    .map_err(|e| MusicLoadError::Other(e.to_string()))?;

    let total_frames = pcm_48k_stereo.len() / 2;
    Ok(DecodedTrack {
        id: video_id,
        title,
        artist,
        pcm_48k_stereo,
        total_frames,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::f32::consts::PI;

    #[test]
    fn extracts_valid_youtube_and_ytmusic_ids_and_rejects_others() {
        let valid = [
            ("https://www.youtube.com/watch?v=dQw4w9WgXcQ", "dQw4w9WgXcQ"),
            (
                "https://music.youtube.com/watch?v=dQw4w9WgXcQ&list=RDAMVMdQw4w9WgXcQ",
                "dQw4w9WgXcQ",
            ),
            ("https://youtu.be/AbC_12-34xy?t=42", "AbC_12-34xy"),
            ("https://m.youtube.com/shorts/9bZkp7q19f0", "9bZkp7q19f0"),
            ("https://www.youtube.com/embed/9bZkp7q19f0?autoplay=1", "9bZkp7q19f0"),
            ("https://www.youtube.com/live/9bZkp7q19f0", "9bZkp7q19f0"),
            ("music.youtube.com/watch?v=dQw4w9WgXcQ", "dQw4w9WgXcQ"),
            ("youtu.be/dQw4w9WgXcQ", "dQw4w9WgXcQ"),
        ];
        for (url, expected) in valid {
            assert_eq!(
                extract_youtube_video_id(url).unwrap(),
                expected,
                "failed for {url}"
            );
        }

        let invalid = [
            "",
            "not a url",
            "https://open.spotify.com/track/4uLU6hMCjMI75M1A2tKUQC",
            "https://evil-youtube.com/watch?v=dQw4w9WgXcQ",
            "https://www.youtube.com/watch?v=short",
            "https://www.youtube.com/playlist?list=PL12345",
        ];
        for url in invalid {
            assert!(
                extract_youtube_video_id(url).is_err(),
                "expected error for {url}"
            );
        }
    }

    #[test]
    fn soft_clip_is_transparent_below_knee_and_bounded_above() {
        assert_eq!(soft_clip(0.0), 0.0);
        assert_eq!(soft_clip(0.5), 0.5);
        assert_eq!(soft_clip(-0.85), -0.85);
        let pos = soft_clip(3.0);
        let neg = soft_clip(-3.0);
        assert!(pos > 0.85 && pos < 1.0, "got {pos}");
        assert!(neg < -0.85 && neg > -1.0, "got {neg}");
    }

    #[test]
    fn mixer_aligns_playback_and_capture_at_0ms_and_handles_mute_and_20ms() {
        let total_frames = 2400; // 50 ms @ 48 kHz
        let mut pcm = Vec::with_capacity(total_frames * 2);
        for i in 0..total_frames {
            let l = f32_to_i16(((i as f32) / 100.0).sin() * 0.5);
            let r = f32_to_i16(((i as f32) / 100.0).cos() * 0.5);
            pcm.push(l);
            pcm.push(r);
        }

        let mixer = MusicMixer::new(1.0);
        mixer.load_track_and_play(DecodedTrack {
            id: "test".into(),
            title: "Test Track".into(),
            artist: Some("Artist".into()),
            pcm_48k_stereo: pcm.clone(),
            total_frames,
        });

        // 10 ms muted mono capture still receives backing track audio
        let mut cap_mono = vec![0.0f32; 480];
        mixer.mix_into_capture(&mut cap_mono, 1);
        let cap_energy: f32 = cap_mono.iter().map(|s| s * s).sum();
        assert!(cap_energy > 1.0, "muted capture should still carry music");

        // 20 ms (960-frame) stereo playback mixes cleanly alongside voice
        let mut play_20ms = vec![0.0f32; 960 * 2];
        mixer.mix_into_playback_stereo(&mut play_20ms, 1.0);
        let play_energy: f32 = play_20ms.iter().map(|s| s * s).sum();
        assert!(play_energy > 1.0, "playback should carry music");

        // Seek resets both cursors identically and auto-pauses cleanly at EOF
        mixer.seek_secs(0.0);
        let mut p10 = vec![0.0f32; 480 * 2];
        let mut c10 = vec![0.0f32; 480 * 2];
        mixer.mix_into_playback_stereo(&mut p10, 1.0);
        mixer.mix_into_capture(&mut c10, 2);
        for i in 0..p10.len() {
            assert!(
                (p10[i] - c10[i]).abs() < 1e-6,
                "playback/capture sample {i} diverged: {} vs {}",
                p10[i],
                c10[i]
            );
        }

        // Drive past end of track -> auto-pauses
        let mut rest = vec![0.0f32; 2400 * 2];
        mixer.mix_into_playback_stereo(&mut rest, 1.0);
        assert!(!mixer.is_playing());
        let snap = mixer.snapshot();
        assert_eq!(snap.status, "paused");
        assert!((snap.position_secs - snap.duration_secs).abs() < 1e-3);
    }

    fn write_test_wav_44k1_stereo(path: &Path, duration_secs: f32) {
        let rate: u32 = 44_100;
        let channels: u16 = 2;
        let bits: u16 = 16;
        let frames = (rate as f32 * duration_secs) as u32;
        let data_bytes = frames * channels as u32 * (bits as u32 / 8);

        let mut f = File::create(path).unwrap();
        f.write_all(b"RIFF").unwrap();
        f.write_all(&(36 + data_bytes).to_le_bytes()).unwrap();
        f.write_all(b"WAVE").unwrap();
        f.write_all(b"fmt ").unwrap();
        f.write_all(&16u32.to_le_bytes()).unwrap();
        f.write_all(&1u16.to_le_bytes()).unwrap(); // PCM
        f.write_all(&channels.to_le_bytes()).unwrap();
        f.write_all(&rate.to_le_bytes()).unwrap();
        let byte_rate = rate * channels as u32 * (bits as u32 / 8);
        f.write_all(&byte_rate.to_le_bytes()).unwrap();
        let block_align = channels * (bits / 8);
        f.write_all(&block_align.to_le_bytes()).unwrap();
        f.write_all(&bits.to_le_bytes()).unwrap();
        f.write_all(b"data").unwrap();
        f.write_all(&data_bytes.to_le_bytes()).unwrap();

        for i in 0..frames {
            let t = i as f32 / rate as f32;
            let l = f32_to_i16((2.0 * PI * 440.0 * t).sin() * 0.5);
            let r = f32_to_i16((2.0 * PI * 880.0 * t).sin() * 0.4);
            f.write_all(&l.to_le_bytes()).unwrap();
            f.write_all(&r.to_le_bytes()).unwrap();
        }
    }

    #[test]
    fn decodes_and_resamples_44k1_stereo_wav_to_48k_stereo() {
        let dir = std::env::temp_dir().join(format!("mirotalk-music-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&dir).unwrap();
        let wav_path = dir.join("sine.wav");
        write_test_wav_44k1_stereo(&wav_path, 0.25);

        let pcm = decode_audio_file_to_48k_stereo(&wav_path).unwrap();
        let _ = fs::remove_dir_all(dir);

        let frames = pcm.len() / 2;
        assert_eq!(pcm.len() % 2, 0);
        // 0.25 s @ 48 kHz = ~12000 frames (allow slight sinc filter lookahead trimming)
        assert!(
            (11_800..=12_100).contains(&frames),
            "unexpected resampled frame count: {frames}"
        );
        let peak = pcm.iter().map(|s| s.unsigned_abs()).max().unwrap_or(0);
        assert!(peak > 10_000, "decoded sine amplitude too low: {peak}");
    }

    #[test]
    fn parses_ytdlp_search_ndjson_and_filters_live_and_too_long() {
        let ndjson = [
            r#"{"id":"dQw4w9WgXcQ","title":"Song One","channel":"Artist A","duration":213.0}"#,
            r#"{"id":"AbC_12-34xy","title":"Song Two","uploader":"Uploader B","duration":185}"#,
            // duplicate ID -> skipped
            r#"{"id":"dQw4w9WgXcQ","title":"Song One Dup","channel":"Artist A","duration":213}"#,
            // live stream flags -> skipped
            r#"{"id":"live1234567","title":"Live Radio","is_live":true,"duration":100}"#,
            r#"{"id":"live2345678","title":"Live Stream","live_status":"is_live","duration":100}"#,
            // missing duration -> skipped
            r#"{"id":"nodur123456","title":"No Duration","duration":null}"#,
            // > 30 min -> skipped
            r#"{"id":"long1234567","title":"Full Concert","duration":1801}"#,
            // bad id / malformed line -> skipped
            r#"{"id":"short","title":"Bad ID","duration":120}"#,
            "not valid json",
        ]
        .join("\n");

        let parsed = parse_ytdlp_search_output(&ndjson);
        assert_eq!(parsed.len(), 2);
        assert_eq!(parsed[0].id, "dQw4w9WgXcQ");
        assert_eq!(parsed[0].title, "Song One");
        assert_eq!(parsed[0].artist.as_deref(), Some("Artist A"));
        assert_eq!(parsed[0].duration_secs, Some(213.0));
        assert_eq!(parsed[0].url, "https://www.youtube.com/watch?v=dQw4w9WgXcQ");
        assert_eq!(parsed[1].id, "AbC_12-34xy");
        assert_eq!(parsed[1].artist.as_deref(), Some("Uploader B"));
        assert_eq!(parsed[1].duration_secs, Some(185.0));
    }

    #[test]
    fn detects_ytdlp_bot_and_auth_errors() {
        let auth_cases = [
            "ERROR: [youtube] dQw4w9WgXcQ: Sign in to confirm you're not a bot. Use --cookies-from-browser or --cookies for the authentication.",
            "HTTP Error 403: Forbidden",
            "ERROR: Sign in to confirm your age",
            "ERROR: login_required",
            "Please sign in to view this video",
        ];
        for err in auth_cases {
            assert!(is_ytdlp_bot_or_auth_error(err), "expected auth match: {err}");
        }

        let other_cases = [
            "ERROR: Video unavailable",
            "ERROR: Private video",
            "network timeout",
        ];
        for err in other_cases {
            assert!(
                !is_ytdlp_bot_or_auth_error(err),
                "did not expect auth match: {err}"
            );
        }
    }

    #[test]
    fn formats_netscape_cookies_for_youtube_and_filters_unrelated_domains() {
        let cookies = vec![
            NetscapeCookie {
                domain: "youtube.com".into(),
                path: "/".into(),
                secure: true,
                expires: 1_900_000_000,
                name: "SAPISID".into(),
                value: "abc123\t\n".into(),
            },
            NetscapeCookie {
                // duplicate after normalization -> skipped
                domain: ".youtube.com".into(),
                path: "/".into(),
                secure: true,
                expires: 1_900_000_000,
                name: "SAPISID".into(),
                value: "duplicate".into(),
            },
            NetscapeCookie {
                domain: "accounts.google.com".into(),
                path: "/".into(),
                secure: true,
                expires: 0,
                name: "SID".into(),
                value: "xyz".into(),
            },
            NetscapeCookie {
                domain: "example.com".into(),
                path: "/".into(),
                secure: true,
                expires: 0,
                name: "IGNORE".into(),
                value: "nope".into(),
            },
        ];

        let text = format_netscape_cookies(&cookies);
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines[0], "# Netscape HTTP Cookie File");
        assert_eq!(lines.len(), 3);
        assert_eq!(
            lines[1],
            ".youtube.com\tTRUE\t/\tTRUE\t1900000000\tSAPISID\tabc123"
        );
        assert_eq!(lines[2], "accounts.google.com\tFALSE\t/\tTRUE\t0\tSID\txyz");
    }

    #[test]
    fn mixer_sets_and_clears_needs_auth() {
        let mixer = MusicMixer::new(0.5);
        assert!(!mixer.snapshot().needs_auth);

        mixer.set_auth_required("Verify on YouTube");
        let snap = mixer.snapshot();
        assert_eq!(snap.status, "error");
        assert!(snap.needs_auth);
        assert_eq!(snap.status_message.as_deref(), Some("Verify on YouTube"));

        mixer.set_error("Normal error");
        let snap = mixer.snapshot();
        assert_eq!(snap.status, "error");
        assert!(!snap.needs_auth);

        mixer.set_auth_required("Verify again");
        mixer.stop();
        assert!(!mixer.snapshot().needs_auth);
        assert_eq!(mixer.snapshot().status, "idle");
    }

    #[test]
    fn parses_youtube_auth_status_from_netscape_cookies() {
        let empty = parse_youtube_auth_status("# Netscape HTTP Cookie File\n");
        assert!(!empty.has_cookies);
        assert!(!empty.signed_in);

        let anon = parse_youtube_auth_status(
            "# Netscape HTTP Cookie File\n.youtube.com\tTRUE\t/\tTRUE\t0\tVISITOR_INFO1_LIVE\tabc\n",
        );
        assert!(anon.has_cookies);
        assert!(!anon.signed_in);

        let authed = parse_youtube_auth_status(
            "# Netscape HTTP Cookie File\n.youtube.com\tTRUE\t/\tTRUE\t1900000000\tSAPISID\tabc123\n",
        );
        assert!(authed.has_cookies);
        assert!(authed.signed_in);
    }
}
