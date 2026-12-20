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
use std::io::{BufWriter, Cursor, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::process::{ChildStdout, Command as StdCommand, Stdio};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, SystemTime};
use symphonia::core::audio::SampleBuffer;
use symphonia::core::codecs::{CODEC_TYPE_NULL, CODEC_TYPE_OPUS, DecoderOptions};
use symphonia::core::errors::Error as SymphoniaError;
use symphonia::core::formats::FormatOptions;
use symphonia::core::io::{MediaSource, MediaSourceStream};
use symphonia::core::meta::MetadataOptions;
use symphonia::core::probe::Hint;
use tokio::io::AsyncWriteExt;
use tokio::sync::Mutex as AsyncMutex;
use tracing::{debug, info, warn};
use url::Url;
use uuid::Uuid;

const MAX_TRACK_SECONDS: usize = 30 * 60;
const MAX_TRACK_FRAMES: usize = MAX_TRACK_SECONDS * OPUS_SAMPLE_RATE as usize;
/// 0.5 seconds of 48 kHz stereo PCM per immutable decoded chunk (96 KB).
pub const STREAM_CHUNK_FRAMES: usize = 24_000;
/// Start playback once the first 0.5 s is decoded (or earlier on EOF for shorter clips).
pub const START_BUFFER_FRAMES: usize = STREAM_CHUNK_FRAMES;
const FADE_IN_FRAMES: usize = 240; // 5 ms ramp @ 48 kHz to prevent clicks
const CAPTURE_DRIFT_GUARD_FRAMES: usize = 1920; // 40 ms @ 48 kHz
const MAX_CACHE_BYTES: u64 = 500 * 1024 * 1024; // 500 MB
const AUDIO_EXTENSIONS: &[&str] = &["webm", "m4a", "opus", "ogg", "mp4", "mp3", "wav", "flac"];

const YTDLP_WIN_ZIP_URL: &str =
    "https://github.com/yt-dlp/yt-dlp/releases/latest/download/yt-dlp_win.zip";
const YTDLP_FAST_EXTRACTOR_ARGS: &str = "youtube:player_client=visionos;skip=hls,translated_subs";
const YTDLP_AUTH_FALLBACK_EXTRACTOR_ARGS: &str =
    "youtube:player_client=tv_samsung;skip=hls,translated_subs";
const YTDLP_FALLBACK_EXTRACTOR_ARGS: &str = "youtube:skip=hls,translated_subs";

/// Build the ordered `(pass_cookies, extractor_args)` attempt list for `yt-dlp` streaming.
/// `visionos` does not support cookies, so it always runs anonymously first; signed-in fallback
/// tries `tv_samsung` (single `deno` run, ~3.6 s on Premium) before `yt-dlp`'s defaults.
pub(crate) fn build_ytdlp_stream_attempts(used_cookies: bool) -> Vec<(bool, &'static str)> {
    if used_cookies {
        vec![
            (false, YTDLP_FAST_EXTRACTOR_ARGS),
            (true, YTDLP_AUTH_FALLBACK_EXTRACTOR_ARGS),
            (true, YTDLP_FALLBACK_EXTRACTOR_ARGS),
        ]
    } else {
        vec![
            (false, YTDLP_FAST_EXTRACTOR_ARGS),
            (false, YTDLP_FALLBACK_EXTRACTOR_ARGS),
        ]
    }
}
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

struct TrackMeta {
    title: String,
    artist: Option<String>,
    estimated_duration_secs: Option<f64>,
}

/// Progressively populated 48 kHz interleaved stereo `i16` track backed by immutable 0.5 s chunks.
/// Allows WASAPI playback & capture threads to read decoded audio immediately while downloading
/// and decoding continue in the background.
pub struct StreamingTrack {
    pub id: String,
    meta: RwLock<TrackMeta>,
    /// Preallocated up to `MAX_TRACK_SECONDS * 2 + 2` slots so pushing chunks never reallocates.
    chunks: RwLock<Vec<Arc<[i16]>>>,
    decoded_frames: AtomicUsize,
    finished: AtomicBool,
}

impl StreamingTrack {
    pub fn new_streaming(
        id: String,
        title: String,
        artist: Option<String>,
        estimated_duration_secs: Option<f64>,
    ) -> Arc<Self> {
        let max_chunks = MAX_TRACK_SECONDS * 2 + 2;
        Arc::new(Self {
            id,
            meta: RwLock::new(TrackMeta {
                title,
                artist,
                estimated_duration_secs: estimated_duration_secs
                    .filter(|d| d.is_finite() && *d > 0.0),
            }),
            chunks: RwLock::new(Vec::with_capacity(max_chunks)),
            decoded_frames: AtomicUsize::new(0),
            finished: AtomicBool::new(false),
        })
    }

    pub fn from_pcm(
        id: String,
        title: String,
        artist: Option<String>,
        pcm_48k_stereo: Vec<i16>,
    ) -> Arc<Self> {
        let track = Self::new_streaming(id, title, artist, None);
        let chunk_samples = STREAM_CHUNK_FRAMES * 2;
        let aligned = (pcm_48k_stereo.len() / 2) * 2;
        for slice in pcm_48k_stereo[..aligned].chunks(chunk_samples) {
            track.push_chunk(slice.to_vec());
        }
        track.mark_finished();
        track
    }

    pub fn set_meta(
        &self,
        title: String,
        artist: Option<String>,
        estimated_duration_secs: Option<f64>,
    ) {
        if let Ok(mut m) = self.meta.write() {
            m.title = title;
            m.artist = artist;
            m.estimated_duration_secs =
                estimated_duration_secs.filter(|d| d.is_finite() && *d > 0.0);
        }
    }

    pub fn meta_snapshot(&self) -> (String, Option<String>) {
        match self.meta.read() {
            Ok(m) => (m.title.clone(), m.artist.clone()),
            Err(_) => (self.id.clone(), None),
        }
    }

    fn push_chunk(&self, stereo_i16: Vec<i16>) {
        let frames = stereo_i16.len() / 2;
        if frames == 0 {
            return;
        }
        let arc: Arc<[i16]> = Arc::from(stereo_i16.into_boxed_slice());
        if let Ok(mut chunks) = self.chunks.write() {
            chunks.push(arc);
            self.decoded_frames.fetch_add(frames, Ordering::Release);
        }
    }

    pub fn mark_finished(&self) {
        self.finished.store(true, Ordering::Release);
    }

    pub fn decoded_frames(&self) -> usize {
        self.decoded_frames.load(Ordering::Acquire)
    }

    pub fn is_finished(&self) -> bool {
        self.finished.load(Ordering::Acquire)
    }

    pub fn duration_secs(&self) -> f64 {
        let decoded_secs = self.decoded_frames() as f64 / OPUS_SAMPLE_RATE as f64;
        if self.is_finished() {
            return decoded_secs;
        }
        let est = self
            .meta
            .read()
            .ok()
            .and_then(|m| m.estimated_duration_secs)
            .unwrap_or(0.0);
        est.max(decoded_secs)
    }

    /// Copy up to `out_stereo_f32.len() / 2` decoded frames starting at `start_frame`.
    /// Clones at most two `Arc<[i16]>` handles inside the lock and performs conversion lock-free.
    pub fn read_frames_into(&self, start_frame: usize, out_stereo_f32: &mut [f32]) -> usize {
        let max_frames = out_stereo_f32.len() / 2;
        if max_frames == 0 {
            return 0;
        }
        let total = self.decoded_frames();
        if start_frame >= total {
            return 0;
        }
        let to_read = (total - start_frame).min(max_frames);
        let first_idx = start_frame / STREAM_CHUNK_FRAMES;
        let first_off = start_frame % STREAM_CHUNK_FRAMES;
        let last_idx = (start_frame + to_read - 1) / STREAM_CHUNK_FRAMES;

        let (c0, c1) = {
            let Ok(chunks) = self.chunks.read() else {
                return 0;
            };
            let Some(first) = chunks.get(first_idx).cloned() else {
                return 0;
            };
            let second = if last_idx > first_idx {
                chunks.get(first_idx + 1).cloned()
            } else {
                None
            };
            (first, second)
        };

        let c0_frames = c0.len() / 2;
        let take0 = c0_frames.saturating_sub(first_off).min(to_read);
        for i in 0..take0 {
            let src = (first_off + i) * 2;
            let dst = i * 2;
            out_stereo_f32[dst] = i16_to_f32(c0[src]);
            out_stereo_f32[dst + 1] = i16_to_f32(c0[src + 1]);
        }

        let rem = to_read - take0;
        if rem > 0
            && let Some(second) = c1
        {
            let take1 = (second.len() / 2).min(rem);
            for i in 0..take1 {
                let src = i * 2;
                let dst = (take0 + i) * 2;
                out_stereo_f32[dst] = i16_to_f32(second[src]);
                out_stereo_f32[dst + 1] = i16_to_f32(second[src + 1]);
            }
            return take0 + take1;
        }
        take0
    }

    #[cfg(test)]
    fn collect_all_pcm(&self) -> Vec<i16> {
        let mut out = Vec::with_capacity(self.decoded_frames() * 2);
        if let Ok(chunks) = self.chunks.read() {
            for c in chunks.iter() {
                out.extend_from_slice(c);
            }
        }
        out
    }
}

struct ChunkAccumulator {
    buf: Vec<i16>,
    total_pushed_frames: usize,
    chunk_samples: usize,
}

impl ChunkAccumulator {
    fn new() -> Self {
        let chunk_samples = STREAM_CHUNK_FRAMES * 2;
        Self {
            buf: Vec::with_capacity(chunk_samples),
            total_pushed_frames: 0,
            chunk_samples,
        }
    }

    /// Push one `i16` sample, flushing immutable `STREAM_CHUNK_FRAMES` chunks to `track`.
    /// Returns `false` once `MAX_TRACK_FRAMES` has been reached.
    fn push_sample(&mut self, s: i16, track: &Arc<StreamingTrack>) -> bool {
        if self.total_pushed_frames + self.buf.len() / 2 >= MAX_TRACK_FRAMES {
            return false;
        }
        self.buf.push(s);
        if self.buf.len() >= self.chunk_samples {
            let chunk = std::mem::replace(&mut self.buf, Vec::with_capacity(self.chunk_samples));
            self.total_pushed_frames += chunk.len() / 2;
            track.push_chunk(chunk);
        }
        true
    }

    fn flush(&mut self, track: &Arc<StreamingTrack>) {
        let aligned = (self.buf.len() / 2) * 2;
        if aligned > 0 {
            self.buf.truncate(aligned);
            let chunk = std::mem::take(&mut self.buf);
            self.total_pushed_frames += chunk.len() / 2;
            track.push_chunk(chunk);
        }
    }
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
    pub buffered_secs: f64,
    pub buffering: bool,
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
    track: Option<Arc<StreamingTrack>>,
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

    pub fn load_track_and_play(&self, track: Arc<StreamingTrack>) {
        if let Ok(mut g) = self.inner.lock() {
            g.track = Some(track);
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
                if track.is_finished() && g.playback_pos >= track.decoded_frames() {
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
            let max_frame = if track.is_finished() {
                track.decoded_frames()
            } else {
                (track.duration_secs() * OPUS_SAMPLE_RATE as f64).round() as usize
            };
            let target = ((clamped * OPUS_SAMPLE_RATE as f64).round() as usize).min(max_frame);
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
                buffered_secs: 0.0,
                buffering: false,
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

        let (title, artist, duration_secs, position_secs, buffered_secs, buffering) = match &g.track
        {
            Some(track) => {
                let rate = OPUS_SAMPLE_RATE as f64;
                let decoded = track.decoded_frames();
                let finished = track.is_finished();
                let dur = track.duration_secs();
                let pos_max = if finished {
                    decoded as f64 / rate
                } else {
                    dur
                };
                let pos = (g.playback_pos as f64 / rate).min(pos_max);
                let buffered = decoded as f64 / rate;
                let is_buffering =
                    matches!(g.status, MusicStatus::Playing) && !finished && g.playback_pos >= decoded;
                let (t, a) = track.meta_snapshot();
                (Some(t), a, dur, pos, buffered, is_buffering)
            }
            None => (None, None, 0.0, 0.0, 0.0, false),
        };

        MusicSnapshot {
            status,
            status_message,
            title,
            artist,
            position_secs,
            duration_secs,
            buffered_secs,
            buffering,
            volume: g.volume,
            needs_auth,
        }
    }

    /// Mix backing track into a 48 kHz interleaved stereo playback buffer, applying `voice_gain`
    /// to the incoming student voice first, then soft-clipping the combined sum.
    /// Supports arbitrary frame counts (e.g. 480 for 10 ms or 960 for 20 ms packets) and stalls
    /// cleanly without auto-pausing while a progressive stream is still decoding.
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
            let decoded = track.decoded_frames();
            let finished = track.is_finished();
            if g.playback_pos >= decoded {
                if finished {
                    g.status = MusicStatus::Paused;
                    g.playback_pos = decoded;
                    g.capture_pos = decoded;
                    g.playback_fade = 0;
                    g.capture_fade = 0;
                } else {
                    // Progressive stream buffering stall: keep Playing and ramp cleanly on resume.
                    g.playback_fade = FADE_IN_FRAMES;
                }
                return None;
            }
            let start = g.playback_pos;
            let avail = (decoded - start).min(frames);
            let vol = g.volume;
            let fade_rem = g.playback_fade;
            let next_pos = start + avail;
            g.playback_pos = next_pos;
            if next_pos >= decoded {
                if finished {
                    g.status = MusicStatus::Paused;
                    g.playback_pos = decoded;
                    g.capture_pos = decoded;
                    g.playback_fade = 0;
                    g.capture_fade = 0;
                } else {
                    g.playback_fade = FADE_IN_FRAMES;
                }
            } else {
                g.playback_fade = fade_rem.saturating_sub(avail);
            }
            Some((track, start, avail, vol, fade_rem))
        });

        for s in stereo_48k.iter_mut() {
            *s *= voice_gain;
        }

        if let Some((track, start, avail, vol, fade_rem)) = job {
            let mut music_buf = vec![0.0f32; avail * 2];
            let read_frames = track.read_frames_into(start, &mut music_buf);
            for i in 0..read_frames {
                let fade = if fade_rem > i {
                    let done = FADE_IN_FRAMES.saturating_sub(fade_rem - i) + 1;
                    (done as f32 / FADE_IN_FRAMES as f32).min(1.0)
                } else {
                    1.0
                };
                let gain = vol * fade;
                let dst = i * 2;
                stereo_48k[dst] += music_buf[dst] * gain;
                stereo_48k[dst + 1] += music_buf[dst + 1] * gain;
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
            let decoded = track.decoded_frames();
            if g.capture_pos >= decoded {
                if !track.is_finished() {
                    g.capture_fade = FADE_IN_FRAMES;
                }
                return None;
            }
            let start = g.capture_pos;
            let avail = (decoded - start).min(frames);
            let vol = g.volume;
            let fade_rem = g.capture_fade;
            g.capture_pos = start + avail;
            if g.capture_pos >= decoded && !track.is_finished() {
                g.capture_fade = FADE_IN_FRAMES;
            } else {
                g.capture_fade = fade_rem.saturating_sub(avail);
            }
            Some((track, start, avail, vol, fade_rem))
        });

        let Some((track, start, avail, vol, fade_rem)) = job else {
            return;
        };

        let mut music_buf = vec![0.0f32; avail * 2];
        let read_frames = track.read_frames_into(start, &mut music_buf);
        for i in 0..read_frames {
            let fade = if fade_rem > i {
                let done = FADE_IN_FRAMES.saturating_sub(fade_rem - i) + 1;
                (done as f32 / FADE_IN_FRAMES as f32).min(1.0)
            } else {
                1.0
            };
            let gain = vol * fade;
            let src = i * 2;
            let l = music_buf[src] * gain;
            let r = music_buf[src + 1] * gain;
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

/// Decode any supported `MediaSource` (local file or streaming pipe) progressively into `track`,
/// firing `on_ready` as soon as `START_BUFFER_FRAMES` (0.5 s) is decoded (or on EOF if shorter).
fn decode_media_source_into_track(
    source: Box<dyn MediaSource>,
    ext_hint: Option<&str>,
    track: &Arc<StreamingTrack>,
    cancel: &AtomicBool,
    on_ready: &mut Option<Box<dyn FnOnce() + Send>>,
) -> Result<()> {
    let mss = MediaSourceStream::new(source, Default::default());

    let mut hint = Hint::new();
    if let Some(ext) = ext_hint {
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
    let src_track = format
        .tracks()
        .iter()
        .find(|t| t.codec_params.codec != CODEC_TYPE_NULL)
        .ok_or_else(|| anyhow!("No playable audio track found in stream."))?;

    let track_id = src_track.id;
    let codec = src_track.codec_params.codec;
    let codec_params = src_track.codec_params.clone();
    let mut accum = ChunkAccumulator::new();

    if codec == CODEC_TYPE_OPUS {
        let mut opus_dec = MusicOpusDecoder::new()?;
        let mut pre_skip_frames = codec_params.delay.unwrap_or(0) as usize;

        loop {
            if cancel.load(Ordering::Relaxed) {
                break;
            }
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
                    let mut capped = false;
                    for &s in &stereo_48k[skip * 2..] {
                        if !accum.push_sample(f32_to_i16(s), track) {
                            capped = true;
                            break;
                        }
                    }
                    if on_ready.is_some() && track.decoded_frames() >= START_BUFFER_FRAMES {
                        if let Some(cb) = on_ready.take() {
                            cb();
                        }
                    }
                    if capped {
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
            if cancel.load(Ordering::Relaxed) {
                break;
            }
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
                    let mut capped = false;
                    for s in pcm_48k {
                        if !accum.push_sample(f32_to_i16(s), track) {
                            capped = true;
                            break;
                        }
                    }
                    if on_ready.is_some() && track.decoded_frames() >= START_BUFFER_FRAMES {
                        if let Some(cb) = on_ready.take() {
                            cb();
                        }
                    }
                    if capped {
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

    accum.flush(track);
    if track.decoded_frames() == 0 {
        return Err(anyhow!("Decoded audio track is empty."));
    }
    if let Some(cb) = on_ready.take() {
        if !cancel.load(Ordering::Relaxed) {
            cb();
        }
    }
    Ok(())
}

/// Decode any supported local audio container (WebM/Ogg Opus, M4A/AAC, MP3, WAV, FLAC, Vorbis)
/// into 48 kHz interleaved stereo `i16` PCM (capped at 30 minutes).
pub fn decode_audio_file_to_48k_stereo(path: &Path) -> Result<Vec<i16>> {
    let file = File::open(path).with_context(|| format!("Failed to open {}", path.display()))?;
    let ext = path.extension().and_then(|e| e.to_str());
    let track = StreamingTrack::new_streaming("file".into(), "file".into(), None, None);
    let cancel = AtomicBool::new(false);
    let mut on_ready = None;
    decode_media_source_into_track(Box::new(file), ext, &track, &cancel, &mut on_ready)?;
    track.mark_finished();
    #[cfg(test)]
    {
        return Ok(track.collect_all_pcm());
    }
    #[cfg(not(test))]
    {
        let frames = track.decoded_frames();
        let mut f32_buf = vec![0.0f32; frames * 2];
        let read = track.read_frames_into(0, &mut f32_buf);
        Ok(f32_buf[..read * 2].iter().map(|&s| f32_to_i16(s)).collect())
    }
}

/// Non-seekable `MediaSource` that feeds `symphonia` from a `yt-dlp` stdout pipe while
/// simultaneously teeing every byte to a temporary cache file on disk.
struct TeeStreamSource {
    first_chunk: Cursor<Vec<u8>>,
    stdout: Arc<Mutex<Option<ChildStdout>>>,
    cache_writer: Arc<Mutex<Option<BufWriter<File>>>>,
    cancel: Arc<AtomicBool>,
}

impl Read for TeeStreamSource {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        if self.cancel.load(Ordering::Relaxed) {
            return Err(std::io::Error::new(
                std::io::ErrorKind::UnexpectedEof,
                "stream cancelled",
            ));
        }
        if (self.first_chunk.position() as usize) < self.first_chunk.get_ref().len() {
            return self.first_chunk.read(buf);
        }
        let n = {
            let mut guard = self
                .stdout
                .lock()
                .map_err(|_| std::io::Error::other("stdout lock poisoned"))?;
            match guard.as_mut() {
                Some(stdout) => stdout.read(buf)?,
                None => 0,
            }
        };
        if n > 0
            && let Ok(mut wguard) = self.cache_writer.lock()
            && let Some(writer) = wguard.as_mut()
        {
            let _ = writer.write_all(&buf[..n]);
        }
        Ok(n)
    }
}

impl Seek for TeeStreamSource {
    fn seek(&mut self, _pos: SeekFrom) -> std::io::Result<u64> {
        Err(std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            "stream is not seekable",
        ))
    }
}

impl MediaSource for TeeStreamSource {
    fn is_seekable(&self) -> bool {
        false
    }

    fn byte_len(&self) -> Option<u64> {
        None
    }
}

fn drain_to_cache_and_finish(
    stdout_slot: &Arc<Mutex<Option<ChildStdout>>>,
    writer_slot: &Arc<Mutex<Option<BufWriter<File>>>>,
    cancel: &AtomicBool,
) -> bool {
    let mut buf = vec![0u8; 32 * 1024];
    let mut ok = true;
    loop {
        if cancel.load(Ordering::Relaxed) {
            ok = false;
            break;
        }
        let n = match stdout_slot.lock().ok().and_then(|mut g| {
            let stdout = g.as_mut()?;
            Some(stdout.read(&mut buf))
        }) {
            Some(Ok(n)) => n,
            Some(Err(_)) | None => {
                ok = false;
                break;
            }
        };
        if n == 0 {
            break;
        }
        if let Ok(mut wg) = writer_slot.lock()
            && let Some(w) = wg.as_mut()
            && w.write_all(&buf[..n]).is_err()
        {
            ok = false;
        }
    }
    if let Ok(mut wg) = writer_slot.lock()
        && let Some(mut w) = wg.take()
    {
        let _ = w.flush();
    }
    ok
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

/// Returns `true` for errors where retrying with the default `yt-dlp` YouTube client cannot help
/// (e.g. private/removed/unavailable/copyright-blocked videos or match-filter rejections).
pub(crate) fn is_terminal_ytdlp_error(stderr: &str, filtered_out: bool) -> bool {
    if filtered_out {
        return true;
    }
    let lower = stderr.to_ascii_lowercase();
    const TERMINAL_PATTERNS: &[&str] = &[
        "private video",
        "video unavailable",
        "has been removed",
        "copyright",
        "blocked it",
        "did not pass filter",
    ];
    TERMINAL_PATTERNS.iter().any(|p| lower.contains(p))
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

fn extract_zip_to_dir(zip_path: &Path, dest_dir: &Path) -> Result<()> {
    let file = File::open(zip_path).context("Failed to open archive")?;
    let mut archive = zip::ZipArchive::new(file).context("Invalid zip archive")?;
    fs::create_dir_all(dest_dir)
        .with_context(|| format!("Failed to create {}", dest_dir.display()))?;

    for i in 0..archive.len() {
        let mut entry = archive.by_index(i).context("Failed to read zip entry")?;
        let Some(rel_path) = entry.enclosed_name() else {
            warn!("Skipping unsafe zip entry path: {}", entry.name());
            continue;
        };
        let out_path = dest_dir.join(rel_path);
        if entry.is_dir() {
            fs::create_dir_all(&out_path)
                .with_context(|| format!("Failed to create {}", out_path.display()))?;
        } else {
            if let Some(parent) = out_path.parent() {
                fs::create_dir_all(parent)
                    .with_context(|| format!("Failed to create {}", parent.display()))?;
            }
            let mut out = File::create(&out_path)
                .with_context(|| format!("Failed to create {}", out_path.display()))?;
            std::io::copy(&mut entry, &mut out)
                .with_context(|| format!("Failed to extract {}", out_path.display()))?;
            out.flush()?;
        }
    }
    Ok(())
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

    let ytdlp_path = {
        #[cfg(not(target_os = "windows"))]
        {
            let ytdlp_local = bin_dir.join(ytdlp_exe);
            if ytdlp_local.is_file() {
                ytdlp_local
            } else if let Some(found) = find_in_path(ytdlp_exe) {
                found
            } else {
                return Err(anyhow!("yt-dlp not found in PATH."));
            }
        }
        #[cfg(target_os = "windows")]
        {
            let ytdlp_dir = bin_dir.join("yt-dlp");
            let ytdlp_onedir_exe = ytdlp_dir.join("yt-dlp.exe");
            let ytdlp_legacy = bin_dir.join("yt-dlp.exe");
            if ytdlp_onedir_exe.is_file() {
                ytdlp_onedir_exe
            } else {
                let status_msg = if ytdlp_legacy.is_file() {
                    "Optimizing YouTube player (one-time upgrade)..."
                } else {
                    "Setting up YouTube player (one-time download)..."
                };
                on_status(status_msg.into());
                let zip_tmp = bin_dir.join("yt-dlp-download.zip.tmp");
                let dir_tmp = bin_dir.join("yt-dlp.tmp");
                let dl_res = download_to_file(YTDLP_WIN_ZIP_URL, &zip_tmp).await;
                let install_res: Result<PathBuf> = match dl_res {
                    Err(err) => {
                        let _ = tokio::fs::remove_file(&zip_tmp).await;
                        Err(err.context("Could not download YouTube player (yt-dlp)."))
                    }
                    Ok(()) => {
                        let zip_clone = zip_tmp.clone();
                        let dir_clone = dir_tmp.clone();
                        let unpack = tokio::task::spawn_blocking(move || -> Result<()> {
                            if dir_clone.exists() {
                                let _ = fs::remove_dir_all(&dir_clone);
                            }
                            extract_zip_to_dir(&zip_clone, &dir_clone)?;
                            if !dir_clone.join("yt-dlp.exe").is_file() {
                                return Err(anyhow!(
                                    "yt-dlp.exe not found inside downloaded archive"
                                ));
                            }
                            Ok(())
                        })
                        .await
                        .map_err(|e| anyhow!("yt-dlp unpack join error: {e}"))
                        .and_then(|r| r);
                        let _ = tokio::fs::remove_file(&zip_tmp).await;

                        match unpack {
                            Err(err) => {
                                let _ = tokio::fs::remove_dir_all(&dir_tmp).await;
                                Err(err)
                            }
                            Ok(()) => {
                                if ytdlp_dir.exists() {
                                    let _ = tokio::fs::remove_dir_all(&ytdlp_dir).await;
                                }
                                match tokio::fs::rename(&dir_tmp, &ytdlp_dir).await {
                                    Ok(()) => {
                                        let _ = tokio::fs::remove_file(&ytdlp_legacy).await;
                                        info!(
                                            "Installed onedir yt-dlp to {}",
                                            ytdlp_onedir_exe.display()
                                        );
                                        Ok(ytdlp_onedir_exe)
                                    }
                                    Err(err) => {
                                        let _ = tokio::fs::remove_dir_all(&dir_tmp).await;
                                        Err(anyhow!("Failed to install yt-dlp directory: {err}"))
                                    }
                                }
                            }
                        }
                    }
                };

                match install_res {
                    Ok(path) => path,
                    Err(err) => {
                        if ytdlp_legacy.is_file() {
                            warn!(
                                "yt-dlp onedir upgrade failed, falling back to legacy yt-dlp.exe: {err}"
                            );
                            ytdlp_legacy
                        } else if let Some(found) = find_in_path(ytdlp_exe) {
                            warn!(
                                "yt-dlp onedir install failed, falling back to PATH yt-dlp.exe: {err}"
                            );
                            found
                        } else {
                            return Err(err);
                        }
                    }
                }
            }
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

fn read_info_json(
    path: &Path,
    video_id: &str,
) -> (String, Option<String>, Option<String>, Option<f64>) {
    let Ok(raw) = fs::read_to_string(path) else {
        return (video_id.to_string(), None, None, None);
    };
    let Ok(val) = serde_json::from_str::<serde_json::Value>(&raw) else {
        return (video_id.to_string(), None, None, None);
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
    let duration = val
        .get("duration")
        .and_then(|v| v.as_f64())
        .filter(|d| d.is_finite() && *d > 0.0);
    (title, artist, ext, duration)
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

/// Stream (or read from local cache) and progressively decode a YouTube / YouTube Music link
/// into 48 kHz stereo PCM. Calls `on_ready` as soon as the first 0.5 s (`START_BUFFER_FRAMES`)
/// is decoded, while the remainder downloads, decodes, and caches in the background.
pub async fn start_streaming_youtube(
    url: &str,
    cancel: Arc<AtomicBool>,
    on_status: Arc<dyn Fn(String) + Send + Sync>,
    on_ready: Box<dyn FnOnce(Arc<StreamingTrack>) + Send>,
) -> std::result::Result<(), MusicLoadError> {
    let video_id =
        extract_youtube_video_id(url).map_err(|e| MusicLoadError::Other(e.to_string()))?;
    let root = storage_root();
    let bin_dir = root.join("bin");
    let cache_dir = root.join("cache");

    tokio::fs::create_dir_all(&cache_dir).await.map_err(|e| {
        MusicLoadError::Other(format!("Failed to create MiroTalkMusic/cache directory: {e}"))
    })?;

    let cache_dir_prune = cache_dir.clone();
    let _ = tokio::task::spawn_blocking(move || prune_cache_if_needed(&cache_dir_prune)).await;

    let info_path = cache_dir.join(format!("{video_id}.info.json"));
    let cached_info = if info_path.is_file() {
        let (title, artist, ext, dur) = read_info_json(&info_path, &video_id);
        find_cached_audio_file(&cache_dir, &video_id, ext.as_deref())
            .map(|path| (path, title, artist, dur))
    } else {
        None
    };

    // Fast path: local cache hit — progressively decode off disk (starts in ~20-30 ms).
    if let Some((existing, title, artist, est_dur)) = cached_info {
        info!("Streaming cached YouTube track {}", existing.display());
        let ext = existing
            .extension()
            .and_then(|e| e.to_str())
            .map(ToString::to_string);
        let track = StreamingTrack::new_streaming(video_id, title, artist, est_dur);
        let track_for_cb = track.clone();
        let track_for_decode = track.clone();
        let mut ready_cb: Option<Box<dyn FnOnce() + Send>> =
            Some(Box::new(move || on_ready(track_for_cb)));
        let cancel_decode = cancel.clone();

        let res = tokio::task::spawn_blocking(move || -> Result<()> {
            let file = File::open(&existing)
                .with_context(|| format!("Failed to open {}", existing.display()))?;
            decode_media_source_into_track(
                Box::new(file),
                ext.as_deref(),
                &track_for_decode,
                &cancel_decode,
                &mut ready_cb,
            )?;
            Ok(())
        })
        .await;
        track.mark_finished();

        return match res {
            Ok(Ok(())) => Ok(()),
            Ok(Err(err)) => Err(MusicLoadError::Other(err.to_string())),
            Err(err) => Err(MusicLoadError::Other(format!(
                "Audio decoding thread failed: {err}"
            ))),
        };
    }

    // Streaming path: pipe `yt-dlp -o -` straight into symphonia while teeing to cache.
    let (ytdlp_path, deno_path) = ensure_yt_tools(&bin_dir, &on_status)
        .await
        .map_err(|e| MusicLoadError::Other(e.to_string()))?;
    if cancel.load(Ordering::Relaxed) {
        return Ok(());
    }
    on_status("Connecting to YouTube...".into());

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

    let uid = Uuid::new_v4();
    let meta_tmp = cache_dir.join(format!("{video_id}.{uid}.meta.tmp"));
    let stream_tmp = cache_dir.join(format!("{video_id}.{uid}.stream.tmp"));
    let meta_tmp_str = meta_tmp.to_string_lossy().into_owned();
    let watch_url = format!("https://www.youtube.com/watch?v={video_id}");
    let cookies_file = cookies_txt_path();
    let used_cookies = has_saved_cookies();

    let mut on_ready_opt = Some(on_ready);
    let cancel_bg = cancel.clone();
    let on_status_bg = on_status.clone();
    let video_id_bg = video_id.clone();

    let stream_res = tokio::task::spawn_blocking(move || -> std::result::Result<(), MusicLoadError> {
        let attempts = build_ytdlp_stream_attempts(used_cookies);
        let mut started: Option<_> = None;

        for (attempt_idx, &(pass_cookies, extractor_args)) in attempts.iter().enumerate() {
            let mut cmd = StdCommand::new(&ytdlp_path);
            if pass_cookies {
                cmd.arg("--cookies").arg(&cookies_file);
            }
            cmd.args([
                "--no-playlist",
                "--no-part",
                "--no-warnings",
                "--match-filter",
                "!is_live & duration <= 1800",
                "--extractor-args",
                extractor_args,
                "-f",
                "bestaudio[acodec=opus][ext=webm]/bestaudio[ext=webm]/bestaudio[ext=m4a]/bestaudio",
                "--no-simulate",
                "--print-to-file",
                "before_dl:%()j",
                &meta_tmp_str,
                "-o",
                "-",
                &watch_url,
            ]);
            cmd.stdout(Stdio::piped()).stderr(Stdio::piped());
            if let Some(ref jp) = joined_path {
                cmd.env("PATH", jp);
            }
            #[cfg(target_os = "windows")]
            {
                use std::os::windows::process::CommandExt as _;
                cmd.creation_flags(CREATE_NO_WINDOW);
            }

            let mut child = cmd.spawn().map_err(|e| {
                MusicLoadError::Other(format!("Failed to start YouTube player (yt-dlp): {e}"))
            })?;

            let mut stdout = child
                .stdout
                .take()
                .ok_or_else(|| MusicLoadError::Other("Failed to attach yt-dlp stdout pipe.".into()))?;
            let stderr_pipe = child.stderr.take();

            let stderr_thread = std::thread::spawn(move || {
                let mut s = String::new();
                if let Some(mut se) = stderr_pipe {
                    let _ = se.read_to_string(&mut s);
                }
                s
            });

            let child_slot = Arc::new(Mutex::new(Some(child)));
            let stop_watcher = Arc::new(AtomicBool::new(false));
            let watcher_cancel = cancel_bg.clone();
            let watcher_stop = stop_watcher.clone();
            let watcher_child = child_slot.clone();
            let watcher = std::thread::spawn(move || {
                while !watcher_stop.load(Ordering::Relaxed) {
                    if watcher_cancel.load(Ordering::Relaxed) {
                        if let Ok(mut guard) = watcher_child.lock()
                            && let Some(c) = guard.as_mut()
                        {
                            let _ = c.kill();
                        }
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(50));
                }
            });

            // Wait for the first non-empty media chunk so we can inspect errors cleanly before starting decode.
            let mut first_buf = vec![0u8; 16 * 1024];
            let mut first_len = 0usize;
            while first_len == 0 && !cancel_bg.load(Ordering::Relaxed) {
                match stdout.read(&mut first_buf) {
                    Ok(0) => break,
                    Ok(n) => first_len = n,
                    Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                    Err(_) => break,
                }
            }
            first_buf.truncate(first_len);

            if !first_buf.is_empty() {
                started = Some((
                    child_slot,
                    stop_watcher,
                    watcher,
                    stderr_thread,
                    stdout,
                    first_buf,
                ));
                break;
            }

            stop_watcher.store(true, Ordering::Relaxed);
            let _ = watcher.join();
            let status = child_slot
                .lock()
                .ok()
                .and_then(|mut g| g.take())
                .and_then(|mut c| c.wait().ok());
            let stderr = stderr_thread.join().unwrap_or_default();
            // Capture meta_tmp existence before deleting it so match-filter rejections are detected.
            let meta_existed = meta_tmp.is_file();
            let _ = fs::remove_file(&meta_tmp);
            let _ = fs::remove_file(&stream_tmp);

            if cancel_bg.load(Ordering::Relaxed) {
                return Ok(());
            }
            let filtered_out = status.is_some_and(|s| s.success()) && !meta_existed;
            if attempt_idx + 1 < attempts.len() && !is_terminal_ytdlp_error(&stderr, filtered_out) {
                info!(
                    "yt-dlp attempt {} failed for {video_id_bg}, retrying with fallback client",
                    attempt_idx + 1
                );
                on_status_bg("Retrying YouTube connection...".into());
                continue;
            }
            if is_ytdlp_bot_or_auth_error(&stderr) {
                let msg = if used_cookies {
                    "Your YouTube sign-in expired. Click 'Sign in to YouTube', sign in, then close the window."
                } else {
                    "YouTube asked to verify you're not a bot. Click 'Sign in to YouTube', sign in, then close the window."
                };
                return Err(MusicLoadError::AuthRequired(msg.to_string()));
            }
            if filtered_out {
                return Err(MusicLoadError::Other(
                    "Only recorded tracks up to 30 minutes are supported (no live streams)."
                        .to_string(),
                ));
            }
            return Err(MusicLoadError::Other(friendly_ytdlp_error(&stderr)));
        }

        let Some((child_slot, stop_watcher, watcher, stderr_thread, stdout, first_buf)) = started
        else {
            return Ok(());
        };

        let (title, artist, maybe_ext, est_dur) = read_info_json(&meta_tmp, &video_id_bg);
        let ext = maybe_ext.unwrap_or_else(|| "webm".to_string());
        let track = StreamingTrack::new_streaming(video_id_bg.clone(), title, artist, est_dur);
        on_status_bg("Buffering audio...".into());

        // Write initial chunk to temp cache file while feeding it into the streaming decoder.
        let writer_opt = File::create(&stream_tmp)
            .ok()
            .map(|f| {
                let mut w = BufWriter::new(f);
                let _ = w.write_all(&first_buf);
                w
            });

        let stdout_slot = Arc::new(Mutex::new(Some(stdout)));
        let writer_slot = Arc::new(Mutex::new(writer_opt));

        let source = TeeStreamSource {
            first_chunk: Cursor::new(first_buf),
            stdout: stdout_slot.clone(),
            cache_writer: writer_slot.clone(),
            cancel: cancel_bg.clone(),
        };

        let mut ready_cb: Option<Box<dyn FnOnce() + Send>> = on_ready_opt.take().map(|cb| {
            let t = track.clone();
            Box::new(move || cb(t)) as Box<dyn FnOnce() + Send>
        });

        let mut decode_res = decode_media_source_into_track(
            Box::new(source),
            Some(&ext),
            &track,
            &cancel_bg,
            &mut ready_cb,
        );

        let drained_ok = drain_to_cache_and_finish(&stdout_slot, &writer_slot, &cancel_bg);
        stop_watcher.store(true, Ordering::Relaxed);
        let _ = watcher.join();

        let exit_ok = child_slot
            .lock()
            .ok()
            .and_then(|mut g| g.take())
            .and_then(|mut c| c.wait().ok())
            .is_some_and(|s| s.success());
        let stderr = stderr_thread.join().unwrap_or_default();

        // Fallback for rare non-faststart MP4/M4A files where `moov` atom is at the end of the file:
        // now that `stream_tmp` is fully downloaded, decode it as a seekable local file.
        if decode_res.is_err()
            && !cancel_bg.load(Ordering::Relaxed)
            && exit_ok
            && drained_ok
            && track.decoded_frames() == 0
            && stream_tmp.is_file()
        {
            info!("Retrying decode from completed temp file for {}", video_id_bg);
            if let Ok(file) = File::open(&stream_tmp) {
                decode_res = decode_media_source_into_track(
                    Box::new(file),
                    Some(&ext),
                    &track,
                    &cancel_bg,
                    &mut ready_cb,
                );
            }
        }

        track.mark_finished();

        let cancelled = cancel_bg.load(Ordering::Relaxed);
        if !cancelled && exit_ok && drained_ok && track.decoded_frames() > 0 && stream_tmp.is_file()
        {
            let final_audio = cache_dir.join(format!("{video_id_bg}.{ext}"));
            let _ = fs::rename(&stream_tmp, &final_audio);
            if meta_tmp.is_file() {
                let _ = fs::rename(&meta_tmp, &info_path);
            }
        } else {
            let _ = fs::remove_file(&stream_tmp);
            let _ = fs::remove_file(&meta_tmp);
        }

        if cancelled {
            return Ok(());
        }
        if let Err(err) = decode_res {
            if track.decoded_frames() == 0 {
                if is_ytdlp_bot_or_auth_error(&stderr) {
                    let msg = if used_cookies {
                        "Your YouTube sign-in expired. Click 'Sign in to YouTube', sign in, then close the window."
                    } else {
                        "YouTube asked to verify you're not a bot. Click 'Sign in to YouTube', sign in, then close the window."
                    };
                    return Err(MusicLoadError::AuthRequired(msg.to_string()));
                }
                return Err(MusicLoadError::Other(err.to_string()));
            }
            warn!("Streaming decode ended early for {video_id_bg}: {err}");
        }
        Ok(())
    })
    .await;

    match stream_res {
        Ok(res) => res,
        Err(err) => Err(MusicLoadError::Other(format!(
            "YouTube streaming thread failed: {err}"
        ))),
    }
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
        mixer.load_track_and_play(StreamingTrack::from_pcm(
            "test".into(),
            "Test Track".into(),
            Some("Artist".into()),
            pcm,
        ));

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

    #[test]
    fn streaming_track_plays_first_chunk_stalls_cleanly_and_auto_pauses_at_finish() {
        let make_chunk = |amp: f32| -> Vec<i16> {
            let mut v = Vec::with_capacity(STREAM_CHUNK_FRAMES * 2);
            for i in 0..STREAM_CHUNK_FRAMES {
                let s = f32_to_i16(((i as f32) / 50.0).sin() * amp);
                v.push(s);
                v.push(s);
            }
            v
        };

        let track = StreamingTrack::new_streaming(
            "stream12345".into(),
            "Stream Song".into(),
            Some("Singer".into()),
            Some(2.0),
        );
        track.push_chunk(make_chunk(0.5));
        assert_eq!(track.decoded_frames(), STREAM_CHUNK_FRAMES);
        assert!(!track.is_finished());

        let mixer = MusicMixer::new(1.0);
        mixer.load_track_and_play(track.clone());

        // Drain the entire first 0.5 s chunk in realistic 10 ms (480-frame) slices across both heads.
        let mut energy = 0.0f32;
        for _ in 0..(STREAM_CHUNK_FRAMES / 480) {
            let mut p = vec![0.0f32; 480 * 2];
            let mut c = vec![0.0f32; 480 * 2];
            mixer.mix_into_playback_stereo(&mut p, 1.0);
            mixer.mix_into_capture(&mut c, 2);
            energy += p.iter().map(|s| s * s).sum::<f32>();
            for i in 0..p.len() {
                assert!(
                    (p[i] - c[i]).abs() < 1e-6,
                    "playback/capture sample {i} diverged: {} vs {}",
                    p[i],
                    c[i]
                );
            }
        }
        assert!(energy > 100.0, "expected decoded first chunk audio");

        // Before mark_finished(), playback must NOT auto-pause: it stalls cleanly in buffering state.
        assert!(mixer.is_playing());
        let stall_snap = mixer.snapshot();
        assert!(stall_snap.buffering);
        assert!((stall_snap.buffered_secs - 0.5).abs() < 1e-3);
        assert!((stall_snap.duration_secs - 2.0).abs() < 1e-3);

        // Push chunk 2 and finish -> buffering clears, playback resumes, and EOF auto-pauses at 1.0 s.
        track.push_chunk(make_chunk(0.5));
        track.mark_finished();
        assert!(!mixer.snapshot().buffering);
        let mut p2 = vec![0.0f32; STREAM_CHUNK_FRAMES * 2];
        mixer.mix_into_playback_stereo(&mut p2, 1.0);
        let energy2: f32 = p2.iter().map(|s| s * s).sum();
        assert!(energy2 > 100.0, "expected resumed chunk 2 audio");
        assert!(!mixer.is_playing());
        let done_snap = mixer.snapshot();
        assert_eq!(done_snap.status, "paused");
        assert!((done_snap.duration_secs - 1.0).abs() < 1e-3);
        assert!((done_snap.position_secs - 1.0).abs() < 1e-3);
    }

    #[test]
    fn extracts_zip_to_dir_and_skips_unsafe_paths() {
        let base = std::env::temp_dir().join(format!("mirotalk-zip-{}", Uuid::new_v4()));
        let dest = base.join("out");
        let zip_path = base.join("test.zip");
        fs::create_dir_all(&base).unwrap();

        {
            let file = File::create(&zip_path).unwrap();
            let mut zw = zip::ZipWriter::new(file);
            let opts = zip::write::SimpleFileOptions::default()
                .compression_method(zip::CompressionMethod::Deflated);
            zw.start_file("yt-dlp.exe", opts).unwrap();
            zw.write_all(b"exe-bytes").unwrap();
            zw.start_file("_internal/dep.dll", opts).unwrap();
            zw.write_all(b"dll-bytes").unwrap();
            zw.start_file("../escape.txt", opts).unwrap();
            zw.write_all(b"nope").unwrap();
            zw.finish().unwrap();
        }

        extract_zip_to_dir(&zip_path, &dest).unwrap();
        assert_eq!(fs::read(dest.join("yt-dlp.exe")).unwrap(), b"exe-bytes");
        assert_eq!(
            fs::read(dest.join("_internal").join("dep.dll")).unwrap(),
            b"dll-bytes"
        );
        assert!(!base.join("escape.txt").exists());
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn classifies_terminal_vs_retryable_ytdlp_errors() {
        assert!(is_terminal_ytdlp_error("", true));
        for msg in [
            "ERROR: Private video",
            "ERROR: Video unavailable",
            "ERROR: This video has been removed by the uploader",
            "ERROR: Blocked it on copyright grounds",
            "ERROR: Video did not pass filter",
        ] {
            assert!(is_terminal_ytdlp_error(msg, false), "expected terminal: {msg}");
        }

        for msg in [
            "ERROR: unable to download video data: HTTP Error 403: Forbidden",
            "ERROR: [youtube] abc: Requested format is not available",
            "ERROR: [youtube] abc: Sign in to confirm you're not a bot",
            "ERROR: Sign in to confirm your age",
            "ERROR: login_required",
            "WARNING: Only images are available for download",
        ] {
            assert!(
                !is_terminal_ytdlp_error(msg, false),
                "expected retryable: {msg}"
            );
        }
    }

    #[test]
    fn builds_cookie_aware_ytdlp_attempt_order() {
        let anon = build_ytdlp_stream_attempts(false);
        assert_eq!(
            anon,
            vec![
                (false, YTDLP_FAST_EXTRACTOR_ARGS),
                (false, YTDLP_FALLBACK_EXTRACTOR_ARGS),
            ]
        );

        let authed = build_ytdlp_stream_attempts(true);
        assert_eq!(
            authed,
            vec![
                (false, YTDLP_FAST_EXTRACTOR_ARGS),
                (true, YTDLP_AUTH_FALLBACK_EXTRACTOR_ARGS),
                (true, YTDLP_FALLBACK_EXTRACTOR_ARGS),
            ]
        );
    }
}
