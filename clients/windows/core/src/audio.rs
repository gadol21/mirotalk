//! Low-latency 48 kHz 10 ms Opus audio codec, sample-rate conversion, and native Windows WASAPI
//! capture/playback (Event-Driven Exclusive mode with automatic low-latency Shared mode fallback).

use crate::jitter::AudioJitterBuffer;
use anyhow::{Result, anyhow};
use opus1::{Application, Bitrate, Channels, InbandFec, OpusDecoder, OpusEncoder, SampleRate};
use serde::{Deserialize, Serialize};
use std::num::NonZeroU32;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use tokio::sync::mpsc;

pub const OPUS_SAMPLE_RATE: u32 = 48_000;
/// 10 ms at 48 kHz = 480 samples per channel.
pub const OPUS_FRAME_SAMPLES: usize = 480;
pub const OPUS_BITRATE_BPS: u32 = 128_000;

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
    pub sample_rate: u32,
    pub channels: u16,
    pub buffer_ms: f32,
}

/// Pure-Rust Opus 10 ms encoder configured for minimum-delay music & voice lessons:
/// - `Application::RestrictedLowDelay` (CELT-only, removes 4 ms algorithmic lookahead)
/// - 128 kbps CBR (`set_vbr(false)`)
/// - DTX disabled (`set_dtx(false)`) so quiet sustained singing notes are never cut
/// - In-band FEC disabled (`InbandFec::Off`)
pub struct MusicOpusEncoder {
    encoder: OpusEncoder,
    out_buf: Vec<u8>,
}

impl MusicOpusEncoder {
    pub fn new() -> Result<Self> {
        let mut encoder = OpusEncoder::new(
            SampleRate::Hz48000,
            Channels::Mono,
            Application::RestrictedLowDelay,
        )
        .map_err(|e| anyhow!("failed to create Opus encoder: {e:?}"))?;
        encoder.set_bitrate(Bitrate::BitsPerSecond(
            NonZeroU32::new(OPUS_BITRATE_BPS).expect("non-zero bitrate"),
        ));
        encoder.set_vbr(false);
        encoder.set_dtx(false);
        encoder.set_inband_fec(InbandFec::Off);
        Ok(Self {
            encoder,
            out_buf: vec![0u8; 4000],
        })
    }

    pub fn encode_10ms(&mut self, pcm_48k_mono: &[f32]) -> Result<Vec<u8>> {
        if pcm_48k_mono.len() != OPUS_FRAME_SAMPLES {
            return Err(anyhow!(
                "expected {} mono samples (10 ms @ 48 kHz), got {}",
                OPUS_FRAME_SAMPLES,
                pcm_48k_mono.len()
            ));
        }
        let n = self
            .encoder
            .encode(pcm_48k_mono, OPUS_FRAME_SAMPLES, &mut self.out_buf)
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

/// Compute a smooth 0.0..=1.0 microphone meter value from PCM float samples.
pub fn rms_level(samples: &[f32]) -> f32 {
    if samples.is_empty() {
        return 0.0;
    }
    let sum_sq: f32 = samples.iter().map(|s| s * s).sum();
    let rms = (sum_sq / samples.len() as f32).sqrt();
    // Map roughly -50 dBFS..0 dBFS to 0..1 for responsive visual metering.
    if rms <= 1e-5 {
        return 0.0;
    }
    let db = 20.0 * rms.log10();
    ((db + 50.0) / 50.0).clamp(0.0, 1.0)
}

/// Convert interleaved PCM at `src_rate` / `src_channels` into 48 kHz mono `f32`.
pub fn convert_to_48k_mono(input: &[f32], src_rate: u32, src_channels: usize) -> Vec<f32> {
    if input.is_empty() || src_channels == 0 || src_rate == 0 {
        return Vec::new();
    }
    let src_frames = input.len() / src_channels;
    let mut mono = Vec::with_capacity(src_frames);
    let inv_ch = 1.0 / src_channels as f32;
    for frame in input.chunks_exact(src_channels) {
        let sum: f32 = frame.iter().sum();
        mono.push(sum * inv_ch);
    }

    if src_rate == OPUS_SAMPLE_RATE {
        return mono;
    }

    let ratio = src_rate as f64 / OPUS_SAMPLE_RATE as f64;
    let dst_len = ((mono.len() as f64) / ratio).round() as usize;
    let mut out = Vec::with_capacity(dst_len);
    for i in 0..dst_len {
        let pos = i as f64 * ratio;
        let idx = pos.floor() as usize;
        let frac = (pos - idx as f64) as f32;
        let a = mono.get(idx).copied().unwrap_or(0.0);
        let b = mono.get(idx + 1).copied().unwrap_or(a);
        out.push(a + (b - a) * frac);
    }
    out
}

/// Convert interleaved 48 kHz stereo `f32` into `dst_rate` / `dst_channels` with gain applied.
pub fn convert_from_48k_stereo(
    input_48k_stereo: &[f32],
    dst_rate: u32,
    dst_channels: usize,
    gain: f32,
) -> Vec<f32> {
    if input_48k_stereo.is_empty() || dst_channels == 0 || dst_rate == 0 {
        return Vec::new();
    }
    let src_frames = input_48k_stereo.len() / 2;
    let ratio = OPUS_SAMPLE_RATE as f64 / dst_rate as f64;
    let dst_frames = if dst_rate == OPUS_SAMPLE_RATE {
        src_frames
    } else {
        ((src_frames as f64) / ratio).round() as usize
    };

    let mut out = Vec::with_capacity(dst_frames * dst_channels);
    for i in 0..dst_frames {
        let (l, r) = if dst_rate == OPUS_SAMPLE_RATE {
            (
                input_48k_stereo[i * 2],
                input_48k_stereo[i * 2 + 1],
            )
        } else {
            let pos = i as f64 * ratio;
            let idx = (pos.floor() as usize).min(src_frames.saturating_sub(1));
            let next = (idx + 1).min(src_frames.saturating_sub(1));
            let frac = (pos - idx as f64) as f32;
            let l = input_48k_stereo[idx * 2]
                + (input_48k_stereo[next * 2] - input_48k_stereo[idx * 2]) * frac;
            let r = input_48k_stereo[idx * 2 + 1]
                + (input_48k_stereo[next * 2 + 1] - input_48k_stereo[idx * 2 + 1]) * frac;
            (l, r)
        };

        let lg = (l * gain).clamp(-1.0, 1.0);
        let rg = (r * gain).clamp(-1.0, 1.0);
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
    }
}

pub struct AudioPlaybackHandle {
    stop: Arc<AtomicBool>,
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
    }
}

#[cfg(target_os = "windows")]
mod platform {
    use super::*;
    use std::collections::VecDeque;
    use tracing::{info, warn};
    use wasapi::{
        AudioClient, Device, DeviceEnumerator, Direction, SampleType, StreamMode, WaveFormat,
    };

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

    fn open_low_latency_client(
        device: &Device,
        direction: Direction,
        prefer_exclusive: bool,
        desired_channels: usize,
    ) -> Result<(AudioClient, WaveFormat, ActiveAudioMode, f32)> {
        let mut client = device
            .get_iaudioclient()
            .map_err(|e| anyhow!("get_iaudioclient failed: {e}"))?;
        let (def_period, min_period) = client
            .get_device_period()
            .unwrap_or((100_000, 30_000)); // 10 ms default, 3 ms min (100 ns units)

        if prefer_exclusive {
            let candidates = [
                WaveFormat::new(32, 32, SampleType::Float, OPUS_SAMPLE_RATE as usize, desired_channels, None),
                WaveFormat::new(16, 16, SampleType::Int, OPUS_SAMPLE_RATE as usize, desired_channels, None),
                WaveFormat::new(32, 32, SampleType::Float, OPUS_SAMPLE_RATE as usize, 2, None),
                WaveFormat::new(16, 16, SampleType::Int, OPUS_SAMPLE_RATE as usize, 2, None),
            ];
            for candidate in candidates {
                if let Ok(fmt) = client.is_supported_exclusive_with_quirks(&candidate) {
                    let period = min_period.max(30_000);
                    let mode = StreamMode::EventsExclusive { period_hns: period };
                    if client.initialize_client(&fmt, direction, mode, None).is_ok() {
                        let buffer_ms = period as f32 / 10_000.0;
                        info!(
                            "Opened WASAPI {:?} in EXCLUSIVE mode ({} Hz, {} ch, {:.1} ms period)",
                            direction,
                            fmt.get_samplespersec(),
                            fmt.get_nchannels(),
                            buffer_ms
                        );
                        return Ok((client, fmt, ActiveAudioMode::Exclusive, buffer_ms));
                    }
                    // Recreate client after a failed exclusive init attempt
                    client = device
                        .get_iaudioclient()
                        .map_err(|e| anyhow!("get_iaudioclient retry failed: {e}"))?;
                }
            }
            warn!("WASAPI Exclusive mode unavailable on {:?} device; falling back to low-latency Shared mode", direction);
        }

        let mix = client
            .get_mixformat()
            .map_err(|e| anyhow!("get_mixformat failed: {e}"))?;
        let shared_fmt = WaveFormat::new(
            32,
            32,
            SampleType::Float,
            mix.get_samplespersec() as usize,
            mix.get_nchannels() as usize,
            None,
        );
        let period = def_period.max(min_period);
        let mode = StreamMode::EventsShared {
            autoconvert: true,
            buffer_duration_hns: period,
        };
        client
            .initialize_client(&shared_fmt, direction, mode, None)
            .map_err(|e| anyhow!("WASAPI shared initialize_client failed: {e}"))?;
        let buffer_ms = period as f32 / 10_000.0;
        info!(
            "Opened WASAPI {:?} in SHARED mode ({} Hz, {} ch, {:.1} ms period)",
            direction,
            shared_fmt.get_samplespersec(),
            shared_fmt.get_nchannels(),
            buffer_ms
        );
        Ok((client, shared_fmt, ActiveAudioMode::Shared, buffer_ms))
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

    fn f32_to_bytes(samples: &[f32], sample_type: SampleType, bits: u16) -> Vec<u8> {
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
            (SampleType::Int, 32) => {
                let mut out = Vec::with_capacity(samples.len() * 4);
                for &s in samples {
                    let v = (s.clamp(-1.0, 1.0) * 2_147_483_647.0).round() as i32;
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
        opus_tx: mpsc::UnboundedSender<Vec<u8>>,
        level_tx: mpsc::UnboundedSender<f32>,
    ) -> Result<AudioCaptureHandle> {
        let stop = Arc::new(AtomicBool::new(false));
        let stop_thread = stop.clone();
        let (init_tx, init_rx) = std::sync::mpsc::channel::<Result<AudioStreamStatus>>();

        std::thread::Builder::new()
            .name("wasapi-capture".into())
            .spawn(move || {
                let _ = wasapi::initialize_mta();
                let res = (|| -> Result<(AudioClient, WaveFormat, AudioStreamStatus)> {
                    let dev = resolve_device(Direction::Capture, device_id.as_deref())?;
                    let (client, fmt, mode, buffer_ms) =
                        open_low_latency_client(&dev, Direction::Capture, prefer_exclusive, 1)?;
                    let status = AudioStreamStatus {
                        mode,
                        sample_rate: fmt.get_samplespersec(),
                        channels: fmt.get_nchannels(),
                        buffer_ms,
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

                let Ok(mut encoder) = MusicOpusEncoder::new() else {
                    return;
                };
                let sample_type = fmt.get_subformat().unwrap_or(SampleType::Float);
                let bits = fmt.get_bitspersample();
                let rate = fmt.get_samplespersec();
                let channels = fmt.get_nchannels() as usize;

                let mut raw_queue: VecDeque<u8> = VecDeque::with_capacity(16384);
                let mut pcm_48k_accum: Vec<f32> = Vec::with_capacity(OPUS_FRAME_SAMPLES * 2);
                let mut meter_tick: u8 = 0;

                while !stop_thread.load(Ordering::Relaxed) {
                    if event.wait_for_event(50).is_err() {
                        continue;
                    }
                    if capture_client
                        .read_from_device_to_deque(&mut raw_queue)
                        .is_err()
                    {
                        continue;
                    }
                    if raw_queue.is_empty() {
                        continue;
                    }
                    let raw: Vec<u8> = raw_queue.drain(..).collect();
                    let floats = bytes_to_f32(&raw, sample_type, bits);
                    let mono_48k = convert_to_48k_mono(&floats, rate, channels);
                    pcm_48k_accum.extend_from_slice(&mono_48k);

                    while pcm_48k_accum.len() >= OPUS_FRAME_SAMPLES {
                        let mut frame: Vec<f32> =
                            pcm_48k_accum.drain(..OPUS_FRAME_SAMPLES).collect();
                        if muted.load(Ordering::Relaxed) {
                            frame.fill(0.0);
                        }
                        meter_tick = meter_tick.wrapping_add(1);
                        if meter_tick % 4 == 0 {
                            let _ = level_tx.send(rms_level(&frame));
                        }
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
        Ok(AudioCaptureHandle { stop, status })
    }

    pub fn start_playback(
        device_id: Option<String>,
        prefer_exclusive: bool,
        volume: Arc<Mutex<f32>>,
        jitter: Arc<Mutex<AudioJitterBuffer>>,
    ) -> Result<AudioPlaybackHandle> {
        let stop = Arc::new(AtomicBool::new(false));
        let stop_thread = stop.clone();
        let (init_tx, init_rx) = std::sync::mpsc::channel::<Result<AudioStreamStatus>>();

        std::thread::Builder::new()
            .name("wasapi-playback".into())
            .spawn(move || {
                let _ = wasapi::initialize_mta();
                let res = (|| -> Result<(AudioClient, WaveFormat, AudioStreamStatus)> {
                    let dev = resolve_device(Direction::Render, device_id.as_deref())?;
                    let (client, fmt, mode, buffer_ms) =
                        open_low_latency_client(&dev, Direction::Render, prefer_exclusive, 2)?;
                    let status = AudioStreamStatus {
                        mode,
                        sample_rate: fmt.get_samplespersec(),
                        channels: fmt.get_nchannels(),
                        buffer_ms,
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
                let rate = fmt.get_samplespersec();
                let channels = fmt.get_nchannels() as usize;
                let block_align = fmt.get_blockalign() as usize;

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
                        let decoded = decoder
                            .decode_packet(pkt.as_deref())
                            .unwrap_or_else(|_| vec![0.0f32; OPUS_FRAME_SAMPLES * 2]);
                        let gain = volume.lock().map(|g| *g).unwrap_or(1.0);
                        let converted = convert_from_48k_stereo(&decoded, rate, channels, gain);
                        let bytes = f32_to_bytes(&converted, sample_type, bits);
                        out_bytes.extend(bytes);
                    }
                    let _ = render_client.write_to_device_from_deque(avail, &mut out_bytes, None);
                }
                let _ = client.stop_stream();
            })?;

        let status = init_rx
            .recv()
            .map_err(|_| anyhow!("WASAPI playback thread exited during init"))??;
        Ok(AudioPlaybackHandle { stop, status })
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
        _opus_tx: mpsc::UnboundedSender<Vec<u8>>,
        _level_tx: mpsc::UnboundedSender<f32>,
    ) -> Result<AudioCaptureHandle> {
        Ok(AudioCaptureHandle {
            stop: Arc::new(AtomicBool::new(false)),
            status: AudioStreamStatus {
                mode: ActiveAudioMode::Inactive,
                sample_rate: OPUS_SAMPLE_RATE,
                channels: 1,
                buffer_ms: 10.0,
            },
        })
    }

    pub fn start_playback(
        _device_id: Option<String>,
        _prefer_exclusive: bool,
        _volume: Arc<Mutex<f32>>,
        _jitter: Arc<Mutex<AudioJitterBuffer>>,
    ) -> Result<AudioPlaybackHandle> {
        Ok(AudioPlaybackHandle {
            stop: Arc::new(AtomicBool::new(false)),
            status: AudioStreamStatus {
                mode: ActiveAudioMode::Inactive,
                sample_rate: OPUS_SAMPLE_RATE,
                channels: 2,
                buffer_ms: 10.0,
            },
        })
    }
}

pub use platform::{list_input_devices, list_output_devices, start_capture, start_playback};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn opus_10ms_restricted_lowdelay_roundtrip() {
        let mut enc = MusicOpusEncoder::new().unwrap();
        let mut dec = MusicOpusDecoder::new().unwrap();

        // 440 Hz A4 sine wave (10 ms @ 48 kHz = 480 samples)
        let sine: Vec<f32> = (0..OPUS_FRAME_SAMPLES)
            .map(|i| (2.0 * std::f32::consts::PI * 440.0 * i as f32 / 48000.0).sin() * 0.5)
            .collect();

        let packet = enc.encode_10ms(&sine).unwrap();
        assert!(!packet.is_empty());
        // 128 kbps CBR @ 10 ms ~= 160 bytes/frame
        assert!(
            (100..=220).contains(&packet.len()),
            "unexpected 128 kbps 10 ms Opus packet size: {}",
            packet.len()
        );

        let decoded = dec.decode_packet(Some(&packet)).unwrap();
        assert_eq!(decoded.len(), OPUS_FRAME_SAMPLES * 2);

        // PLC concealment on missing packet should also produce 10 ms stereo without error
        let plc = dec.decode_packet(None).unwrap();
        assert_eq!(plc.len(), OPUS_FRAME_SAMPLES * 2);
    }

    #[test]
    fn resamples_44100_stereo_to_48000_mono_and_back() {
        let src_44k_stereo = vec![0.25f32; 441 * 2]; // 10 ms @ 44.1 kHz stereo
        let mono_48k = convert_to_48k_mono(&src_44k_stereo, 44_100, 2);
        assert_eq!(mono_48k.len(), 480);
        assert!((mono_48k[100] - 0.25).abs() < 1e-3);

        let stereo_48k = vec![0.5f32; 480 * 2];
        let back_44k = convert_from_48k_stereo(&stereo_48k, 44_100, 2, 1.0);
        assert_eq!(back_44k.len(), 441 * 2);
        assert!((back_44k[100] - 0.5).abs() < 1e-3);
    }

    #[test]
    fn rms_meter_scales_silence_and_signal() {
        assert_eq!(rms_level(&vec![0.0; 480]), 0.0);
        let loud = rms_level(&vec![0.5; 480]);
        assert!(loud > 0.7 && loud <= 1.0, "got {loud}");
    }
}
