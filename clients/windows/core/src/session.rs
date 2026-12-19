//! Orchestrates MiroTalk Socket.IO v4 signaling, native WebRTC peer connections (`webrtc` 0.17),
//! low-latency WASAPI Opus 10 ms audio, and OpenH264 Media Foundation video.

use crate::audio::{
    ActiveAudioMode, AudioCaptureHandle, AudioPlaybackHandle, AudioStreamStatus, start_capture,
    start_playback,
};
use crate::jitter::AudioJitterBuffer;
use crate::sdp::apply_music_opus_sdp;
use crate::settings::ClientSettings;
use crate::signaling::{
    AddPeerEvent, IceCandidateEvent, SessionDescriptionEvent, SignalingClient, SignalingEvent,
};
use crate::video::{
    H264RtpDepacketizer, H264VideoDecoder, VideoCaptureHandle, rgb_to_jpeg, start_camera_capture,
};
use anyhow::{Context, Result, anyhow};
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use bytes::Bytes;
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::{RwLock, mpsc};
use tracing::{debug, info, warn};
use uuid::Uuid;
use webrtc::api::APIBuilder;
use webrtc::api::interceptor_registry::register_default_interceptors;
use webrtc::api::media_engine::{MIME_TYPE_H264, MIME_TYPE_OPUS, MediaEngine};
use webrtc::data_channel::RTCDataChannel;
use webrtc::data_channel::data_channel_message::DataChannelMessage;
use webrtc::ice_transport::ice_candidate::RTCIceCandidateInit;
use webrtc::ice_transport::ice_server::RTCIceServer;
use webrtc::interceptor::registry::Registry;
use webrtc::media::Sample;
use webrtc::peer_connection::RTCPeerConnection;
use webrtc::peer_connection::configuration::RTCConfiguration;
use webrtc::peer_connection::sdp::session_description::RTCSessionDescription;
use webrtc::rtcp::payload_feedbacks::picture_loss_indication::PictureLossIndication;
use webrtc::rtp_transceiver::RTCPFeedback;
use webrtc::rtp_transceiver::rtp_codec::{
    RTCRtpCodecCapability, RTCRtpCodecParameters, RTPCodecType,
};
use webrtc::track::track_local::TrackLocal;
use webrtc::track::track_local::track_local_static_sample::TrackLocalStaticSample;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "camelCase")]
pub enum AppEvent {
    ConnectionState {
        state: String,
        detail: Option<String>,
    },
    RoomJoined {
        room_id: String,
        peer_id: String,
        is_presenter: bool,
    },
    PeerJoined {
        peer_id: String,
        peer_name: String,
    },
    PeerLeft {
        peer_id: String,
    },
    PeerConnectionState {
        peer_id: String,
        state: String,
    },
    PeerStatus {
        peer_id: String,
        element: String,
        status: bool,
    },
    AudioStatus {
        capture: AudioStreamStatus,
        playback: AudioStreamStatus,
    },
    MicLevel {
        level: f32,
    },
    LocalVideoFrame {
        data_url: String,
    },
    RemoteVideoFrame {
        peer_id: String,
        data_url: String,
    },
    LatencyStats {
        jitter_buffered_ms: u16,
        jitter_target_ms: u16,
        underruns: u64,
        late_drops: u64,
        capture_mode: ActiveAudioMode,
        playback_mode: ActiveAudioMode,
        capture_buffer_ms: f32,
        playback_buffer_ms: f32,
    },
    ChatMessage {
        from: String,
        text: String,
        is_self: bool,
    },
    Error {
        message: String,
    },
}

struct PeerState {
    pc: Arc<RTCPeerConnection>,
    chat_dc: Option<Arc<RTCDataChannel>>,
    remote_description_set: bool,
    pending_ice: Vec<RTCIceCandidateInit>,
}

struct ActiveRoom {
    room_id: String,
    peer_id: Arc<RwLock<String>>,
    peer_name: String,
    signaling: SignalingClient,
    peers: Arc<RwLock<HashMap<String, PeerState>>>,
    audio_muted: Arc<AtomicBool>,
    video_enabled: Arc<AtomicBool>,
    output_volume: Arc<Mutex<f32>>,
    jitter: Arc<Mutex<AudioJitterBuffer>>,
    _capture_handle: Option<AudioCaptureHandle>,
    _playback_handle: Option<AudioPlaybackHandle>,
    _camera_handle: Option<VideoCaptureHandle>,
    stop_tasks: Arc<AtomicBool>,
}

impl ActiveRoom {
    async fn shutdown(&self) {
        self.stop_tasks.store(true, Ordering::SeqCst);
        self.signaling.close();
        let pcs: Vec<Arc<RTCPeerConnection>> = {
            let mut map = self.peers.write().await;
            map.drain().map(|(_, p)| p.pc).collect()
        };
        for pc in pcs {
            let _ = pc.close().await;
        }
    }
}

/// Top-level async controller shared between the Tauri IPC commands and the media engine.
pub struct MiroTalkController {
    settings: RwLock<ClientSettings>,
    active: RwLock<Option<ActiveRoom>>,
    event_tx: mpsc::UnboundedSender<AppEvent>,
}

impl MiroTalkController {
    pub fn new(event_tx: mpsc::UnboundedSender<AppEvent>) -> Self {
        let settings = ClientSettings::load();
        Self {
            settings: RwLock::new(settings),
            active: RwLock::new(None),
            event_tx,
        }
    }

    pub async fn get_settings(&self) -> ClientSettings {
        self.settings.read().await.clone()
    }

    pub async fn update_settings(&self, mut next: ClientSettings) -> Result<ClientSettings> {
        next.clamp();
        next.save()?;
        if let Some(room) = self.active.read().await.as_ref() {
            if let Ok(mut vol) = room.output_volume.lock() {
                *vol = next.output_volume;
            }
            if let Ok(mut jb) = room.jitter.lock() {
                jb.set_target_ms(next.jitter_buffer_ms);
            }
        }
        *self.settings.write().await = next.clone();
        Ok(next)
    }

    pub async fn join_room(&self, mut settings: ClientSettings) -> Result<()> {
        settings.clamp();
        if settings.room_id.trim().is_empty() {
            return Err(anyhow!("Please enter a room name."));
        }
        settings.save()?;
        *self.settings.write().await = settings.clone();

        // Leave any previous room cleanly first.
        self.leave_room().await;

        self.emit(AppEvent::ConnectionState {
            state: "connecting".into(),
            detail: Some(format!("Connecting to {}...", settings.server_url)),
        });

        let (signaling, mut sig_rx) = SignalingClient::connect(&settings.server_url)
            .await
            .context("Failed to connect to MiroTalk signaling server")?;

        // Build WebRTC MediaEngine with Opus 48 kHz + H.264 Baseline only (no VP8/VP9).
        let mut media_engine = MediaEngine::default();
        register_mirotalk_codecs(&mut media_engine)?;
        let mut registry = Registry::new();
        registry = register_default_interceptors(registry, &mut media_engine)?;
        let api = Arc::new(
            APIBuilder::new()
                .with_media_engine(media_engine)
                .with_interceptor_registry(registry)
                .build(),
        );

        // Decoupled local tracks (separate MediaStream IDs so remote browsers never delay audio for video).
        let audio_track = Arc::new(TrackLocalStaticSample::new(
            RTCRtpCodecCapability {
                mime_type: MIME_TYPE_OPUS.to_owned(),
                clock_rate: 48_000,
                channels: 2,
                sdp_fmtp_line: String::new(),
                rtcp_feedback: vec![],
            },
            "audio".to_owned(),
            "mirotalk-audio".to_owned(),
        ));

        let video_track = Arc::new(TrackLocalStaticSample::new(
            RTCRtpCodecCapability {
                mime_type: MIME_TYPE_H264.to_owned(),
                clock_rate: 90_000,
                channels: 0,
                sdp_fmtp_line:
                    "level-asymmetry-allowed=1;packetization-mode=1;profile-level-id=42e01f"
                        .to_owned(),
                rtcp_feedback: vec![],
            },
            "video".to_owned(),
            "mirotalk-video".to_owned(),
        ));

        let stop_tasks = Arc::new(AtomicBool::new(false));
        let audio_muted = Arc::new(AtomicBool::new(!settings.audio_enabled));
        let video_enabled = Arc::new(AtomicBool::new(settings.video_enabled));
        let output_volume = Arc::new(Mutex::new(settings.output_volume));
        let jitter = Arc::new(Mutex::new(AudioJitterBuffer::new(settings.jitter_buffer_ms)));

        // Start native WASAPI capture + playback.
        let (opus_tx, mut opus_rx) = mpsc::unbounded_channel::<Vec<u8>>();
        let (level_tx, mut level_rx) = mpsc::unbounded_channel::<f32>();

        let capture_handle = match start_capture(
            settings.mic_device_id.clone(),
            settings.wasapi_exclusive,
            audio_muted.clone(),
            opus_tx,
            level_tx,
        ) {
            Ok(h) => Some(h),
            Err(err) => {
                warn!("Audio capture init failed: {err}");
                self.emit(AppEvent::Error {
                    message: format!("Microphone error: {err}"),
                });
                None
            }
        };

        let playback_handle = match start_playback(
            settings.speaker_device_id.clone(),
            settings.wasapi_exclusive,
            output_volume.clone(),
            jitter.clone(),
        ) {
            Ok(h) => Some(h),
            Err(err) => {
                warn!("Audio playback init failed: {err}");
                self.emit(AppEvent::Error {
                    message: format!("Speaker error: {err}"),
                });
                None
            }
        };

        let capture_status = capture_handle
            .as_ref()
            .map(|h| h.status.clone())
            .unwrap_or(AudioStreamStatus {
                mode: ActiveAudioMode::Inactive,
                sample_rate: 48_000,
                channels: 1,
                buffer_ms: 0.0,
            });
        let playback_status = playback_handle
            .as_ref()
            .map(|h| h.status.clone())
            .unwrap_or(AudioStreamStatus {
                mode: ActiveAudioMode::Inactive,
                sample_rate: 48_000,
                channels: 2,
                buffer_ms: 0.0,
            });

        self.emit(AppEvent::AudioStatus {
            capture: capture_status.clone(),
            playback: playback_status.clone(),
        });

        // Start native Media Foundation camera capture + OpenH264 encoding.
        let (h264_tx, mut h264_rx) = mpsc::unbounded_channel::<Vec<u8>>();
        let (preview_tx, mut preview_rx) = mpsc::unbounded_channel::<Vec<u8>>();
        let camera_handle = match start_camera_capture(
            settings.camera_device_id.clone(),
            video_enabled.clone(),
            h264_tx,
            preview_tx,
        ) {
            Ok(h) => Some(h),
            Err(err) => {
                warn!("Camera capture init failed: {err}");
                None
            }
        };

        // Forward encoded 10 ms Opus frames into the WebRTC audio track.
        let audio_track_pump = audio_track.clone();
        let stop_audio_pump = stop_tasks.clone();
        tokio::spawn(async move {
            while !stop_audio_pump.load(Ordering::Relaxed) {
                let Some(opus_bytes) = opus_rx.recv().await else {
                    break;
                };
                let _ = audio_track_pump
                    .write_sample(&Sample {
                        data: Bytes::from(opus_bytes),
                        duration: Duration::from_millis(10),
                        ..Default::default()
                    })
                    .await;
            }
        });

        // Forward encoded OpenH264 frames into the WebRTC video track.
        let video_track_pump = video_track.clone();
        let stop_video_pump = stop_tasks.clone();
        tokio::spawn(async move {
            while !stop_video_pump.load(Ordering::Relaxed) {
                let Some(nal_bytes) = h264_rx.recv().await else {
                    break;
                };
                let _ = video_track_pump
                    .write_sample(&Sample {
                        data: Bytes::from(nal_bytes),
                        duration: Duration::from_millis(33),
                        ..Default::default()
                    })
                    .await;
            }
        });

        // Forward local mic meter & local camera preview JPEGs to UI.
        let ev_level = self.event_tx.clone();
        let stop_level = stop_tasks.clone();
        tokio::spawn(async move {
            while !stop_level.load(Ordering::Relaxed) {
                let Some(level) = level_rx.recv().await else {
                    break;
                };
                let _ = ev_level.send(AppEvent::MicLevel { level });
            }
        });

        let ev_preview = self.event_tx.clone();
        let stop_preview = stop_tasks.clone();
        tokio::spawn(async move {
            while !stop_preview.load(Ordering::Relaxed) {
                let Some(jpg) = preview_rx.recv().await else {
                    break;
                };
                let data_url = format!("data:image/jpeg;base64,{}", BASE64.encode(&jpg));
                let _ = ev_preview.send(AppEvent::LocalVideoFrame { data_url });
            }
        });

        // Periodic telemetry (jitter buffer depth & WASAPI mode) to UI HUD.
        let ev_stats = self.event_tx.clone();
        let jb_stats = jitter.clone();
        let stop_stats = stop_tasks.clone();
        tokio::spawn(async move {
            let mut ticker = tokio::time::interval(Duration::from_secs(1));
            while !stop_stats.load(Ordering::Relaxed) {
                ticker.tick().await;
                if let Ok(jb) = jb_stats.lock() {
                    let s = jb.stats();
                    let _ = ev_stats.send(AppEvent::LatencyStats {
                        jitter_buffered_ms: s.buffered_ms,
                        jitter_target_ms: (s.target_frames as u16) * 10,
                        underruns: s.underruns,
                        late_drops: s.late_drops,
                        capture_mode: capture_status.mode,
                        playback_mode: playback_status.mode,
                        capture_buffer_ms: capture_status.buffer_ms,
                        playback_buffer_ms: playback_status.buffer_ms,
                    });
                }
            }
        });

        let peers: Arc<RwLock<HashMap<String, PeerState>>> = Arc::new(RwLock::new(HashMap::new()));
        let peer_id_slot = Arc::new(RwLock::new(String::new()));
        let peer_uuid = Uuid::new_v4().to_string();

        // Spawn Socket.IO signaling event loop.
        let sig_for_loop = signaling.clone();
        let peers_for_loop = peers.clone();
        let peer_id_for_loop = peer_id_slot.clone();
        let ev_for_loop = self.event_tx.clone();
        let jitter_for_loop = jitter.clone();
        let stop_for_loop = stop_tasks.clone();
        let room_id_loop = settings.room_id.clone();
        let peer_name_loop = settings.peer_name.clone();
        let initial_audio = settings.audio_enabled;
        let initial_video = settings.video_enabled;

        tokio::spawn(async move {
            while !stop_for_loop.load(Ordering::Relaxed) {
                let Some(event) = sig_rx.recv().await else {
                    break;
                };
                match event {
                    SignalingEvent::Connected { socket_id } => {
                        *peer_id_for_loop.write().await = socket_id.clone();
                        let _ = ev_for_loop.send(AppEvent::ConnectionState {
                            state: "connected".into(),
                            detail: Some(format!("Joining room {room_id_loop}...")),
                        });
                        if let Err(err) = sig_for_loop.join_room(
                            &room_id_loop,
                            &peer_name_loop,
                            &peer_uuid,
                            initial_video,
                            initial_audio,
                        ) {
                            let _ = ev_for_loop.send(AppEvent::Error {
                                message: format!("Failed to join room: {err}"),
                            });
                        }
                    }
                    SignalingEvent::ServerInfo { is_presenter, .. } => {
                        let pid = peer_id_for_loop.read().await.clone();
                        let _ = ev_for_loop.send(AppEvent::RoomJoined {
                            room_id: room_id_loop.clone(),
                            peer_id: pid,
                            is_presenter,
                        });
                    }
                    SignalingEvent::AddPeer(add_ev) => {
                        if let Err(err) = handle_add_peer(
                            add_ev,
                            api.clone(),
                            sig_for_loop.clone(),
                            peers_for_loop.clone(),
                            audio_track.clone(),
                            video_track.clone(),
                            jitter_for_loop.clone(),
                            ev_for_loop.clone(),
                            stop_for_loop.clone(),
                        )
                        .await
                        {
                            warn!("handle_add_peer error: {err}");
                            let _ = ev_for_loop.send(AppEvent::Error {
                                message: format!("Peer setup error: {err}"),
                            });
                        }
                    }
                    SignalingEvent::SessionDescription(sd_ev) => {
                        if let Err(err) = handle_session_description(
                            sd_ev,
                            sig_for_loop.clone(),
                            peers_for_loop.clone(),
                        )
                        .await
                        {
                            warn!("handle_session_description error: {err}");
                            let _ = ev_for_loop.send(AppEvent::Error {
                                message: format!("WebRTC negotiation error: {err}"),
                            });
                        }
                    }
                    SignalingEvent::IceCandidate(ic_ev) => {
                        if let Err(err) = handle_ice_candidate(ic_ev, peers_for_loop.clone()).await
                        {
                            debug!("handle_ice_candidate error: {err}");
                        }
                    }
                    SignalingEvent::RemovePeer { peer_id } => {
                        if let Some(removed) = peers_for_loop.write().await.remove(&peer_id) {
                            let _ = removed.pc.close().await;
                        }
                        let _ = ev_for_loop.send(AppEvent::PeerLeft { peer_id });
                    }
                    SignalingEvent::PeerStatus(ps) => {
                        let _ = ev_for_loop.send(AppEvent::PeerStatus {
                            peer_id: ps.peer_id,
                            element: ps.element,
                            status: ps.status,
                        });
                    }
                    SignalingEvent::ChatMessage(msg) => {
                        let _ = ev_for_loop.send(AppEvent::ChatMessage {
                            from: msg.from,
                            text: msg.text,
                            is_self: false,
                        });
                    }
                    SignalingEvent::RoomError(msg) => {
                        let _ = ev_for_loop.send(AppEvent::Error { message: msg });
                    }
                    SignalingEvent::Disconnected(reason) => {
                        if !stop_for_loop.load(Ordering::Relaxed) {
                            let _ = ev_for_loop.send(AppEvent::ConnectionState {
                                state: "disconnected".into(),
                                detail: Some(reason),
                            });
                        }
                        break;
                    }
                }
            }
        });

        *self.active.write().await = Some(ActiveRoom {
            room_id: settings.room_id,
            peer_id: peer_id_slot,
            peer_name: settings.peer_name,
            signaling,
            peers,
            audio_muted,
            video_enabled,
            output_volume,
            jitter,
            _capture_handle: capture_handle,
            _playback_handle: playback_handle,
            _camera_handle: camera_handle,
            stop_tasks,
        });

        Ok(())
    }

    pub async fn leave_room(&self) {
        if let Some(room) = self.active.write().await.take() {
            room.shutdown().await;
            self.emit(AppEvent::ConnectionState {
                state: "disconnected".into(),
                detail: None,
            });
        }
    }

    pub async fn set_audio_enabled(&self, enabled: bool) -> Result<()> {
        {
            let mut s = self.settings.write().await;
            s.audio_enabled = enabled;
            let _ = s.save();
        }
        if let Some(room) = self.active.read().await.as_ref() {
            room.audio_muted.store(!enabled, Ordering::Relaxed);
            let pid = room.peer_id.read().await.clone();
            let _ = room
                .signaling
                .emit_peer_status(&room.room_id, &pid, &room.peer_name, "audio", enabled);
        }
        Ok(())
    }

    pub async fn set_video_enabled(&self, enabled: bool) -> Result<()> {
        {
            let mut s = self.settings.write().await;
            s.video_enabled = enabled;
            let _ = s.save();
        }
        if let Some(room) = self.active.read().await.as_ref() {
            room.video_enabled.store(enabled, Ordering::Relaxed);
            if enabled && let Some(cam) = room._camera_handle.as_ref() {
                cam.request_keyframe();
            }
            let pid = room.peer_id.read().await.clone();
            let _ = room
                .signaling
                .emit_peer_status(&room.room_id, &pid, &room.peer_name, "video", enabled);
        }
        Ok(())
    }

    pub async fn send_chat(&self, text: String) -> Result<()> {
        let trimmed = text.trim();
        if trimmed.is_empty() {
            return Ok(());
        }
        let guard = self.active.read().await;
        let Some(room) = guard.as_ref() else {
            return Err(anyhow!("Not connected to a room"));
        };
        let payload = json!({
            "type": "chat",
            "from": room.peer_name,
            "name": room.peer_name,
            "to": "all",
            "to_peer_id": "all",
            "msg": trimmed,
            "privateMsg": false,
        })
        .to_string();

        let peers = room.peers.read().await;
        for peer in peers.values() {
            if let Some(dc) = &peer.chat_dc {
                let _ = dc.send_text(payload.clone()).await;
            }
        }
        self.emit(AppEvent::ChatMessage {
            from: room.peer_name.clone(),
            text: trimmed.to_string(),
            is_self: true,
        });
        Ok(())
    }

    fn emit(&self, ev: AppEvent) {
        let _ = self.event_tx.send(ev);
    }
}

#[allow(clippy::too_many_arguments)]
async fn handle_add_peer(
    ev: AddPeerEvent,
    api: Arc<webrtc::api::API>,
    signaling: SignalingClient,
    peers: Arc<RwLock<HashMap<String, PeerState>>>,
    audio_track: Arc<TrackLocalStaticSample>,
    video_track: Arc<TrackLocalStaticSample>,
    jitter: Arc<Mutex<AudioJitterBuffer>>,
    event_tx: mpsc::UnboundedSender<AppEvent>,
    stop_tasks: Arc<AtomicBool>,
) -> Result<()> {
    let peer_id = ev.peer_id.clone();
    info!(
        "Peer joined: {} ({}), should_create_offer={}",
        ev.peer_name, peer_id, ev.should_create_offer
    );

    let _ = event_tx.send(AppEvent::PeerJoined {
        peer_id: peer_id.clone(),
        peer_name: ev.peer_name.clone(),
    });

    let ice_servers: Vec<RTCIceServer> = ev
        .ice_servers
        .into_iter()
        .map(|s| RTCIceServer {
            urls: s.urls.into_vec(),
            username: s.username.unwrap_or_default(),
            credential: s.credential.unwrap_or_default(),
        })
        .collect();

    let pc = Arc::new(
        api.new_peer_connection(RTCConfiguration {
            ice_servers,
            ..Default::default()
        })
        .await?,
    );

    // Publish decoupled local audio & video tracks.
    let _ = pc
        .add_track(Arc::clone(&audio_track) as Arc<dyn TrackLocal + Send + Sync>)
        .await?;
    let _ = pc
        .add_track(Arc::clone(&video_track) as Arc<dyn TrackLocal + Send + Sync>)
        .await?;

    // Relay gathered ICE candidates via MiroTalk Socket.IO `relayICE`.
    let sig_ice = signaling.clone();
    let pid_ice = peer_id.clone();
    pc.on_ice_candidate(Box::new(move |cand| {
        let sig = sig_ice.clone();
        let pid = pid_ice.clone();
        Box::pin(async move {
            if let Some(c) = cand
                && let Ok(init) = c.to_json()
                && !init.candidate.is_empty()
            {
                let _ = sig.relay_ice(
                    &pid,
                    &init.candidate,
                    init.sdp_mline_index,
                    init.sdp_mid.as_deref(),
                );
            }
        })
    }));

    // Track connection state changes for UI status pill.
    let ev_state = event_tx.clone();
    let pid_state = peer_id.clone();
    pc.on_peer_connection_state_change(Box::new(move |state| {
        info!("Peer {pid_state} connection state: {state:?}");
        let _ = ev_state.send(AppEvent::PeerConnectionState {
            peer_id: pid_state.clone(),
            state: format!("{state:?}").to_lowercase(),
        });
        Box::pin(async {})
    }));

    // Wire incoming DataChannel (MiroTalk browser chat messages).
    let ev_dc = event_tx.clone();
    let peers_dc = peers.clone();
    let pid_dc = peer_id.clone();
    pc.on_data_channel(Box::new(move |dc: Arc<RTCDataChannel>| {
        let ev = ev_dc.clone();
        let peers_map = peers_dc.clone();
        let pid = pid_dc.clone();
        Box::pin(async move {
            if dc.label() == "mirotalk_chat_channel" {
                wire_chat_data_channel(dc.clone(), ev);
                if let Some(state) = peers_map.write().await.get_mut(&pid) {
                    state.chat_dc = Some(dc);
                }
            } else {
                debug!("Ignoring non-chat DataChannel '{}' from {pid}", dc.label());
            }
        })
    }));

    // Handle incoming remote Opus audio & H.264 video tracks.
    let pc_for_pli = Arc::downgrade(&pc);
    let pid_track = peer_id.clone();
    let ev_track = event_tx.clone();
    let stop_track = stop_tasks.clone();
    pc.on_track(Box::new(move |track, _receiver, _transceiver| {
        let mime = track.codec().capability.mime_type.to_ascii_lowercase();
        let jitter_cl = jitter.clone();
        let ev_cl = ev_track.clone();
        let pid_cl = pid_track.clone();
        let stop_cl = stop_track.clone();
        let pc_weak = pc_for_pli.clone();

        Box::pin(async move {
            if mime.contains("opus") {
                info!("Subscribed to remote Opus audio from {pid_cl}");
                tokio::spawn(async move {
                    let mut logged_first = false;
                    while !stop_cl.load(Ordering::Relaxed) {
                        match track.read_rtp().await {
                            Ok((pkt, _)) => {
                                if !pkt.payload.is_empty() {
                                    if !logged_first {
                                        logged_first = true;
                                        info!(
                                            "Received first remote Opus audio packet from {pid_cl} ({} bytes)",
                                            pkt.payload.len()
                                        );
                                    }
                                    if let Ok(mut jb) = jitter_cl.lock() {
                                        jb.push(pkt.header.sequence_number, pkt.payload.to_vec());
                                    }
                                }
                            }
                            Err(_) => break,
                        }
                    }
                });
            } else if mime.contains("h264") {
                info!("Subscribed to remote H.264 video from {pid_cl}");
                let ssrc = track.ssrc();
                // Request an immediate keyframe and periodic keyframes so browser video starts instantly.
                let stop_pli = stop_cl.clone();
                tokio::spawn(async move {
                    let mut ticker = tokio::time::interval(Duration::from_secs(3));
                    while !stop_pli.load(Ordering::Relaxed) {
                        ticker.tick().await;
                        let Some(pc_strong) = pc_weak.upgrade() else {
                            break;
                        };
                        let pli = PictureLossIndication {
                            sender_ssrc: 0,
                            media_ssrc: ssrc,
                        };
                        if pc_strong.write_rtcp(&[Box::new(pli)]).await.is_err() {
                            break;
                        }
                    }
                });

                tokio::spawn(async move {
                    let mut depacketizer = H264RtpDepacketizer::new();
                    let Ok(mut decoder) = H264VideoDecoder::new() else {
                        warn!("Failed to create OpenH264 decoder for {pid_cl}");
                        return;
                    };
                    let mut last_emit = Instant::now() - Duration::from_secs(1);
                    let mut logged_first = false;

                    while !stop_cl.load(Ordering::Relaxed) {
                        match track.read_rtp().await {
                            Ok((pkt, _)) => {
                                if let Some(au) = depacketizer.push_packet(
                                    &pkt.payload,
                                    pkt.header.timestamp,
                                    pkt.header.marker,
                                ) && let Ok(Some((w, h, rgb))) = decoder.decode_to_rgb(&au)
                                    && last_emit.elapsed() >= Duration::from_millis(33)
                                {
                                    if !logged_first {
                                        logged_first = true;
                                        info!(
                                            "Decoded first remote H.264 frame from {pid_cl} ({w}x{h})"
                                        );
                                    }
                                    last_emit = Instant::now();
                                    if let Ok(jpg) = rgb_to_jpeg(&rgb, w as u32, h as u32, 74) {
                                        let data_url = format!(
                                            "data:image/jpeg;base64,{}",
                                            BASE64.encode(&jpg)
                                        );
                                        let _ = ev_cl.send(AppEvent::RemoteVideoFrame {
                                            peer_id: pid_cl.clone(),
                                            data_url,
                                        });
                                    }
                                }
                            }
                            Err(_) => break,
                        }
                    }
                });
            } else {
                debug!("Ignoring unsupported remote track codec: {mime}");
            }
        })
    }));

    let chat_dc = if ev.should_create_offer {
        let dc = pc.create_data_channel("mirotalk_chat_channel", None).await?;
        wire_chat_data_channel(dc.clone(), event_tx.clone());
        Some(dc)
    } else {
        None
    };

    peers.write().await.insert(
        peer_id.clone(),
        PeerState {
            pc: pc.clone(),
            chat_dc,
            remote_description_set: false,
            pending_ice: Vec::new(),
        },
    );

    if ev.should_create_offer {
        let offer = pc.create_offer(None).await?;
        pc.set_local_description(offer.clone()).await?;
        let tuned_sdp = apply_music_opus_sdp(&offer.sdp);
        signaling.relay_sdp(&peer_id, "offer", &tuned_sdp)?;
    }

    Ok(())
}

fn wire_chat_data_channel(dc: Arc<RTCDataChannel>, event_tx: mpsc::UnboundedSender<AppEvent>) {
    dc.on_message(Box::new(move |msg: DataChannelMessage| {
        let ev = event_tx.clone();
        Box::pin(async move {
            if let Ok(text) = std::str::from_utf8(&msg.data)
                && let Ok(val) = serde_json::from_str::<serde_json::Value>(text)
                && val.get("type").and_then(|v| v.as_str()) == Some("chat")
                && let Some(body) = val.get("msg").and_then(|v| v.as_str())
            {
                let from = val
                    .get("from")
                    .or_else(|| val.get("name"))
                    .and_then(|v| v.as_str())
                    .unwrap_or("Participant")
                    .to_string();
                let _ = ev.send(AppEvent::ChatMessage {
                    from,
                    text: body.to_string(),
                    is_self: false,
                });
            }
        })
    }));
}

async fn handle_session_description(
    ev: SessionDescriptionEvent,
    signaling: SignalingClient,
    peers: Arc<RwLock<HashMap<String, PeerState>>>,
) -> Result<()> {
    let tuned_sdp = apply_music_opus_sdp(&ev.sdp);
    let desc = match ev.sdp_type.as_str() {
        "offer" => RTCSessionDescription::offer(tuned_sdp)?,
        "answer" => RTCSessionDescription::answer(tuned_sdp)?,
        other => return Err(anyhow!("unsupported SDP type: {other}")),
    };

    let pc = {
        let map = peers.read().await;
        map.get(&ev.peer_id)
            .ok_or_else(|| anyhow!("missing peer {} for SDP", ev.peer_id))?
            .pc
            .clone()
    };

    pc.set_remote_description(desc).await?;

    let queued_ice = {
        let mut map = peers.write().await;
        if let Some(state) = map.get_mut(&ev.peer_id) {
            state.remote_description_set = true;
            std::mem::take(&mut state.pending_ice)
        } else {
            Vec::new()
        }
    };

    for ice in queued_ice {
        if let Err(err) = pc.add_ice_candidate(ice).await {
            debug!("queued add_ice_candidate error for {}: {err}", ev.peer_id);
        }
    }

    if ev.sdp_type == "offer" {
        let answer = pc.create_answer(None).await?;
        pc.set_local_description(answer.clone()).await?;
        let tuned_sdp = apply_music_opus_sdp(&answer.sdp);
        signaling.relay_sdp(&ev.peer_id, "answer", &tuned_sdp)?;
    }

    Ok(())
}

async fn handle_ice_candidate(
    ev: IceCandidateEvent,
    peers: Arc<RwLock<HashMap<String, PeerState>>>,
) -> Result<()> {
    let init = RTCIceCandidateInit {
        candidate: ev.candidate,
        sdp_mid: ev.sdp_mid,
        sdp_mline_index: ev.sdp_mline_index,
        username_fragment: None,
    };

    let pc_ready = {
        let mut map = peers.write().await;
        let Some(state) = map.get_mut(&ev.peer_id) else {
            return Ok(());
        };
        if !state.remote_description_set {
            state.pending_ice.push(init);
            return Ok(());
        }
        state.pc.clone()
    };

    pc_ready.add_ice_candidate(init).await?;
    Ok(())
}

/// Register only Opus 48 kHz and H.264 Baseline codecs so browsers/iOS Safari never negotiate VP8/VP9.
pub(crate) fn register_mirotalk_codecs(media_engine: &mut MediaEngine) -> Result<()> {
    media_engine.register_codec(
        RTCRtpCodecParameters {
            capability: RTCRtpCodecCapability {
                mime_type: MIME_TYPE_OPUS.to_owned(),
                clock_rate: 48_000,
                channels: 2,
                sdp_fmtp_line:
                    "minptime=10;useinbandfec=0;usedtx=0;cbr=1;maxaveragebitrate=128000".to_owned(),
                rtcp_feedback: vec![],
            },
            payload_type: 111,
            ..Default::default()
        },
        RTPCodecType::Audio,
    )?;

    let video_rtcp_feedback = vec![
        RTCPFeedback {
            typ: "goog-remb".to_owned(),
            parameter: String::new(),
        },
        RTCPFeedback {
            typ: "ccm".to_owned(),
            parameter: "fir".to_owned(),
        },
        RTCPFeedback {
            typ: "nack".to_owned(),
            parameter: String::new(),
        },
        RTCPFeedback {
            typ: "nack".to_owned(),
            parameter: "pli".to_owned(),
        },
    ];

    for (payload_type, sdp_fmtp_line) in [
        (
            102,
            "level-asymmetry-allowed=1;packetization-mode=1;profile-level-id=42e01f",
        ),
        (
            125,
            "level-asymmetry-allowed=1;packetization-mode=1;profile-level-id=42001f",
        ),
        (
            108,
            "level-asymmetry-allowed=1;packetization-mode=0;profile-level-id=42e01f",
        ),
        (
            127,
            "level-asymmetry-allowed=1;packetization-mode=0;profile-level-id=42001f",
        ),
    ] {
        media_engine.register_codec(
            RTCRtpCodecParameters {
                capability: RTCRtpCodecCapability {
                    mime_type: MIME_TYPE_H264.to_owned(),
                    clock_rate: 90_000,
                    channels: 0,
                    sdp_fmtp_line: sdp_fmtp_line.to_owned(),
                    rtcp_feedback: video_rtcp_feedback.clone(),
                },
                payload_type,
                ..Default::default()
            },
            RTPCodecType::Video,
        )?;
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn offer_answer_loopback_uses_opus_and_h264_only() {
        let make_pc = || async {
            let mut me = MediaEngine::default();
            register_mirotalk_codecs(&mut me).unwrap();
            let reg = register_default_interceptors(Registry::new(), &mut me).unwrap();
            let api = APIBuilder::new()
                .with_media_engine(me)
                .with_interceptor_registry(reg)
                .build();
            api.new_peer_connection(RTCConfiguration::default())
                .await
                .unwrap()
        };

        let pc1 = make_pc().await;
        let pc2 = make_pc().await;

        let make_tracks = || {
            let audio = Arc::new(TrackLocalStaticSample::new(
                RTCRtpCodecCapability {
                    mime_type: MIME_TYPE_OPUS.to_owned(),
                    clock_rate: 48_000,
                    channels: 2,
                    sdp_fmtp_line: String::new(),
                    rtcp_feedback: vec![],
                },
                "audio".to_owned(),
                "mirotalk-audio".to_owned(),
            ));
            let video = Arc::new(TrackLocalStaticSample::new(
                RTCRtpCodecCapability {
                    mime_type: MIME_TYPE_H264.to_owned(),
                    clock_rate: 90_000,
                    channels: 0,
                    sdp_fmtp_line:
                        "level-asymmetry-allowed=1;packetization-mode=1;profile-level-id=42e01f"
                            .to_owned(),
                    rtcp_feedback: vec![],
                },
                "video".to_owned(),
                "mirotalk-video".to_owned(),
            ));
            (audio, video)
        };

        let (a1, v1) = make_tracks();
        pc1.add_track(a1 as Arc<dyn TrackLocal + Send + Sync>)
            .await
            .unwrap();
        pc1.add_track(v1 as Arc<dyn TrackLocal + Send + Sync>)
            .await
            .unwrap();
        pc1.create_data_channel("mirotalk_chat_channel", None)
            .await
            .unwrap();

        let (a2, v2) = make_tracks();
        pc2.add_track(a2 as Arc<dyn TrackLocal + Send + Sync>)
            .await
            .unwrap();
        pc2.add_track(v2 as Arc<dyn TrackLocal + Send + Sync>)
            .await
            .unwrap();

        let offer = pc1.create_offer(None).await.unwrap();
        pc1.set_local_description(offer.clone()).await.unwrap();
        let tuned_offer_sdp = apply_music_opus_sdp(&offer.sdp);
        assert!(tuned_offer_sdp.contains("opus/48000"));
        assert!(tuned_offer_sdp.contains("H264/90000"));
        assert!(tuned_offer_sdp.contains("a=ptime:10"));
        assert!(!tuned_offer_sdp.contains("VP8"));
        assert!(!tuned_offer_sdp.contains("VP9"));

        pc2.set_remote_description(RTCSessionDescription::offer(tuned_offer_sdp).unwrap())
            .await
            .unwrap();
        let answer = pc2.create_answer(None).await.unwrap();
        pc2.set_local_description(answer.clone()).await.unwrap();
        let tuned_answer_sdp = apply_music_opus_sdp(&answer.sdp);
        assert!(tuned_answer_sdp.contains("opus/48000"));
        assert!(tuned_answer_sdp.contains("H264/90000"));
        assert!(tuned_answer_sdp.contains("a=ptime:10"));
        assert!(!tuned_answer_sdp.contains("VP8"));
        assert!(!tuned_answer_sdp.contains("VP9"));

        pc1.set_remote_description(RTCSessionDescription::answer(tuned_answer_sdp).unwrap())
            .await
            .unwrap();

        let _ = pc1.close().await;
        let _ = pc2.close().await;
    }
}
