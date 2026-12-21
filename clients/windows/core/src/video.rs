//! Native H.264 Baseline encoding/decoding (`openh264`), RFC 6184 RTP H.264 depacketization,
//! JPEG frame rendering for the WebView2 UI, and Windows Media Foundation webcam capture (`nokhwa`).

use anyhow::{Result, anyhow};
use image::codecs::jpeg::JpegEncoder;
use openh264::OpenH264API;
use openh264::decoder::Decoder;
use openh264::encoder::{BitRate, Encoder, EncoderConfig, FrameRate, UsageType};
use openh264::formats::{RgbSliceU8, YUVBuffer, YUVSource};
use serde::{Deserialize, Serialize};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use tokio::sync::mpsc;

pub const DEFAULT_VIDEO_WIDTH: usize = 640;
pub const DEFAULT_VIDEO_HEIGHT: usize = 360;
pub const DEFAULT_VIDEO_FPS: f32 = 30.0;
pub const DEFAULT_VIDEO_BITRATE_BPS: u32 = 1_000_000;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CameraDeviceInfo {
    pub id: String,
    pub name: String,
}

/// Encodes RGB24 frames into Annex-B H.264 Baseline bitstreams compatible with Chrome, Edge, and iOS Safari.
pub struct H264VideoEncoder {
    encoder: Encoder,
    frame_counter: u64,
}

impl H264VideoEncoder {
    pub fn new(bitrate_bps: u32, max_fps: f32) -> Result<Self> {
        let cfg = EncoderConfig::new()
            .bitrate(BitRate::from_bps(bitrate_bps))
            .max_frame_rate(FrameRate::from_hz(max_fps))
            .usage_type(UsageType::CameraVideoRealTime)
            .skip_frames(true);
        let encoder = Encoder::with_api_config(OpenH264API::from_source(), cfg)
            .map_err(|e| anyhow!("OpenH264 encoder init failed: {e}"))?;
        Ok(Self {
            encoder,
            frame_counter: 0,
        })
    }

    pub fn force_keyframe(&mut self) {
        self.encoder.force_intra_frame();
    }

    pub fn encode_rgb(&mut self, rgb: &[u8], width: usize, height: usize) -> Result<Vec<u8>> {
        if rgb.len() != width * height * 3 {
            return Err(anyhow!(
                "RGB buffer length mismatch: expected {}, got {}",
                width * height * 3,
                rgb.len()
            ));
        }
        // Emit periodic IDR keyframes every 60 frames (~2 s) so newly joining browser peers recover fast.
        if self.frame_counter.is_multiple_of(60) {
            self.encoder.force_intra_frame();
        }
        self.frame_counter += 1;

        let yuv = YUVBuffer::from_rgb8_source(RgbSliceU8::new(rgb, (width, height)));
        let bs = self
            .encoder
            .encode(&yuv)
            .map_err(|e| anyhow!("OpenH264 encode error: {e}"))?;
        Ok(bs.to_vec())
    }
}

/// Decodes Annex-B H.264 NAL units into RGB24 frames and encodes fast JPEG snapshots for UI `<canvas>`.
pub struct H264VideoDecoder {
    decoder: Decoder,
}

impl H264VideoDecoder {
    pub fn new() -> Result<Self> {
        let decoder =
            Decoder::new().map_err(|e| anyhow!("OpenH264 decoder init failed: {e}"))?;
        Ok(Self { decoder })
    }

    /// Decode an Annex-B H.264 access unit. Returns `(width, height, rgb24)` if a picture completed.
    pub fn decode_to_rgb(&mut self, annex_b: &[u8]) -> Result<Option<(usize, usize, Vec<u8>)>> {
        let maybe_yuv = self
            .decoder
            .decode(annex_b)
            .map_err(|e| anyhow!("OpenH264 decode error: {e}"))?;
        let Some(yuv) = maybe_yuv else {
            return Ok(None);
        };
        let (w, h) = yuv.dimensions();
        let mut rgb = vec![0u8; w * h * 3];
        yuv.write_rgb8(&mut rgb);
        Ok(Some((w, h, rgb)))
    }
}

/// Encode an RGB24 frame into a compact JPEG for fast WebView2 canvas rendering.
pub fn rgb_to_jpeg(rgb: &[u8], width: u32, height: u32, quality: u8) -> Result<Vec<u8>> {
    let mut out = Vec::with_capacity((width * height / 4) as usize);
    let mut enc = JpegEncoder::new_with_quality(&mut out, quality);
    enc.encode(rgb, width, height, image::ExtendedColorType::Rgb8)?;
    Ok(out)
}

/// Minimal RFC 6184 H.264 RTP depacketizer supporting Single NAL, STAP-A (24), and FU-A (28).
#[derive(Default)]
pub struct H264RtpDepacketizer {
    access_unit: Vec<u8>,
    fu_buffer: Vec<u8>,
    in_fu: bool,
    last_timestamp: Option<u32>,
}

impl H264RtpDepacketizer {
    pub fn new() -> Self {
        Self::default()
    }

    /// Feed an RTP payload, RTP timestamp, and marker bit. Returns a complete Annex-B access unit when `marker == true`.
    pub fn push_packet(&mut self, payload: &[u8], timestamp: u32, marker: bool) -> Option<Vec<u8>> {
        if self.last_timestamp.is_some_and(|prev| prev != timestamp) {
            self.access_unit.clear();
            self.fu_buffer.clear();
            self.in_fu = false;
        }
        self.last_timestamp = Some(timestamp);

        if payload.is_empty() {
            return None;
        }
        let nal_type = payload[0] & 0x1F;
        match nal_type {
            1..=23 => {
                self.in_fu = false;
                self.fu_buffer.clear();
                self.access_unit.extend_from_slice(&[0, 0, 0, 1]);
                self.access_unit.extend_from_slice(payload);
            }
            24 => {
                // STAP-A: 1 byte header followed by repeated [u16 len][NALU]
                self.in_fu = false;
                self.fu_buffer.clear();
                let mut offset = 1;
                while offset + 2 <= payload.len() {
                    let nalu_len = u16::from_be_bytes([payload[offset], payload[offset + 1]]) as usize;
                    offset += 2;
                    if offset + nalu_len > payload.len() {
                        break;
                    }
                    self.access_unit.extend_from_slice(&[0, 0, 0, 1]);
                    self.access_unit
                        .extend_from_slice(&payload[offset..offset + nalu_len]);
                    offset += nalu_len;
                }
            }
            28 => {
                // FU-A: [FU indicator][FU header][fragment...]
                if payload.len() < 2 {
                    return None;
                }
                let fu_indicator = payload[0];
                let fu_header = payload[1];
                let start = (fu_header & 0x80) != 0;
                let end = (fu_header & 0x40) != 0;
                let orig_nal_header = (fu_indicator & 0xE0) | (fu_header & 0x1F);

                if start {
                    self.fu_buffer.clear();
                    self.fu_buffer.extend_from_slice(&[0, 0, 0, 1, orig_nal_header]);
                    self.fu_buffer.extend_from_slice(&payload[2..]);
                    self.in_fu = true;
                } else if self.in_fu {
                    self.fu_buffer.extend_from_slice(&payload[2..]);
                }

                if end && self.in_fu {
                    self.access_unit.extend_from_slice(&self.fu_buffer);
                    self.fu_buffer.clear();
                    self.in_fu = false;
                }
            }
            _ => {}
        }

        if marker && !self.access_unit.is_empty() {
            Some(std::mem::take(&mut self.access_unit))
        } else {
            None
        }
    }
}

pub struct VideoCaptureHandle {
    stop: Arc<AtomicBool>,
    keyframe_requested: Arc<AtomicBool>,
    join: Option<std::thread::JoinHandle<()>>,
}

impl VideoCaptureHandle {
    pub fn request_keyframe(&self) {
        self.keyframe_requested.store(true, Ordering::Relaxed);
    }

    pub fn stop(&self) {
        self.stop.store(true, Ordering::SeqCst);
    }
}

impl Drop for VideoCaptureHandle {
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
    use nokhwa::Camera;
    use nokhwa::pixel_format::RgbFormat;
    use nokhwa::utils::{
        ApiBackend, CameraFormat, CameraIndex, FrameFormat, RequestedFormat, RequestedFormatType,
        Resolution,
    };
    use std::ffi::c_void;
    use std::time::{Duration, Instant};
    use tracing::{debug, info, warn};

    const COINIT_APARTMENTTHREADED: u32 = 0x2;
    const COINIT_DISABLE_OLE1DDE: u32 = 0x4;

    #[link(name = "ole32")]
    unsafe extern "system" {
        fn CoInitializeEx(pv_reserved: *mut c_void, dw_co_init: u32) -> i32;
        fn CoUninitialize();
    }

    /// RAII guard ensuring COM STA is initialized on the calling Media Foundation thread.
    /// Needed because `nokhwa-bindings-windows` guards `CoInitializeEx` behind a process-wide
    /// `INITIALIZED` flag, so subsequent worker threads skip COM init and fail with
    /// `CO_E_NOTINITIALIZED` (`0x800401F0`).
    pub(super) struct ComStaGuard {
        should_uninit: bool,
    }

    impl ComStaGuard {
        pub(super) fn enter() -> Self {
            let hr = unsafe {
                CoInitializeEx(
                    std::ptr::null_mut(),
                    COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE,
                )
            };
            // S_OK (0) or S_FALSE (1) means we must balance with CoUninitialize().
            let should_uninit = hr == 0 || hr == 1;
            if hr < 0 {
                debug!("CoInitializeEx(STA) returned HRESULT 0x{:08x}", hr as u32);
            }
            Self { should_uninit }
        }
    }

    impl Drop for ComStaGuard {
        fn drop(&mut self) {
            if self.should_uninit {
                unsafe { CoUninitialize() };
            }
        }
    }

    pub(super) fn parse_camera_index(camera_id: Option<&str>) -> CameraIndex {
        match camera_id.map(str::trim).filter(|s| !s.is_empty()) {
            None => CameraIndex::Index(0),
            Some(s) => match s.parse::<u32>() {
                Ok(n) => CameraIndex::Index(n),
                Err(_) => CameraIndex::String(s.to_string()),
            },
        }
    }

    fn open_camera_with_fallback(index: CameraIndex) -> Result<Camera> {
        let desired = CameraFormat::new(
            Resolution::new(DEFAULT_VIDEO_WIDTH as u32, DEFAULT_VIDEO_HEIGHT as u32),
            FrameFormat::MJPEG,
            DEFAULT_VIDEO_FPS as u32,
        );
        let candidates = [
            RequestedFormatType::Closest(desired),
            RequestedFormatType::AbsoluteHighestFrameRate,
            RequestedFormatType::None,
        ];

        let mut last_err = anyhow!("No supported camera format found");
        for fmt_type in candidates {
            let req = RequestedFormat::new::<RgbFormat>(fmt_type);
            match Camera::new(index.clone(), req) {
                Ok(mut cam) => match cam.open_stream() {
                    Ok(()) => return Ok(cam),
                    Err(err) => {
                        debug!("camera.open_stream() failed for {fmt_type:?}: {err}");
                        last_err = anyhow!("Failed to start camera stream: {err}");
                    }
                },
                Err(err) => {
                    debug!("Camera::new() failed for {fmt_type:?}: {err}");
                    last_err = anyhow!("Failed to open Windows camera: {err}");
                }
            }
        }
        Err(last_err)
    }

    pub fn list_cameras() -> Vec<CameraDeviceInfo> {
        // Run MediaFoundation enumeration on a fresh COM STA thread so it never collides with
        // an earlier WASAPI initialize_mta() call on the caller's thread.
        std::thread::spawn(|| {
            let _com = ComStaGuard::enter();
            match nokhwa::query(ApiBackend::MediaFoundation) {
                Ok(list) => list
                    .into_iter()
                    .map(|info| CameraDeviceInfo {
                        id: info.index().to_string(),
                        name: info.human_name(),
                    })
                    .collect(),
                Err(err) => {
                    warn!("MediaFoundation camera enumeration failed: {err}");
                    Vec::new()
                }
            }
        })
        .join()
        .unwrap_or_default()
    }

    pub fn start_camera_capture(
        camera_id: Option<String>,
        enabled: Arc<AtomicBool>,
        h264_tx: mpsc::UnboundedSender<Vec<u8>>,
        preview_jpeg_tx: mpsc::UnboundedSender<Vec<u8>>,
    ) -> Result<VideoCaptureHandle> {
        let stop = Arc::new(AtomicBool::new(false));
        let keyframe_requested = Arc::new(AtomicBool::new(true));
        let stop_thread = stop.clone();
        let kf_thread = keyframe_requested.clone();
        let index = parse_camera_index(camera_id.as_deref());
        let (init_tx, init_rx) = std::sync::mpsc::channel::<Result<()>>();

        let join = std::thread::Builder::new()
            .name("msmf-camera".into())
            .spawn(move || {
                let _com = ComStaGuard::enter();

                let mut camera = match open_camera_with_fallback(index) {
                    Ok(c) => c,
                    Err(err) => {
                        warn!("{err}");
                        let _ = init_tx.send(Err(err));
                        return;
                    }
                };
                let res = camera.resolution();
                info!(
                    "Windows Media Foundation camera opened at {}x{}",
                    res.width_x, res.height_y
                );

                let mut encoder = match H264VideoEncoder::new(
                    DEFAULT_VIDEO_BITRATE_BPS,
                    DEFAULT_VIDEO_FPS,
                ) {
                    Ok(enc) => enc,
                    Err(err) => {
                        warn!("Failed to initialize OpenH264 encoder: {err}");
                        let _ = camera.stop_stream();
                        let _ = init_tx.send(Err(err));
                        return;
                    }
                };

                let _ = init_tx.send(Ok(()));

                let mut last_preview = Instant::now() - Duration::from_secs(1);

                while !stop_thread.load(Ordering::Relaxed) {
                    if !enabled.load(Ordering::Relaxed) {
                        std::thread::sleep(Duration::from_millis(40));
                        continue;
                    }
                    let Ok(frame) = camera.frame() else {
                        std::thread::sleep(Duration::from_millis(10));
                        continue;
                    };
                    let Ok(decoded) = frame.decode_image::<RgbFormat>() else {
                        continue;
                    };
                    let w = decoded.width() as usize;
                    let h = decoded.height() as usize;
                    let rgb = decoded.as_raw();

                    if kf_thread.swap(false, Ordering::Relaxed) {
                        encoder.force_keyframe();
                    }

                    if let Ok(nal) = encoder.encode_rgb(rgb, w, h)
                        && !nal.is_empty()
                    {
                        let _ = h264_tx.send(nal);
                    }

                    // Throttle local preview JPEG to ~20 fps for low UI CPU overhead.
                    if last_preview.elapsed() >= Duration::from_millis(50) {
                        last_preview = Instant::now();
                        if let Ok(jpg) = rgb_to_jpeg(rgb, w as u32, h as u32, 72) {
                            let _ = preview_jpeg_tx.send(jpg);
                        }
                    }
                }
                let _ = camera.stop_stream();
            })?;

        match init_rx.recv() {
            Ok(Ok(())) => Ok(VideoCaptureHandle {
                stop,
                keyframe_requested,
                join: Some(join),
            }),
            Ok(Err(err)) => {
                let _ = join.join();
                Err(err)
            }
            Err(_) => {
                let _ = join.join();
                Err(anyhow!("Camera thread exited unexpectedly during init"))
            }
        }
    }
}

#[cfg(not(target_os = "windows"))]
mod platform {
    use super::*;

    pub fn list_cameras() -> Vec<CameraDeviceInfo> {
        vec![CameraDeviceInfo {
            id: "0".into(),
            name: "Default Camera (Windows Media Foundation active on Windows)".into(),
        }]
    }

    pub fn start_camera_capture(
        _camera_id: Option<String>,
        _enabled: Arc<AtomicBool>,
        _h264_tx: mpsc::UnboundedSender<Vec<u8>>,
        _preview_jpeg_tx: mpsc::UnboundedSender<Vec<u8>>,
    ) -> Result<VideoCaptureHandle> {
        Ok(VideoCaptureHandle {
            stop: Arc::new(AtomicBool::new(false)),
            keyframe_requested: Arc::new(AtomicBool::new(false)),
            join: None,
        })
    }
}

pub use platform::{list_cameras, start_camera_capture};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn openh264_encode_decode_and_jpeg_roundtrip() {
        let w = 160;
        let h = 120;
        let mut enc = H264VideoEncoder::new(400_000, 30.0).unwrap();
        let mut dec = H264VideoDecoder::new().unwrap();

        let mut rgb = vec![0u8; w * h * 3];
        for y in 0..h {
            for x in 0..w {
                let idx = (y * w + x) * 3;
                rgb[idx] = (x * 255 / w) as u8;
                rgb[idx + 1] = (y * 255 / h) as u8;
                rgb[idx + 2] = 128;
            }
        }

        let annex_b = enc.encode_rgb(&rgb, w, h).unwrap();
        assert!(!annex_b.is_empty());

        let (dw, dh, decoded_rgb) = dec.decode_to_rgb(&annex_b).unwrap().unwrap();
        assert_eq!((dw, dh), (w, h));
        assert_eq!(decoded_rgb.len(), w * h * 3);

        let jpeg = rgb_to_jpeg(&decoded_rgb, dw as u32, dh as u32, 75).unwrap();
        assert!(jpeg.starts_with(&[0xFF, 0xD8])); // JPEG SOI marker
    }

    #[test]
    fn openh264_preserves_portrait_dimensions_and_bottom_rows() {
        for (w, h) in [(360usize, 640usize), (480usize, 640usize)] {
            let mut enc = H264VideoEncoder::new(600_000, 30.0).unwrap();
            let mut dec = H264VideoDecoder::new().unwrap();

            // Top half red, bottom half blue to ensure bottom rows survive decode + JPEG encode.
            let mut rgb = vec![0u8; w * h * 3];
            for y in 0..h {
                let (r, g, b) = if y < h / 2 {
                    (220, 40, 40)
                } else {
                    (40, 80, 220)
                };
                for x in 0..w {
                    let idx = (y * w + x) * 3;
                    rgb[idx] = r;
                    rgb[idx + 1] = g;
                    rgb[idx + 2] = b;
                }
            }

            let annex_b = enc.encode_rgb(&rgb, w, h).unwrap();
            let (dw, dh, decoded_rgb) = dec.decode_to_rgb(&annex_b).unwrap().unwrap();
            assert_eq!((dw, dh), (w, h));

            let jpeg = rgb_to_jpeg(&decoded_rgb, dw as u32, dh as u32, 80).unwrap();
            let decoded_img = image::load_from_memory(&jpeg).unwrap().to_rgb8();
            assert_eq!(decoded_img.dimensions(), (w as u32, h as u32));

            let top_px = decoded_img.get_pixel((w / 2) as u32, (h / 4) as u32);
            let bot_px = decoded_img.get_pixel((w / 2) as u32, (3 * h / 4) as u32);
            assert!(
                top_px[0] > top_px[2],
                "top half should remain red: {top_px:?}"
            );
            assert!(
                bot_px[2] > bot_px[0],
                "bottom half should remain blue: {bot_px:?}"
            );
        }
    }

    #[test]
    fn depacketizes_single_stap_a_and_fu_a_rtp() {
        let mut dep = H264RtpDepacketizer::new();

        // Single NAL (SPS type 7) + marker false, then FU-A IDR (type 5) + marker true
        assert!(dep.push_packet(&[0x67, 0x42, 0xE0], 90_000, false).is_none());

        // FU-A start (indicator 0x7C = NRI 3 + type 28; header 0x85 = Start + IDR type 5)
        assert!(dep.push_packet(&[0x7C, 0x85, 0xAA, 0xBB], 90_000, false).is_none());
        // FU-A end (header 0x45 = End + IDR type 5)
        let au = dep.push_packet(&[0x7C, 0x45, 0xCC], 90_000, true).unwrap();

        assert_eq!(
            au,
            vec![
                0, 0, 0, 1, 0x67, 0x42, 0xE0, // single NAL
                0, 0, 0, 1, 0x65, 0xAA, 0xBB, 0xCC, // reassembled FU-A IDR
            ]
        );

        // Incomplete access unit followed by a new timestamp should discard stale data.
        assert!(dep.push_packet(&[0x67, 0x42, 0xE0], 93_000, false).is_none());
        assert!(dep.push_packet(&[0x7C, 0x85, 0x11, 0x22], 93_000, false).is_none());
        let next = dep.push_packet(&[0x65, 0x99], 96_000, true).unwrap();
        assert_eq!(next, vec![0, 0, 0, 1, 0x65, 0x99]);
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn com_sta_guard_is_reentrant_and_camera_index_parses() {
        use nokhwa::utils::CameraIndex;

        assert_eq!(platform::parse_camera_index(None), CameraIndex::Index(0));
        assert_eq!(platform::parse_camera_index(Some("")), CameraIndex::Index(0));
        assert_eq!(
            platform::parse_camera_index(Some("0")),
            CameraIndex::Index(0)
        );
        assert_eq!(
            platform::parse_camera_index(Some("2")),
            CameraIndex::Index(2)
        );
        assert_eq!(
            platform::parse_camera_index(Some("\\\\?\\usb#vid_046d")),
            CameraIndex::String("\\\\?\\usb#vid_046d".to_string())
        );

        let _g1 = platform::ComStaGuard::enter();
        let _g2 = platform::ComStaGuard::enter();
    }
}
