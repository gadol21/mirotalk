//! Studio-grade low-latency 48 kHz 10 ms Opus audio codec, stateful windowed-sinc sample-rate
//! conversion, pro multi-channel input extraction with transparent soft limiting, and native
//! Windows WASAPI capture/playback (Exclusive 24/32-bit Int & Float + low-latency RAW Shared fallback).

use crate::jitter::AudioJitterBuffer;
use crate::music::MusicMixer;
use crate::settings::InputChannelMode;
use anyhow::{Result, anyhow};
use opus1::{
    Application, Bandwidth, Bitrate, Channels, InbandFec, OpusDecoder, OpusEncoder, SampleRate,
};
use serde::{Deserialize, Serialize};
use std::f64::consts::PI;
use std::num::NonZeroU32;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use tokio::sync::mpsc;

pub const OPUS_SAMPLE_RATE: u32 = 48_000;
/// 10 ms at 48 kHz = 480 samples per channel.
pub const OPUS_FRAME_SAMPLES: usize = 480;
/// 160 kbps fullband mono constrained VBR: transparent studio quality for voice & instruments.
pub const OPUS_BITRATE_BPS: u32 = 160_000;
/// 256 kbps fullband stereo constrained VBR when Stereo input mode is chosen.
pub const OPUS_STEREO_BITRATE_BPS: u32 = 256_000;

/// Soft limiter threshold (-1.0 dBFS). Signals below this pass bit-identically untouched.
const LIMITER_THRESHOLD: f32 = 0.891_250_9;
/// Soft limiter absolute ceiling (-0.1 dBFS).
const LIMITER_CEILING: f32 = 0.988_553_1;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AudioDeviceInfo {
    pub id: String,
    pub name: String,
    pub is_default: bool,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum ActiveAudioMode {
    Exclusive,
    Shared,
    Inactive,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AudioStreamStatus {
    pub mode: ActiveAudioMode,
    /// True when Windows WASAPI RAW mode (`AUDCLNT_STREAMOPTIONS_RAW`) is active in Shared mode
    /// (bypassing OS Voice Clarity / AGC / noise-gating APOs). Always true in Exclusive mode.
    pub raw_mode: bool,
    pub sample_rate: u32,
    pub channels: u16,
    pub bits_per_sample: u16,
    pub valid_bits: u16,
    pub buffer_ms: f32,
    pub device_name: String,
}

/// Live capture telemetry sent to the UI HUD & Settings meter.
#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub struct MicMeterReading {
    /// Normalized 0.0..=1.0 bar fill mapped from -60 dBFS..0 dBFS peak.
    pub level: f32,
    /// Frame RMS level in dBFS (-96.0..=0.0).
    pub rms_db: f32,
    /// Frame peak level in dBFS (-96.0..=0.0).
    pub peak_db: f32,
    /// True if the -1 dBFS soft limiter engaged during this frame.
    pub limiting: bool,
    /// Active 1-based hardware input channel in Auto/single-channel mode, or 0 when mixing/stereo.
    pub active_channel: u16,
}

/// Live-updatable microphone processing controls (no stream restart required for gain/channel tweaks).
#[derive(Debug, Clone, Copy)]
pub struct CaptureControl {
    pub gain_db: f32,
    pub channel_mode: InputChannelMode,
}

impl Default for CaptureControl {
    fn default() -> Self {
        Self {
            gain_db: 0.0,
            channel_mode: InputChannelMode::Auto,
        }
    }
}

/// Pure-Rust Opus 10 ms encoder configured for studio-quality, minimum-delay music & voice lessons:
/// - `Application::RestrictedLowDelay` (CELT-only, removes 4 ms algorithmic lookahead)
/// - Fullband 48 kHz (`Bandwidth::Fullband`) at complexity 10, 24-bit LSB depth
/// - 160 kbps mono / 256 kbps stereo constrained VBR (avoids ~8% CBR coding penalty while keeping smooth pacing)
/// - DTX disabled (`set_dtx(false)`) so quiet sustained singing notes are never cut
/// - In-band FEC disabled (`InbandFec::Off`)
pub struct MusicOpusEncoder {
    encoder: OpusEncoder,
    channels: usize,
    out_buf: Vec<u8>,
}

impl MusicOpusEncoder {
    pub fn new() -> Result<Self> {
        Self::new_with_channels(Channels::Mono)
    }

    pub fn new_with_channels(channels: Channels) -> Result<Self> {
        let mut encoder = OpusEncoder::new(
            SampleRate::Hz48000,
            channels,
            Application::RestrictedLowDelay,
        )
        .map_err(|e| anyhow!("failed to create Opus encoder: {e:?}"))?;
        let bps = match channels {
            Channels::Mono => OPUS_BITRATE_BPS,
            Channels::Stereo => OPUS_STEREO_BITRATE_BPS,
        };
        encoder.set_bitrate(Bitrate::BitsPerSecond(
            NonZeroU32::new(bps).expect("non-zero bitrate"),
        ));
        encoder.set_vbr(true);
        encoder.set_vbr_constraint(true);
        let _ = encoder.set_complexity(10);
        encoder.set_bandwidth(Some(Bandwidth::Fullband));
        let _ = encoder.set_lsb_depth(24);
        encoder.set_dtx(false);
        encoder.set_inband_fec(InbandFec::Off);
        Ok(Self {
            encoder,
            channels: channels.count(),
            out_buf: vec![0u8; 4000],
        })
    }

    pub fn channels(&self) -> usize {
        self.channels
    }

    pub fn encode_10ms(&mut self, pcm_48k: &[f32]) -> Result<Vec<u8>> {
        let expected = OPUS_FRAME_SAMPLES * self.channels;
        if pcm_48k.len() != expected {
            return Err(anyhow!(
                "expected {} interleaved samples (10 ms @ 48 kHz, {} ch), got {}",
                expected,
                self.channels,
                pcm_48k.len()
            ));
        }
        let n = self
            .encoder
            .encode(pcm_48k, OPUS_FRAME_SAMPLES, &mut self.out_buf)
            .map_err(|e| anyhow!("Opus encode error: {e:?}"))?;
        Ok(self.out_buf[..n].to_vec())
    }
}

/// Pure-Rust Opus 48 kHz stereo decoder with built-in packet loss concealment (PLC).
pub struct MusicOpusDecoder {
    decoder: OpusDecoder,
    out_buf: Vec<f32>,
}

impl MusicOpusDecoder {
    pub fn new() -> Result<Self> {
        let decoder = OpusDecoder::new(SampleRate::Hz48000, Channels::Stereo)
            .map_err(|e| anyhow!("failed to create Opus decoder: {e:?}"))?;
        // Enough room for up to 60 ms stereo (2880 * 2) if a browser sends 20 ms or larger packets.
        Ok(Self {
            decoder,
            out_buf: vec![0.0f32; 2880 * 2],
        })
    }

    /// Decode an incoming Opus packet (or run PLC for 10 ms when `packet` is `None`).
    /// Returns interleaved 48 kHz stereo `f32` samples.
    pub fn decode_packet(&mut self, packet: Option<&[u8]>) -> Result<Vec<f32>> {
        let (input, frame_size) = match packet {
            Some(bytes) if !bytes.is_empty() => (bytes, 2880),
            _ => (&[][..], OPUS_FRAME_SAMPLES),
        };
        let samples_per_ch = self
            .decoder
            .decode(input, frame_size, &mut self.out_buf)
            .map_err(|e| anyhow!("Opus decode error: {e:?}"))?;
        Ok(self.out_buf[..samples_per_ch * 2].to_vec())
    }
}

/// Compute a normalized 0.0..=1.0 microphone meter value from PCM float samples.
pub fn rms_level(samples: &[f32]) -> f32 {
    if samples.is_empty() {
        return 0.0;
    }
    let sum_sq: f32 = samples.iter().map(|s| s * s).sum();
    let rms = (sum_sq / samples.len() as f32).sqrt();
    if rms <= 1e-5 {
        return 0.0;
    }
    let db = 20.0 * rms.log10();
    ((db + 50.0) / 50.0).clamp(0.0, 1.0)
}

/// Measure peak & RMS dBFS for a captured audio frame.
pub fn measure_mic_meter(
    samples: &[f32],
    limiting: bool,
    active_channel: u16,
) -> MicMeterReading {
    if samples.is_empty() {
        return MicMeterReading {
            level: 0.0,
            rms_db: -96.0,
            peak_db: -96.0,
            limiting: false,
            active_channel,
        };
    }
    let mut sum_sq = 0.0f32;
    let mut peak = 0.0f32;
    for &s in samples {
        let a = s.abs();
        if a > peak {
            peak = a;
        }
        sum_sq += s * s;
    }
    let rms = (sum_sq / samples.len() as f32).sqrt();
    let rms_db = if rms <= 1.585e-5 {
        -96.0
    } else {
        (20.0 * rms.log10()).clamp(-96.0, 0.0)
    };
    let peak_db = if peak <= 1.585e-5 {
        -96.0
    } else {
        (20.0 * peak.log10()).clamp(-96.0, 0.0)
    };
    let level = ((peak_db + 60.0) / 60.0).clamp(0.0, 1.0);
    MicMeterReading {
        level,
        rms_db,
        peak_db,
        limiting,
        active_channel,
    }
}

/// Stateful multi-channel audio extractor for pro audio interfaces.
///
/// Prevents the classic pro-interface bug where averaging `(Ch1 + 0 + ... + 0) / N` cuts volume
/// by -6 dB to -18 dB and injects noise from unused preamps.
pub struct ChannelExtractor {
    src_channels: usize,
    sample_rate: f32,
    env_energy: Vec<f32>,
    weights: Vec<f32>,
    target_weights: Vec<f32>,
    active_channel: u16,
}

impl ChannelExtractor {
    pub fn new(src_channels: usize, sample_rate: u32) -> Self {
        let ch = src_channels.max(1);
        let mut weights = vec![0.0f32; ch];
        weights[0] = 1.0;
        let target_weights = weights.clone();
        Self {
            src_channels: ch,
            sample_rate: sample_rate.max(8_000) as f32,
            env_energy: vec![0.0f32; ch],
            weights,
            target_weights,
            active_channel: 1,
        }
    }

    pub fn active_channel(&self) -> u16 {
        self.active_channel
    }

    /// Extract mono (`1 ch`) or stereo (`2 ch`, when `mode == InputChannelMode::Stereo`) frames
    /// from interleaved `src_channels` capture PCM.
    pub fn process(&mut self, input: &[f32], mode: InputChannelMode) -> Vec<f32> {
        let ch = self.src_channels;
        let frames = input.len() / ch;
        if frames == 0 {
            return Vec::new();
        }

        if mode == InputChannelMode::Stereo {
            self.active_channel = 0;
            let mut out = Vec::with_capacity(frames * 2);
            for frame in input.chunks_exact(ch) {
                let l = frame[0];
                let r = if ch >= 2 { frame[1] } else { frame[0] };
                out.push(l);
                out.push(r);
            }
            return out;
        }

        if ch == 1 {
            self.active_channel = 1;
            return input[..frames].to_vec();
        }

        match mode {
            InputChannelMode::Channel1 => {
                self.target_weights.fill(0.0);
                self.target_weights[0] = 1.0;
                self.active_channel = 1;
            }
            InputChannelMode::Channel2 => {
                self.target_weights.fill(0.0);
                self.target_weights[1] = 1.0;
                self.active_channel = 2;
            }
            InputChannelMode::Mix12 => {
                self.target_weights.fill(0.0);
                let g = std::f32::consts::FRAC_1_SQRT_2;
                self.target_weights[0] = g;
                self.target_weights[1] = g;
                self.active_channel = 0;
            }
            InputChannelMode::Auto => {
                let mut block_energy = vec![0.0f32; ch];
                for frame in input.chunks_exact(ch) {
                    for (c, &s) in frame.iter().enumerate() {
                        block_energy[c] += s * s;
                    }
                }
                let inv_frames = 1.0 / frames as f32;
                let dt = frames as f32 / self.sample_rate;
                // Smooth envelope (~120 ms time constant) so auto-routing never chatters.
                let alpha = 1.0 - (-dt / 0.12).exp();
                for c in 0..ch {
                    let e = block_energy[c] * inv_frames;
                    self.env_energy[c] += (e - self.env_energy[c]) * alpha;
                }

                // Find loudest and second-loudest channels.
                let mut best_idx = 0usize;
                let mut best_e = -1.0f32;
                let mut second_idx = 1usize;
                let mut second_e = -1.0f32;
                for (c, &e) in self.env_energy.iter().enumerate() {
                    if e > best_e {
                        second_idx = best_idx;
                        second_e = best_e;
                        best_idx = c;
                        best_e = e;
                    } else if e > second_e {
                        second_idx = c;
                        second_e = e;
                    }
                }

                // -60 dBFS energy threshold (rms = 0.001).
                const NOISE_FLOOR_ENERGY: f32 = 1e-6;
                // 12 dB power ratio (16x energy) => single active microphone channel.
                const DOMINANCE_RATIO: f32 = 16.0;

                if best_e > NOISE_FLOOR_ENERGY {
                    if second_e <= NOISE_FLOOR_ENERGY || best_e >= second_e * DOMINANCE_RATIO {
                        self.target_weights.fill(0.0);
                        self.target_weights[best_idx] = 1.0;
                        self.active_channel = (best_idx + 1) as u16;
                    } else {
                        self.target_weights.fill(0.0);
                        let g = std::f32::consts::FRAC_1_SQRT_2;
                        self.target_weights[best_idx] = g;
                        self.target_weights[second_idx] = g;
                        self.active_channel = 0;
                    }
                }
            }
            InputChannelMode::Stereo => unreachable!(),
        }

        // Smooth 10 ms weight transitions per sample to guarantee click-free routing switches.
        let smooth = 1.0 - (-1.0f32 / (0.010 * self.sample_rate)).exp();
        let mut out = Vec::with_capacity(frames);
        for frame in input.chunks_exact(ch) {
            let mut sum = 0.0f32;
            for c in 0..ch {
                self.weights[c] += (self.target_weights[c] - self.weights[c]) * smooth;
                sum += frame[c] * self.weights[c];
            }
            out.push(sum);
        }
        out
    }
}

/// Click-free digital microphone input gain with a transparent `-1 dBFS` true-peak soft limiter.
///
/// Signals below `-1 dBFS` pass bit-identically untouched; peaks above `-1 dBFS` saturate smoothly
/// via a C¹-continuous `tanh` knee bounded below `-0.1 dBFS`, preventing harsh Opus clipping.
pub struct MicGainLimiter {
    current_gain: f32,
    smooth_coeff: f32,
}

impl MicGainLimiter {
    pub fn new(initial_gain_db: f32, sample_rate: u32) -> Self {
        let initial_gain = db_to_linear(initial_gain_db);
        let smooth_coeff = 1.0 - (-1.0f32 / (0.005 * sample_rate.max(8_000) as f32)).exp();
        Self {
            current_gain: initial_gain,
            smooth_coeff,
        }
    }

    /// Apply smoothed gain and soft limiting in-place to interleaved `samples` (`channels` = 1 or 2).
    /// Returns `true` if the soft limiter engaged on any sample in this block.
    pub fn process_in_place(&mut self, samples: &mut [f32], channels: usize, gain_db: f32) -> bool {
        let target = db_to_linear(gain_db);
        let span = LIMITER_CEILING - LIMITER_THRESHOLD;
        let mut limiting = false;
        let ch = channels.max(1);

        for frame in samples.chunks_exact_mut(ch) {
            self.current_gain += (target - self.current_gain) * self.smooth_coeff;
            let g = self.current_gain;
            for s in frame.iter_mut() {
                let x = *s * g;
                let ax = x.abs();
                if ax <= LIMITER_THRESHOLD {
                    *s = x;
                } else {
                    limiting = true;
                    *s = x.signum()
                        * (LIMITER_THRESHOLD + span * ((ax - LIMITER_THRESHOLD) / span).tanh());
                }
            }
        }
        limiting
    }
}

#[inline]
pub fn db_to_linear(db: f32) -> f32 {
    if !db.is_finite() {
        return 1.0;
    }
    10.0f32.powf(db.clamp(-24.0, 24.0) / 20.0)
}

/// Stateful, phase-continuous, polyphase Blackman-Harris windowed-sinc streaming resampler.
///
/// Eliminates the phase resets, packet-boundary clicks, treble roll-off, and ultrasonic aliasing
/// of stateless linear interpolation for any hardware sample rate (44.1 / 48 / 88.2 / 96 / 192 kHz).
pub struct SincResampler {
    src_rate: u32,
    dst_rate: u32,
    channels: usize,
    ratio: f64,
    half_taps: usize,
    taps: usize,
    num_phases: usize,
    /// Flattened `(num_phases + 1) * taps` polyphase FIR kernel table.
    table: Vec<f32>,
    /// Interleaved frame ring buffer carrying `half_taps` frames of lookback/lookahead state.
    history: Vec<f32>,
    /// Continuous fractional read index in `history` frames.
    pos: f64,
}

impl SincResampler {
    pub fn new(src_rate: u32, dst_rate: u32, channels: usize) -> Self {
        let channels = channels.max(1);
        let src_rate = src_rate.max(1);
        let dst_rate = dst_rate.max(1);
        let ratio = src_rate as f64 / dst_rate as f64;

        if src_rate == dst_rate {
            return Self {
                src_rate,
                dst_rate,
                channels,
                ratio: 1.0,
                half_taps: 0,
                taps: 0,
                num_phases: 0,
                table: Vec::new(),
                history: Vec::new(),
                pos: 0.0,
            };
        }

        // Scale half-width when downsampling (e.g. 96/192 -> 48 kHz) to maintain a sharp anti-aliasing slope.
        let half_taps = if ratio > 1.0 {
            ((24.0 * ratio).ceil() as usize).clamp(24, 96)
        } else {
            24
        };
        let taps = half_taps * 2;
        let num_phases = 256usize;
        // Cutoff below Nyquist of the lower rate to suppress imaging and aliasing by ~90 dB.
        let fc = if ratio > 1.0 { 0.45 / ratio } else { 0.45 };

        let mut table = vec![0.0f32; (num_phases + 1) * taps];
        for p in 0..=num_phases {
            let frac = p as f64 / num_phases as f64;
            let row = &mut table[p * taps..(p + 1) * taps];
            let mut sum = 0.0f64;
            for k in 0..taps {
                let j = k as isize - (half_taps as isize - 1);
                let d = j as f64 - frac;
                let u = (d + half_taps as f64) / (2.0 * half_taps as f64);
                let w = if (0.0..=1.0).contains(&u) {
                    // 4-term Blackman-Harris window (-92 dB sidelobes).
                    0.35875 - 0.48829 * (2.0 * PI * u).cos() + 0.14128 * (4.0 * PI * u).cos()
                        - 0.01168 * (6.0 * PI * u).cos()
                } else {
                    0.0
                };
                let x = 2.0 * fc * d;
                let sinc = if x.abs() < 1e-12 {
                    1.0
                } else {
                    let px = PI * x;
                    px.sin() / px
                };
                let v = sinc * w;
                row[k] = v as f32;
                sum += v;
            }
            if sum.abs() > 1e-12 {
                let inv = (1.0 / sum) as f32;
                for v in row.iter_mut() {
                    *v *= inv;
                }
            }
        }

        // Prefill `half_taps` zero frames so `pos` starts safely aligned inside `history`.
        let history = vec![0.0f32; half_taps * channels];
        Self {
            src_rate,
            dst_rate,
            channels,
            ratio,
            half_taps,
            taps,
            num_phases,
            table,
            history,
            pos: half_taps as f64,
        }
    }

    pub fn is_passthrough(&self) -> bool {
        self.src_rate == self.dst_rate
    }

    /// Resample an interleaved chunk (`frames * channels` samples) while preserving exact phase
    /// and filter history across arbitrary packet boundaries.
    pub fn process(&mut self, input: &[f32]) -> Vec<f32> {
        if input.is_empty() {
            return Vec::new();
        }
        if self.is_passthrough() {
            return input.to_vec();
        }

        self.history.extend_from_slice(input);
        let total_frames = self.history.len() / self.channels;
        let est_out = ((input.len() / self.channels) as f64 / self.ratio).ceil() as usize + 4;
        let mut out = Vec::with_capacity(est_out * self.channels);

        let taps = self.taps;
        let half_taps = self.half_taps;
        let ch = self.channels;
        let num_phases_f = self.num_phases as f64;

        while (self.pos.floor() as usize) + half_taps < total_frames {
            let center = self.pos.floor() as usize;
            let frac = self.pos - center as f64;
            let phase_pos = frac * num_phases_f;
            let p0 = (phase_pos.floor() as usize).min(self.num_phases - 1);
            let p_frac = (phase_pos - p0 as f64) as f32;

            let row0 = &self.table[p0 * taps..(p0 + 1) * taps];
            let row1 = &self.table[(p0 + 1) * taps..(p0 + 2) * taps];
            let start_frame = center - (half_taps - 1);

            if ch == 1 {
                let mut acc = 0.0f32;
                let slice = &self.history[start_frame..start_frame + taps];
                for k in 0..taps {
                    let w = row0[k] + (row1[k] - row0[k]) * p_frac;
                    acc += slice[k] * w;
                }
                out.push(acc);
            } else if ch == 2 {
                let mut acc_l = 0.0f32;
                let mut acc_r = 0.0f32;
                let base = start_frame * 2;
                for k in 0..taps {
                    let w = row0[k] + (row1[k] - row0[k]) * p_frac;
                    acc_l += self.history[base + k * 2] * w;
                    acc_r += self.history[base + k * 2 + 1] * w;
                }
                out.push(acc_l);
                out.push(acc_r);
            } else {
                for c in 0..ch {
                    let mut acc = 0.0f32;
                    for k in 0..taps {
                        let w = row0[k] + (row1[k] - row0[k]) * p_frac;
                        acc += self.history[(start_frame + k) * ch + c] * w;
                    }
                    out.push(acc);
                }
            }

            self.pos += self.ratio;
        }

        let keep_from = (self.pos.floor() as usize)
            .saturating_sub(half_taps - 1)
            .min(total_frames);
        if keep_from > 0 {
            self.history.drain(..keep_from * ch);
            self.pos -= keep_from as f64;
        }

        out
    }
}

/// Map interleaved stereo `f32` samples into `dst_channels` with output gain applied.
pub fn map_stereo_to_output_channels(
    input_stereo: &[f32],
    dst_channels: usize,
    gain: f32,
) -> Vec<f32> {
    if input_stereo.is_empty() || dst_channels == 0 {
        return Vec::new();
    }
    let frames = input_stereo.len() / 2;
    let mut out = Vec::with_capacity(frames * dst_channels);
    for frame in input_stereo.chunks_exact(2) {
        let lg = (frame[0] * gain).clamp(-1.0, 1.0);
        let rg = (frame[1] * gain).clamp(-1.0, 1.0);
        match dst_channels {
            1 => out.push((lg + rg) * 0.5),
            2 => {
                out.push(lg);
                out.push(rg);
            }
            n => {
                out.push(lg);
                out.push(rg);
                out.extend(std::iter::repeat_n(0.0, n - 2));
            }
        }
    }
    out
}

pub struct AudioCaptureHandle {
    stop: Arc<AtomicBool>,
    join: Option<std::thread::JoinHandle<()>>,
    pub status: AudioStreamStatus,
}

impl AudioCaptureHandle {
    pub fn stop(&self) {
        self.stop.store(true, Ordering::SeqCst);
    }
}

impl Drop for AudioCaptureHandle {
    fn drop(&mut self) {
        self.stop();
        if let Some(handle) = self.join.take() {
            let _ = handle.join();
        }
    }
}

pub struct AudioPlaybackHandle {
    stop: Arc<AtomicBool>,
    join: Option<std::thread::JoinHandle<()>>,
    pub status: AudioStreamStatus,
}

impl AudioPlaybackHandle {
    pub fn stop(&self) {
        self.stop.store(true, Ordering::SeqCst);
    }
}

impl Drop for AudioPlaybackHandle {
    fn drop(&mut self) {
        self.stop();
        if let Some(handle) = self.join.take() {
            let _ = handle.join();
        }
    }
}

#[cfg(target_os = "windows")]
mod platform {
    use super::*;
    use std::collections::VecDeque;
    use std::ffi::c_void;
    use tracing::{debug, info, warn};
    use wasapi::{
        AudioClient, AudioClientProperties, Device, DeviceEnumerator, Direction, SampleType,
        StreamCategory, StreamMode, StreamOption, TimingMode, WaveFormat, calculate_period_100ns,
    };

    #[link(name = "avrt")]
    unsafe extern "system" {
        fn AvSetMmThreadCharacteristicsW(task_name: *const u16, task_index: *mut u32)
            -> *mut c_void;
        fn AvRevertMmThreadCharacteristics(avrt_handle: *mut c_void) -> i32;
    }

    /// RAII guard boosting an audio thread to Windows MMCSS `"Pro Audio"` real-time priority.
    struct MmcssGuard(*mut c_void);

    impl MmcssGuard {
        fn enter_pro_audio() -> Self {
            let name: Vec<u16> = "Pro Audio\0".encode_utf16().collect();
            let mut task_idx: u32 = 0;
            let handle = unsafe { AvSetMmThreadCharacteristicsW(name.as_ptr(), &mut task_idx) };
            Self(handle)
        }
    }

    impl Drop for MmcssGuard {
        fn drop(&mut self) {
            if !self.0.is_null() {
                unsafe {
                    let _ = AvRevertMmThreadCharacteristics(self.0);
                }
            }
        }
    }

    pub fn list_input_devices() -> Vec<AudioDeviceInfo> {
        list_devices(Direction::Capture)
    }

    pub fn list_output_devices() -> Vec<AudioDeviceInfo> {
        list_devices(Direction::Render)
    }

    fn list_devices(direction: Direction) -> Vec<AudioDeviceInfo> {
        let _ = wasapi::initialize_mta();
        let Ok(enumerator) = DeviceEnumerator::new() else {
            return Vec::new();
        };
        let default_id = enumerator
            .get_default_device(direction)
            .ok()
            .and_then(|d| d.get_id().ok());
        let Ok(collection) = enumerator.get_device_collection(direction) else {
            return Vec::new();
        };
        let count = collection.get_nbr_devices().unwrap_or(0);
        let mut out = Vec::with_capacity(count as usize);
        for idx in 0..count {
            if let Ok(dev) = collection.get_device_at_index(idx)
                && let (Ok(id), Ok(name)) = (dev.get_id(), dev.get_friendlyname())
            {
                let is_default = default_id.as_deref() == Some(id.as_str());
                out.push(AudioDeviceInfo {
                    id,
                    name,
                    is_default,
                });
            }
        }
        out
    }

    fn resolve_device(direction: Direction, device_id: Option<&str>) -> Result<Device> {
        let enumerator = DeviceEnumerator::new().map_err(|e| anyhow!("WASAPI enumerator: {e}"))?;
        if let Some(id) = device_id
            && !id.is_empty()
            && let Ok(dev) = enumerator.get_device(id)
        {
            return Ok(dev);
        }
        enumerator
            .get_default_device(direction)
            .map_err(|e| anyhow!("No default WASAPI {direction:?} device: {e}"))
    }

    fn push_unique_format(list: &mut Vec<WaveFormat>, fmt: WaveFormat) {
        if !list.iter().any(|existing| existing == &fmt) {
            list.push(fmt);
        }
    }

    fn build_exclusive_candidates(
        device: &Device,
        mix: &WaveFormat,
        desired_channels: usize,
    ) -> Vec<WaveFormat> {
        let dev_fmt = device.get_device_format().ok();
        let mix_rate = mix.get_samplespersec() as usize;
        let mix_ch = mix.get_nchannels() as usize;

        let mut channel_counts = Vec::new();
        for ch in [
            mix_ch,
            dev_fmt.as_ref().map(|f| f.get_nchannels() as usize).unwrap_or(0),
            2,
            desired_channels,
        ] {
            if ch > 0 && !channel_counts.contains(&ch) {
                channel_counts.push(ch);
            }
        }

        // Pro audio interfaces overwhelmingly require 24-in-32 Int, 24-bit packed Int, or 32-bit Int
        // in WASAPI Exclusive mode (rarely 32-bit Float). Try 48 kHz first to avoid resampling.
        let bit_specs = [
            (32, 24, SampleType::Int),
            (24, 24, SampleType::Int),
            (32, 32, SampleType::Int),
            (32, 32, SampleType::Float),
            (16, 16, SampleType::Int),
        ];

        let mut candidates = Vec::new();

        // 1. Prefer 48 kHz (native Opus rate) across native/stereo/mono channel counts.
        for &ch in &channel_counts {
            for (store, valid, stype) in bit_specs {
                push_unique_format(
                    &mut candidates,
                    WaveFormat::new(store, valid, stype, OPUS_SAMPLE_RATE as usize, ch, None),
                );
            }
        }

        // 2. Try Windows's configured device format verbatim (handles clock-locked 44.1 / 96 / 192 kHz cards).
        if let Some(df) = dev_fmt {
            push_unique_format(&mut candidates, df);
        }

        // 3. Fall back to the interface's mix sample rate across pro bit depths.
        if mix_rate != OPUS_SAMPLE_RATE as usize && mix_rate > 0 {
            for &ch in &channel_counts {
                for (store, valid, stype) in bit_specs {
                    push_unique_format(
                        &mut candidates,
                        WaveFormat::new(store, valid, stype, mix_rate, ch, None),
                    );
                }
            }
        }

        candidates
    }

    fn try_init_exclusive_with_period(
        device: &Device,
        fmt: &WaveFormat,
        direction: Direction,
        desired_period_hns: i64,
    ) -> Option<(AudioClient, f32)> {
        let mut client = device.get_iaudioclient().ok()?;
        let aligned_hns = client
            .calculate_aligned_period_near(desired_period_hns, Some(128), fmt)
            .or_else(|_| client.calculate_aligned_period_near(desired_period_hns, None, fmt))
            .unwrap_or(desired_period_hns);

        let mode = StreamMode::EventsExclusive {
            period_hns: aligned_hns,
        };
        match client.initialize_client(fmt, direction, mode, None) {
            Ok(()) => {
                let buffer_ms = client
                    .get_buffer_size()
                    .map(|f| f as f32 * 1000.0 / fmt.get_samplespersec() as f32)
                    .unwrap_or(aligned_hns as f32 / 10_000.0);
                Some((client, buffer_ms))
            }
            Err(err) => {
                let err_str = format!("{err:?}").to_ascii_lowercase();
                // Microsoft WASAPI protocol for AUDCLNT_E_BUFFER_SIZE_NOT_ALIGNED (0x88890019):
                // read the driver-aligned frame count via GetBufferSize(), recreate IAudioClient, and retry.
                if err_str.contains("88890019")
                    && let Ok(aligned_frames) = client.get_buffer_size()
                    && aligned_frames > 0
                {
                    let retry_hns = calculate_period_100ns(
                        aligned_frames as i64,
                        fmt.get_samplespersec() as i64,
                    );
                    if let Ok(mut retry_client) = device.get_iaudioclient() {
                        let retry_mode = StreamMode::EventsExclusive {
                            period_hns: retry_hns,
                        };
                        if retry_client
                            .initialize_client(fmt, direction, retry_mode, None)
                            .is_ok()
                        {
                            let buffer_ms =
                                aligned_frames as f32 * 1000.0 / fmt.get_samplespersec() as f32;
                            return Some((retry_client, buffer_ms));
                        }
                    }
                }
                debug!(
                    "WASAPI Exclusive init failed for {} (period {} hns): {}",
                    fmt, aligned_hns, err
                );
                None
            }
        }
    }

    fn try_open_shared_client(
        device: &Device,
        direction: Direction,
        request_raw: bool,
    ) -> Result<(AudioClient, WaveFormat, bool, f32)> {
        let apply_props = |client: &AudioClient| -> Result<()> {
            let mut props = AudioClientProperties::new().set_category(StreamCategory::Media);
            if request_raw {
                props = props.set_option(StreamOption::Raw);
            }
            client
                .set_properties(props)
                .map_err(|e| anyhow!("SetClientProperties(raw={request_raw}) failed: {e}"))
        };

        let mut client = device
            .get_iaudioclient()
            .map_err(|e| anyhow!("get_iaudioclient failed: {e}"))?;
        if request_raw {
            apply_props(&client)?;
        } else {
            let _ = apply_props(&client);
        }

        let mix = client
            .get_mixformat()
            .map_err(|e| anyhow!("get_mixformat failed: {e}"))?;
        let (def_period, min_period) = client.get_device_period().unwrap_or((100_000, 30_000));

        // 1. Try Windows 10/11 IAudioClient3 low-latency Shared mode (~2.7-5 ms without locking device).
        if let Ok(periods) = client.get_shared_mode_engine_period(&mix)
            && periods.min > 0
            && periods.min < periods.default
        {
            let rate = mix.get_samplespersec().max(8_000);
            // Target at least ~2.67 ms (128 frames @ 48 kHz) aligned to fundamental period for stability.
            let min_stable = (rate / 375).max(periods.min);
            let fund = periods.fundamental.max(1);
            let aligned = min_stable.div_ceil(fund) * fund;
            let chosen = aligned.clamp(periods.min, periods.default);
            if client
                .initialize_shared_audio_stream(&mix, TimingMode::Events, chosen)
                .is_ok()
            {
                let buffer_ms = chosen as f32 * 1000.0 / rate as f32;
                return Ok((client, mix, request_raw, buffer_ms));
            }
            // Recreate client after a failed IAudioClient3 attempt.
            client = device
                .get_iaudioclient()
                .map_err(|e| anyhow!("get_iaudioclient retry failed: {e}"))?;
            if request_raw {
                apply_props(&client)?;
            } else {
                let _ = apply_props(&client);
            }
        }

        // 2. Standard event-driven Shared mode using exact engine mix format (zero Windows SRC).
        let period = def_period.max(min_period);
        let mode = StreamMode::EventsShared {
            autoconvert: false,
            buffer_duration_hns: period,
        };
        if client.initialize_client(&mix, direction, mode, None).is_ok() {
            let buffer_ms = period as f32 / 10_000.0;
            return Ok((client, mix, request_raw, buffer_ms));
        }

        // 3. Fallback with 32-bit Float autoconvert if mix subformat was unusual.
        let mut fallback_client = device
            .get_iaudioclient()
            .map_err(|e| anyhow!("get_iaudioclient fallback failed: {e}"))?;
        if request_raw {
            apply_props(&fallback_client)?;
        } else {
            let _ = apply_props(&fallback_client);
        }
        let shared_fmt = WaveFormat::new(
            32,
            32,
            SampleType::Float,
            mix.get_samplespersec() as usize,
            mix.get_nchannels() as usize,
            None,
        );
        let autoconvert_mode = StreamMode::EventsShared {
            autoconvert: true,
            buffer_duration_hns: period,
        };
        fallback_client
            .initialize_client(&shared_fmt, direction, autoconvert_mode, None)
            .map_err(|e| anyhow!("WASAPI shared initialize_client failed: {e}"))?;
        let buffer_ms = period as f32 / 10_000.0;
        Ok((fallback_client, shared_fmt, request_raw, buffer_ms))
    }

    fn open_low_latency_client(
        device: &Device,
        direction: Direction,
        prefer_exclusive: bool,
        desired_channels: usize,
    ) -> Result<(AudioClient, WaveFormat, ActiveAudioMode, bool, f32, String)> {
        let device_name = device
            .get_friendlyname()
            .unwrap_or_else(|_| "Audio Device".to_string());
        let probe_client = device
            .get_iaudioclient()
            .map_err(|e| anyhow!("get_iaudioclient failed: {e}"))?;
        let (def_period, min_period) = probe_client
            .get_device_period()
            .unwrap_or((100_000, 30_000));
        let mix = probe_client
            .get_mixformat()
            .map_err(|e| anyhow!("get_mixformat failed: {e}"))?;

        if prefer_exclusive {
            let candidates = build_exclusive_candidates(device, &mix, desired_channels);
            for candidate in candidates {
                let Ok(fmt) = probe_client.is_supported_exclusive_with_quirks(&candidate) else {
                    continue;
                };
                // Try low-latency (~3 ms) period first, then driver default period (~10 ms).
                let target_periods = [min_period.max(30_000), def_period.max(min_period)];
                for &period_hns in &target_periods {
                    if let Some((client, buffer_ms)) =
                        try_init_exclusive_with_period(device, &fmt, direction, period_hns)
                    {
                        info!(
                            "Opened WASAPI {:?} '{}' in EXCLUSIVE mode ({}, {:.1} ms buffer)",
                            direction, device_name, fmt, buffer_ms
                        );
                        return Ok((
                            client,
                            fmt,
                            ActiveAudioMode::Exclusive,
                            true,
                            buffer_ms,
                            device_name,
                        ));
                    }
                }
            }
            warn!(
                "WASAPI Exclusive mode unavailable on {:?} '{}' (mix: {}); falling back to RAW Shared mode",
                direction, device_name, mix
            );
        }

        // Try RAW Shared mode first (bypasses Windows Audio Enhancements / Voice Clarity APOs).
        let (client, fmt, raw_mode, buffer_ms) =
            match try_open_shared_client(device, direction, true) {
                Ok(v) => v,
                Err(err) => {
                    debug!(
                        "WASAPI RAW Shared unavailable on {:?} '{}' ({}); retrying standard Shared",
                        direction, device_name, err
                    );
                    try_open_shared_client(device, direction, false)?
                }
            };

        info!(
            "Opened WASAPI {:?} '{}' in SHARED{} mode ({}, {:.1} ms period)",
            direction,
            device_name,
            if raw_mode { " RAW" } else { "" },
            fmt,
            buffer_ms
        );
        Ok((
            client,
            fmt,
            ActiveAudioMode::Shared,
            raw_mode,
            buffer_ms,
            device_name,
        ))
    }

    fn bytes_to_f32(raw: &[u8], sample_type: SampleType, bits: u16) -> Vec<f32> {
        match (sample_type, bits) {
            (SampleType::Float, 32) => raw
                .chunks_exact(4)
                .map(|c| f32::from_le_bytes([c[0], c[1], c[2], c[3]]))
                .collect(),
            (SampleType::Int, 16) => raw
                .chunks_exact(2)
                .map(|c| i16::from_le_bytes([c[0], c[1]]) as f32 / 32768.0)
                .collect(),
            (SampleType::Int, 24) => raw
                .chunks_exact(3)
                .map(|c| {
                    let v = ((c[0] as i32) | ((c[1] as i32) << 8) | ((c[2] as i8 as i32) << 16))
                        as f32;
                    v / 8_388_608.0
                })
                .collect(),
            (SampleType::Int, 32) => raw
                .chunks_exact(4)
                .map(|c| i32::from_le_bytes([c[0], c[1], c[2], c[3]]) as f32 / 2_147_483_648.0)
                .collect(),
            _ => Vec::new(),
        }
    }

    fn f32_to_bytes(samples: &[f32], sample_type: SampleType, bits: u16, valid_bits: u16) -> Vec<u8> {
        match (sample_type, bits) {
            (SampleType::Float, 32) => {
                let mut out = Vec::with_capacity(samples.len() * 4);
                for &s in samples {
                    out.extend_from_slice(&s.clamp(-1.0, 1.0).to_le_bytes());
                }
                out
            }
            (SampleType::Int, 16) => {
                let mut out = Vec::with_capacity(samples.len() * 2);
                for &s in samples {
                    let v = (s.clamp(-1.0, 1.0) * 32767.0).round() as i16;
                    out.extend_from_slice(&v.to_le_bytes());
                }
                out
            }
            (SampleType::Int, 24) => {
                let mut out = Vec::with_capacity(samples.len() * 3);
                for &s in samples {
                    let v = (s.clamp(-1.0, 1.0) * 8_388_607.0).round() as i32;
                    let b = v.to_le_bytes();
                    out.extend_from_slice(&b[0..3]);
                }
                out
            }
            (SampleType::Int, 32) => {
                let mut out = Vec::with_capacity(samples.len() * 4);
                let mask: i32 = if valid_bits == 24 { !0xFF } else { !0 };
                for &s in samples {
                    let v = ((s.clamp(-1.0, 1.0) * 2_147_483_647.0).round() as i32) & mask;
                    out.extend_from_slice(&v.to_le_bytes());
                }
                out
            }
            _ => Vec::new(),
        }
    }

    pub fn start_capture(
        device_id: Option<String>,
        prefer_exclusive: bool,
        muted: Arc<AtomicBool>,
        control: Arc<Mutex<CaptureControl>>,
        music: Arc<MusicMixer>,
        opus_tx: mpsc::UnboundedSender<Vec<u8>>,
        level_tx: mpsc::UnboundedSender<MicMeterReading>,
    ) -> Result<AudioCaptureHandle> {
        let stop = Arc::new(AtomicBool::new(false));
        let stop_thread = stop.clone();
        let (init_tx, init_rx) = std::sync::mpsc::channel::<Result<AudioStreamStatus>>();

        let join = std::thread::Builder::new()
            .name("wasapi-capture".into())
            .spawn(move || {
                let _mmcss = MmcssGuard::enter_pro_audio();
                let _ = wasapi::initialize_mta();

                let initial_ctrl = control.lock().map(|c| *c).unwrap_or_default();
                let stereo_encode = initial_ctrl.channel_mode.is_stereo();
                let desired_ch = if stereo_encode { 2 } else { 1 };

                let res = (|| -> Result<(AudioClient, WaveFormat, AudioStreamStatus)> {
                    let dev = resolve_device(Direction::Capture, device_id.as_deref())?;
                    let (client, fmt, mode, raw_mode, buffer_ms, device_name) =
                        open_low_latency_client(&dev, Direction::Capture, prefer_exclusive, desired_ch)?;
                    let status = AudioStreamStatus {
                        mode,
                        raw_mode,
                        sample_rate: fmt.get_samplespersec(),
                        channels: fmt.get_nchannels(),
                        bits_per_sample: fmt.get_bitspersample(),
                        valid_bits: fmt.get_validbitspersample(),
                        buffer_ms,
                        device_name,
                    };
                    Ok((client, fmt, status))
                })();

                let (client, fmt, _status) = match res {
                    Ok(v) => {
                        let _ = init_tx.send(Ok(v.2.clone()));
                        v
                    }
                    Err(e) => {
                        let _ = init_tx.send(Err(e));
                        return;
                    }
                };

                let Ok(event) = client.set_get_eventhandle() else {
                    return;
                };
                let Ok(capture_client) = client.get_audiocaptureclient() else {
                    return;
                };
                if client.start_stream().is_err() {
                    return;
                }

                let opus_channels = if stereo_encode {
                    Channels::Stereo
                } else {
                    Channels::Mono
                };
                let Ok(mut encoder) = MusicOpusEncoder::new_with_channels(opus_channels) else {
                    return;
                };
                let out_ch = encoder.channels();
                let frame_samples = OPUS_FRAME_SAMPLES * out_ch;

                let sample_type = fmt.get_subformat().unwrap_or(SampleType::Float);
                let bits = fmt.get_bitspersample();
                let rate = fmt.get_samplespersec();
                let src_channels = fmt.get_nchannels() as usize;

                let mut extractor = ChannelExtractor::new(src_channels, rate);
                let mut resampler = SincResampler::new(rate, OPUS_SAMPLE_RATE, out_ch);
                let mut gain_limiter = MicGainLimiter::new(initial_ctrl.gain_db, OPUS_SAMPLE_RATE);

                let mut raw_queue: VecDeque<u8> = VecDeque::with_capacity(32768);
                let mut pcm_48k_accum: Vec<f32> = Vec::with_capacity(frame_samples * 4);
                let mut meter_tick: u8 = 0;

                while !stop_thread.load(Ordering::Relaxed) {
                    if event.wait_for_event(50).is_err() {
                        continue;
                    }
                    // Drain ALL queued capture packets on every wakeup (prevents Shared-mode buffer overflows).
                    loop {
                        match capture_client.get_next_packet_size() {
                            Ok(Some(0)) => break,
                            Ok(Some(_)) => {
                                if capture_client.read_from_device_to_deque(&mut raw_queue).is_err()
                                {
                                    break;
                                }
                            }
                            Ok(None) => {
                                // Exclusive mode: GetNextPacketSize is unsupported; read one period per event.
                                let _ = capture_client.read_from_device_to_deque(&mut raw_queue);
                                break;
                            }
                            Err(_) => break,
                        }
                    }
                    if raw_queue.is_empty() {
                        continue;
                    }

                    let ctrl = control.lock().map(|c| *c).unwrap_or(initial_ctrl);
                    // Keep channel count fixed for the active encoder; live-switch among mono modes seamlessly.
                    let active_mode = if stereo_encode {
                        InputChannelMode::Stereo
                    } else if ctrl.channel_mode.is_stereo() {
                        InputChannelMode::Auto
                    } else {
                        ctrl.channel_mode
                    };

                    let raw: Vec<u8> = raw_queue.drain(..).collect();
                    let floats = bytes_to_f32(&raw, sample_type, bits);
                    let extracted = extractor.process(&floats, active_mode);
                    let pcm_48k = resampler.process(&extracted);
                    pcm_48k_accum.extend_from_slice(&pcm_48k);

                    while pcm_48k_accum.len() >= frame_samples {
                        let mut frame: Vec<f32> = pcm_48k_accum.drain(..frame_samples).collect();
                        let limiting = if muted.load(Ordering::Relaxed) {
                            frame.fill(0.0);
                            false
                        } else {
                            gain_limiter.process_in_place(&mut frame, out_ch, ctrl.gain_db)
                        };
                        meter_tick = meter_tick.wrapping_add(1);
                        if meter_tick % 4 == 0 {
                            let reading =
                                measure_mic_meter(&frame, limiting, extractor.active_channel());
                            let _ = level_tx.send(reading);
                        }
                        // Mix backing track after mic mute & metering so muting the mic never mutes the music
                        // and the mic meter reflects only the instructor's microphone.
                        music.mix_into_capture(&mut frame, out_ch);
                        if let Ok(encoded) = encoder.encode_10ms(&frame) {
                            if opus_tx.send(encoded).is_err() {
                                stop_thread.store(true, Ordering::Relaxed);
                                break;
                            }
                        }
                    }
                }
                let _ = client.stop_stream();
            })?;

        let status = init_rx
            .recv()
            .map_err(|_| anyhow!("WASAPI capture thread exited during init"))??;
        Ok(AudioCaptureHandle {
            stop,
            join: Some(join),
            status,
        })
    }

    pub fn start_playback(
        device_id: Option<String>,
        prefer_exclusive: bool,
        volume: Arc<Mutex<f32>>,
        jitter: Arc<Mutex<AudioJitterBuffer>>,
        music: Arc<MusicMixer>,
    ) -> Result<AudioPlaybackHandle> {
        let stop = Arc::new(AtomicBool::new(false));
        let stop_thread = stop.clone();
        let (init_tx, init_rx) = std::sync::mpsc::channel::<Result<AudioStreamStatus>>();

        let join = std::thread::Builder::new()
            .name("wasapi-playback".into())
            .spawn(move || {
                let _mmcss = MmcssGuard::enter_pro_audio();
                let _ = wasapi::initialize_mta();
                let res = (|| -> Result<(AudioClient, WaveFormat, AudioStreamStatus)> {
                    let dev = resolve_device(Direction::Render, device_id.as_deref())?;
                    let (client, fmt, mode, raw_mode, buffer_ms, device_name) =
                        open_low_latency_client(&dev, Direction::Render, prefer_exclusive, 2)?;
                    let status = AudioStreamStatus {
                        mode,
                        raw_mode,
                        sample_rate: fmt.get_samplespersec(),
                        channels: fmt.get_nchannels(),
                        bits_per_sample: fmt.get_bitspersample(),
                        valid_bits: fmt.get_validbitspersample(),
                        buffer_ms,
                        device_name,
                    };
                    Ok((client, fmt, status))
                })();

                let (client, fmt, status) = match res {
                    Ok(v) => {
                        let _ = init_tx.send(Ok(v.2.clone()));
                        v
                    }
                    Err(e) => {
                        let _ = init_tx.send(Err(e));
                        return;
                    }
                };

                let Ok(event) = client.set_get_eventhandle() else {
                    return;
                };
                let Ok(render_client) = client.get_audiorenderclient() else {
                    return;
                };
                let Ok(buffer_frames) = client.get_buffer_size() else {
                    return;
                };
                let Ok(mut decoder) = MusicOpusDecoder::new() else {
                    return;
                };

                let sample_type = fmt.get_subformat().unwrap_or(SampleType::Float);
                let bits = fmt.get_bitspersample();
                let valid_bits = fmt.get_validbitspersample();
                let rate = fmt.get_samplespersec();
                let channels = fmt.get_nchannels() as usize;
                let block_align = fmt.get_blockalign() as usize;

                let mut resampler = SincResampler::new(OPUS_SAMPLE_RATE, rate, 2);

                // Prime buffer with silence before starting stream
                let silence = vec![0u8; buffer_frames as usize * block_align];
                let _ = render_client.write_to_device(&silence, None);
                if client.start_stream().is_err() {
                    return;
                }

                let mut out_bytes: VecDeque<u8> = VecDeque::with_capacity(32768);

                while !stop_thread.load(Ordering::Relaxed) {
                    if event.wait_for_event(50).is_err() {
                        continue;
                    }
                    let avail = match status.mode {
                        ActiveAudioMode::Exclusive => buffer_frames as usize,
                        _ => client.get_available_space_in_frames().unwrap_or(0) as usize,
                    };
                    if avail == 0 {
                        continue;
                    }
                    let needed_bytes = avail * block_align;
                    while out_bytes.len() < needed_bytes {
                        let pkt = jitter.lock().ok().and_then(|mut jb| jb.pop());
                        let mut decoded = decoder
                            .decode_packet(pkt.as_deref())
                            .unwrap_or_else(|_| vec![0.0f32; OPUS_FRAME_SAMPLES * 2]);
                        let gain = volume.lock().map(|g| *g).unwrap_or(1.0);
                        music.mix_into_playback_stereo(&mut decoded, gain);
                        let resampled = resampler.process(&decoded);
                        let mapped = map_stereo_to_output_channels(&resampled, channels, 1.0);
                        let bytes = f32_to_bytes(&mapped, sample_type, bits, valid_bits);
                        out_bytes.extend(bytes);
                    }
                    let _ = render_client.write_to_device_from_deque(avail, &mut out_bytes, None);
                }
                let _ = client.stop_stream();
            })?;

        let status = init_rx
            .recv()
            .map_err(|_| anyhow!("WASAPI playback thread exited during init"))??;
        Ok(AudioPlaybackHandle {
            stop,
            join: Some(join),
            status,
        })
    }
}

#[cfg(not(target_os = "windows"))]
mod platform {
    use super::*;

    pub fn list_input_devices() -> Vec<AudioDeviceInfo> {
        vec![AudioDeviceInfo {
            id: "default-mic".into(),
            name: "Default Microphone (Windows WASAPI active on Windows)".into(),
            is_default: true,
        }]
    }

    pub fn list_output_devices() -> Vec<AudioDeviceInfo> {
        vec![AudioDeviceInfo {
            id: "default-speaker".into(),
            name: "Default Speakers (Windows WASAPI active on Windows)".into(),
            is_default: true,
        }]
    }

    pub fn start_capture(
        _device_id: Option<String>,
        _prefer_exclusive: bool,
        _muted: Arc<AtomicBool>,
        _control: Arc<Mutex<CaptureControl>>,
        _music: Arc<MusicMixer>,
        _opus_tx: mpsc::UnboundedSender<Vec<u8>>,
        _level_tx: mpsc::UnboundedSender<MicMeterReading>,
    ) -> Result<AudioCaptureHandle> {
        Ok(AudioCaptureHandle {
            stop: Arc::new(AtomicBool::new(false)),
            join: None,
            status: AudioStreamStatus {
                mode: ActiveAudioMode::Inactive,
                raw_mode: false,
                sample_rate: OPUS_SAMPLE_RATE,
                channels: 1,
                bits_per_sample: 32,
                valid_bits: 32,
                buffer_ms: 10.0,
                device_name: "Default Microphone".into(),
            },
        })
    }

    pub fn start_playback(
        _device_id: Option<String>,
        _prefer_exclusive: bool,
        _volume: Arc<Mutex<f32>>,
        _jitter: Arc<Mutex<AudioJitterBuffer>>,
        _music: Arc<MusicMixer>,
    ) -> Result<AudioPlaybackHandle> {
        Ok(AudioPlaybackHandle {
            stop: Arc::new(AtomicBool::new(false)),
            join: None,
            status: AudioStreamStatus {
                mode: ActiveAudioMode::Inactive,
                raw_mode: false,
                sample_rate: OPUS_SAMPLE_RATE,
                channels: 2,
                bits_per_sample: 32,
                valid_bits: 32,
                buffer_ms: 10.0,
                device_name: "Default Speakers".into(),
            },
        })
    }
}

pub use platform::{list_input_devices, list_output_devices, start_capture, start_playback};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn opus_10ms_restricted_lowdelay_roundtrip_mono_and_stereo() {
        let mut enc_mono = MusicOpusEncoder::new().unwrap();
        let mut dec = MusicOpusDecoder::new().unwrap();

        // 440 Hz A4 sine wave across 10 consecutive 10 ms frames (480 samples/frame @ 48 kHz)
        let mut last_packet = Vec::new();
        let mut total_bytes = 0usize;
        for f in 0..10 {
            let offset = f * OPUS_FRAME_SAMPLES;
            let sine: Vec<f32> = (0..OPUS_FRAME_SAMPLES)
                .map(|i| {
                    (2.0 * std::f32::consts::PI * 440.0 * (offset + i) as f32 / 48000.0).sin() * 0.5
                })
                .collect();
            let packet = enc_mono.encode_10ms(&sine).unwrap();
            assert!(!packet.is_empty());
            // Constrained VBR may boost the initial onset frame, staying well under RTP MTU.
            assert!(
                (40..=500).contains(&packet.len()),
                "unexpected 160 kbps 10 ms mono Opus packet size: {}",
                packet.len()
            );
            total_bytes += packet.len();
            last_packet = packet;
        }
        let avg_bytes = total_bytes / 10;
        assert!(
            (100..=260).contains(&avg_bytes),
            "unexpected average 160 kbps 10 ms mono Opus packet size: {avg_bytes}"
        );

        let decoded = dec.decode_packet(Some(&last_packet)).unwrap();
        assert_eq!(decoded.len(), OPUS_FRAME_SAMPLES * 2);

        // Stereo 256 kbps 10 ms roundtrip
        let sine: Vec<f32> = (0..OPUS_FRAME_SAMPLES)
            .map(|i| (2.0 * std::f32::consts::PI * 440.0 * i as f32 / 48000.0).sin() * 0.5)
            .collect();
        let mut enc_stereo = MusicOpusEncoder::new_with_channels(Channels::Stereo).unwrap();
        let mut stereo_pcm = Vec::with_capacity(OPUS_FRAME_SAMPLES * 2);
        for &s in &sine {
            stereo_pcm.push(s);
            stereo_pcm.push(-s * 0.5);
        }
        let st_pkt = enc_stereo.encode_10ms(&stereo_pcm).unwrap();
        assert!(!st_pkt.is_empty());
        assert!(st_pkt.len() <= 800, "unexpected stereo packet size: {}", st_pkt.len());
        let st_dec = dec.decode_packet(Some(&st_pkt)).unwrap();
        assert_eq!(st_dec.len(), OPUS_FRAME_SAMPLES * 2);

        // PLC concealment on missing packet should also produce 10 ms stereo without error
        let plc = dec.decode_packet(None).unwrap();
        assert_eq!(plc.len(), OPUS_FRAME_SAMPLES * 2);
    }

    #[test]
    fn sinc_resampler_preserves_phase_and_rate_across_irregular_44100_chunks() {
        let mut up = SincResampler::new(44_100, 48_000, 1);
        // Feed 1 second of 1 kHz sine in irregular 448-sample WASAPI-like chunks
        let total_in = 44_100usize;
        let src: Vec<f32> = (0..total_in)
            .map(|i| (2.0 * std::f32::consts::PI * 1000.0 * i as f32 / 44_100.0).sin() * 0.5)
            .collect();

        let mut out = Vec::new();
        for chunk in src.chunks(448) {
            out.extend_from_slice(&up.process(chunk));
        }

        // Exact output sample count (~48,000 minus 24-sample filter lookahead) with zero drift
        assert!(
            (47_950..=48_010).contains(&out.len()),
            "unexpected 44.1k->48k output len: {}",
            out.len()
        );

        // Verify pure 1 kHz tone with very high SNR across chunk boundaries (skip warm-up)
        let mut sig_pow = 0.0f64;
        let mut err_pow = 0.0f64;
        // Prefilled half_taps zeros center the kernel directly at src[0] => zero group delay.
        for (i, &y) in out.iter().enumerate().skip(200).take(40_000) {
            let expected = (2.0 * PI * 1000.0 * (i as f64) / 48_000.0).sin() * 0.5;
            let err = y as f64 - expected;
            sig_pow += expected * expected;
            err_pow += err * err;
        }
        let snr_db = 10.0 * (sig_pow / err_pow.max(1e-18)).log10();
        assert!(snr_db > 75.0, "expected >75 dB SNR at 44.1k->48k, got {snr_db:.1} dB");
    }

    #[test]
    fn sinc_resampler_rejects_ultrasonic_aliasing_96k_to_48k() {
        let mut down = SincResampler::new(96_000, 48_000, 1);
        // 35 kHz tone @ 96 kHz would alias to 13 kHz under naive linear interpolation
        let src: Vec<f32> = (0..9_600)
            .map(|i| (2.0 * std::f32::consts::PI * 35_000.0 * i as f32 / 96_000.0).sin())
            .collect();
        let out = down.process(&src);
        let peak_after_warmup = out
            .iter()
            .skip(100)
            .map(|s| s.abs())
            .fold(0.0f32, f32::max);
        assert!(
            peak_after_warmup < 1e-3,
            "35 kHz ultrasonic tone leaked through 96k->48k resampler: peak={peak_after_warmup}"
        );
    }

    #[test]
    fn channel_extractor_avoids_volume_loss_on_multichannel_pro_interface() {
        // 4-channel pro interface with XLR mic on Input 1 (0.5 amplitude) and empty Inputs 2..4
        let mut ext = ChannelExtractor::new(4, 48_000);
        let mut block = Vec::with_capacity(480 * 4);
        for _ in 0..480 {
            block.extend_from_slice(&[0.5, 0.0, 0.0, 0.0]);
        }
        let mono = ext.process(&block, InputChannelMode::Auto);
        assert_eq!(mono.len(), 480);
        assert_eq!(ext.active_channel(), 1);
        // Unity 0 dB gain (0.5), NOT 0.5 / 4 = 0.125!
        assert!(
            (mono[479] - 0.5).abs() < 1e-3,
            "expected full 0 dB Ch 1 amplitude 0.5, got {}",
            mono[479]
        );

        // Now test mic plugged into Input 2 while Input 1 is silent
        let mut ext2 = ChannelExtractor::new(2, 48_000);
        let mut block2 = Vec::with_capacity(480 * 2);
        for _ in 0..480 {
            block2.extend_from_slice(&[0.0, 0.4]);
        }
        let mut last = Vec::new();
        for _ in 0..10 {
            last = ext2.process(&block2, InputChannelMode::Auto);
        }
        assert_eq!(ext2.active_channel(), 2);
        assert!(
            (last[479] - 0.4).abs() < 0.02,
            "expected Auto mode to lock onto Input 2 at 0 dB (0.4), got {}",
            last[479]
        );
    }

    #[test]
    fn mic_gain_limiter_is_transparent_below_threshold_and_never_clips() {
        let mut gl = MicGainLimiter::new(0.0, 48_000);
        let mut quiet = vec![0.25f32; 480];
        let lim = gl.process_in_place(&mut quiet, 1, 0.0);
        assert!(!lim);
        assert!((quiet[200] - 0.25).abs() < 1e-6);

        // +18 dB boost on 0.5 peak (= ~4.0x linear) must engage soft limiter and stay < 1.0
        let mut gl_hot = MicGainLimiter::new(18.0, 48_000);
        let mut hot = vec![0.5f32; 480];
        let lim_hot = gl_hot.process_in_place(&mut hot, 1, 18.0);
        assert!(lim_hot);
        assert!(hot.iter().all(|&s| s.abs() < 0.99 && s > 0.89));
    }

    #[test]
    fn rms_meter_scales_silence_and_signal() {
        assert_eq!(rms_level(&vec![0.0; 480]), 0.0);
        let loud = rms_level(&vec![0.5; 480]);
        assert!(loud > 0.7 && loud <= 1.0, "got {loud}");

        let m = measure_mic_meter(&vec![0.5; 480], false, 1);
        assert!((m.peak_db - (-6.02)).abs() < 0.1, "got {}", m.peak_db);
        assert_eq!(m.active_channel, 1);
    }
}
