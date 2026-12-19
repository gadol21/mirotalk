//! Native Engine.IO v4 / Socket.IO v4 WebSocket client implementing MiroTalk P2P signaling.

use anyhow::{Context, Result, anyhow};
use futures_util::{SinkExt, StreamExt};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::HashMap;
use tokio::sync::mpsc;
use tokio_tungstenite::tungstenite::Message;
use tracing::{debug, info, warn};
use url::Url;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct IceServerConfig {
    pub urls: IceUrls,
    #[serde(default)]
    pub username: Option<String>,
    #[serde(default)]
    pub credential: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(untagged)]
pub enum IceUrls {
    Single(String),
    Multiple(Vec<String>),
}

impl IceUrls {
    pub fn into_vec(self) -> Vec<String> {
        match self {
            Self::Single(s) => vec![s],
            Self::Multiple(v) => v,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PeerSummary {
    #[serde(default)]
    pub peer_name: String,
    #[serde(default)]
    pub peer_video: bool,
    #[serde(default)]
    pub peer_audio: bool,
    #[serde(default)]
    pub peer_video_status: bool,
    #[serde(default)]
    pub peer_audio_status: bool,
}

#[derive(Debug, Clone)]
pub struct AddPeerEvent {
    pub peer_id: String,
    pub peer_name: String,
    pub should_create_offer: bool,
    pub ice_servers: Vec<IceServerConfig>,
}

#[derive(Debug, Clone)]
pub struct SessionDescriptionEvent {
    pub peer_id: String,
    pub sdp_type: String,
    pub sdp: String,
}

#[derive(Debug, Clone)]
pub struct IceCandidateEvent {
    pub peer_id: String,
    pub candidate: String,
    pub sdp_mline_index: Option<u16>,
    pub sdp_mid: Option<String>,
}

#[derive(Debug, Clone)]
pub struct PeerStatusEvent {
    pub peer_id: String,
    pub element: String,
    pub status: bool,
}

#[derive(Debug, Clone)]
pub struct ChatMessageEvent {
    pub from: String,
    pub text: String,
    pub timestamp: String,
}

#[derive(Debug, Clone)]
pub enum SignalingEvent {
    Connected { socket_id: String },
    ServerInfo { is_presenter: bool, peers_count: usize },
    AddPeer(AddPeerEvent),
    RemovePeer { peer_id: String },
    SessionDescription(SessionDescriptionEvent),
    IceCandidate(IceCandidateEvent),
    PeerStatus(PeerStatusEvent),
    ChatMessage(ChatMessageEvent),
    RoomError(String),
    Disconnected(String),
}

#[derive(Clone)]
pub struct SignalingClient {
    tx: mpsc::UnboundedSender<String>,
}

impl SignalingClient {
    /// Connect to a MiroTalk server (e.g. `https://meet.nuritagami.com`) over Socket.IO v4 WebSocket.
    pub async fn connect(
        server_url: &str,
    ) -> Result<(Self, mpsc::UnboundedReceiver<SignalingEvent>)> {
        let ws_url = build_socketio_ws_url(server_url)?;
        info!("Connecting to MiroTalk signaling at {ws_url}");

        let (ws_stream, _) = tokio_tungstenite::connect_async(&ws_url)
            .await
            .with_context(|| format!("failed to connect WebSocket to {ws_url}"))?;

        let (mut write, mut read) = ws_stream.split();
        let (out_tx, mut out_rx) = mpsc::unbounded_channel::<String>();
        let (ev_tx, ev_rx) = mpsc::unbounded_channel::<SignalingEvent>();

        let write_tx_clone = out_tx.clone();
        tokio::spawn(async move {
            while let Some(frame) = out_rx.recv().await {
                if let Err(err) = write.send(Message::Text(frame.into())).await {
                    warn!("Signaling WebSocket write failed: {err}");
                    break;
                }
            }
            let _ = write.close().await;
        });

        tokio::spawn(async move {
            while let Some(msg_res) = read.next().await {
                match msg_res {
                    Ok(Message::Text(text)) => {
                        let raw = text.as_str();
                        if let Err(err) = handle_eio_frame(raw, &write_tx_clone, &ev_tx) {
                            warn!("Error handling Socket.IO frame: {err}");
                        }
                    }
                    Ok(Message::Close(frame)) => {
                        let reason = frame
                            .map(|f| f.reason.to_string())
                            .unwrap_or_else(|| "connection closed".into());
                        let _ = ev_tx.send(SignalingEvent::Disconnected(reason));
                        break;
                    }
                    Ok(_) => {}
                    Err(err) => {
                        let _ = ev_tx.send(SignalingEvent::Disconnected(err.to_string()));
                        break;
                    }
                }
            }
        });

        Ok((Self { tx: out_tx }, ev_rx))
    }

    pub fn emit(&self, event: &str, payload: Value) -> Result<()> {
        let packet = encode_sio_event(event, &payload)?;
        self.tx
            .send(packet)
            .map_err(|_| anyhow!("signaling channel closed"))
    }

    pub fn join_room(
        &self,
        channel: &str,
        peer_name: &str,
        peer_uuid: &str,
        video_enabled: bool,
        audio_enabled: bool,
    ) -> Result<()> {
        self.emit(
            "join",
            json!({
                "channel": channel,
                "channel_password": "",
                "peer_uuid": peer_uuid,
                "peer_name": peer_name,
                "peer_avatar": "",
                "peer_video": true,
                "peer_audio": true,
                "peer_video_status": video_enabled,
                "peer_audio_status": audio_enabled,
                "peer_screen_status": false,
                "peer_hand_status": false,
                "peer_rec_status": false,
                "peer_privacy_status": false,
                "peer_info": {
                    "osName": "Windows",
                    "osVersion": "11",
                    "browserName": "MiroTalk Native",
                    "browserVersion": env!("CARGO_PKG_VERSION"),
                },
                "userAgent": format!("MiroTalkNativeWindows/{}", env!("CARGO_PKG_VERSION")),
            }),
        )
    }

    pub fn relay_sdp(&self, peer_id: &str, sdp_type: &str, sdp: &str) -> Result<()> {
        self.emit(
            "relaySDP",
            json!({
                "peer_id": peer_id,
                "session_description": {
                    "type": sdp_type,
                    "sdp": sdp,
                }
            }),
        )
    }

    pub fn relay_ice(
        &self,
        peer_id: &str,
        candidate: &str,
        sdp_mline_index: Option<u16>,
        sdp_mid: Option<&str>,
    ) -> Result<()> {
        self.emit(
            "relayICE",
            json!({
                "peer_id": peer_id,
                "ice_candidate": {
                    "candidate": candidate,
                    "sdpMLineIndex": sdp_mline_index,
                    "sdpMid": sdp_mid,
                }
            }),
        )
    }

    pub fn emit_peer_status(
        &self,
        room_id: &str,
        peer_id: &str,
        peer_name: &str,
        element: &str,
        status: bool,
    ) -> Result<()> {
        self.emit(
            "peerStatus",
            json!({
                "room_id": room_id,
                "peer_id": peer_id,
                "peer_name": peer_name,
                "element": element,
                "status": status,
                "extras": {},
            }),
        )
    }

    pub fn close(&self) {
        let _ = self.tx.send("41".to_string());
    }
}

pub fn build_socketio_ws_url(server_url: &str) -> Result<String> {
    let mut url = Url::parse(server_url.trim())
        .with_context(|| format!("invalid server URL: {server_url}"))?;
    match url.scheme() {
        "https" => url.set_scheme("wss").map_err(|_| anyhow!("invalid wss scheme"))?,
        "http" => url.set_scheme("ws").map_err(|_| anyhow!("invalid ws scheme"))?,
        "wss" | "ws" => {}
        other => return Err(anyhow!("unsupported URL scheme: {other}")),
    }
    url.set_path("/socket.io/");
    url.set_query(Some("EIO=4&transport=websocket"));
    Ok(url.to_string())
}

pub fn encode_sio_event(event: &str, payload: &Value) -> Result<String> {
    let array = serde_json::to_string(&json!([event, payload]))?;
    Ok(format!("42{array}"))
}

pub fn decode_sio_event(frame: &str) -> Option<(String, Value)> {
    let body = frame.strip_prefix("42")?;
    let parsed: Vec<Value> = serde_json::from_str(body).ok()?;
    let event = parsed.first()?.as_str()?.to_string();
    let payload = parsed.get(1).cloned().unwrap_or(Value::Null);
    Some((event, payload))
}

fn handle_eio_frame(
    raw: &str,
    out_tx: &mpsc::UnboundedSender<String>,
    ev_tx: &mpsc::UnboundedSender<SignalingEvent>,
) -> Result<()> {
    if raw.starts_with('0') {
        // Engine.IO OPEN -> immediately open Socket.IO default namespace "/"
        debug!("Engine.IO open received; sending Socket.IO connect (40)");
        let _ = out_tx.send("40".to_string());
        return Ok(());
    }
    if raw == "2" {
        // Engine.IO PING -> PONG
        let _ = out_tx.send("3".to_string());
        return Ok(());
    }
    if let Some(connect_body) = raw.strip_prefix("40") {
        let socket_id = serde_json::from_str::<Value>(connect_body)
            .ok()
            .and_then(|v| v.get("sid").and_then(Value::as_str).map(ToString::to_string))
            .unwrap_or_default();
        info!("Socket.IO namespace connected (sid={socket_id})");
        let _ = ev_tx.send(SignalingEvent::Connected { socket_id });
        return Ok(());
    }
    if let Some((event, payload)) = decode_sio_event(raw) {
        dispatch_sio_event(&event, payload, ev_tx);
    }
    Ok(())
}

fn dispatch_sio_event(
    event: &str,
    payload: Value,
    ev_tx: &mpsc::UnboundedSender<SignalingEvent>,
) {
    match event {
        "serverInfo" => {
            let is_presenter = payload
                .get("is_presenter")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let peers_count = payload
                .get("peers_count")
                .and_then(Value::as_u64)
                .unwrap_or(1) as usize;
            let _ = ev_tx.send(SignalingEvent::ServerInfo {
                is_presenter,
                peers_count,
            });
        }
        "addPeer" => {
            let peer_id = payload
                .get("peer_id")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let should_create_offer = payload
                .get("should_create_offer")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let ice_servers: Vec<IceServerConfig> = payload
                .get("iceServers")
                .cloned()
                .and_then(|v| serde_json::from_value(v).ok())
                .unwrap_or_default();
            let peers_map: HashMap<String, PeerSummary> = payload
                .get("peers")
                .cloned()
                .and_then(|v| serde_json::from_value(v).ok())
                .unwrap_or_default();
            let peer_name = peers_map
                .get(&peer_id)
                .map(|p| p.peer_name.clone())
                .filter(|n| !n.is_empty())
                .unwrap_or_else(|| "Participant".to_string());
            if !peer_id.is_empty() {
                let _ = ev_tx.send(SignalingEvent::AddPeer(AddPeerEvent {
                    peer_id,
                    peer_name,
                    should_create_offer,
                    ice_servers,
                }));
            }
        }
        "removePeer" => {
            if let Some(peer_id) = payload.get("peer_id").and_then(Value::as_str) {
                let _ = ev_tx.send(SignalingEvent::RemovePeer {
                    peer_id: peer_id.to_string(),
                });
            }
        }
        "sessionDescription" => {
            let peer_id = payload
                .get("peer_id")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            if let Some(sd) = payload.get("session_description") {
                let sdp_type = sd
                    .get("type")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                let sdp = sd
                    .get("sdp")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                if !peer_id.is_empty() && !sdp.is_empty() {
                    let _ = ev_tx.send(SignalingEvent::SessionDescription(
                        SessionDescriptionEvent {
                            peer_id,
                            sdp_type,
                            sdp,
                        },
                    ));
                }
            }
        }
        "iceCandidate" => {
            let peer_id = payload
                .get("peer_id")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            if let Some(ic) = payload.get("ice_candidate") {
                let candidate = ic
                    .get("candidate")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                let sdp_mline_index = ic
                    .get("sdpMLineIndex")
                    .and_then(Value::as_u64)
                    .map(|n| n as u16);
                let sdp_mid = ic
                    .get("sdpMid")
                    .and_then(Value::as_str)
                    .map(ToString::to_string);
                if !peer_id.is_empty() && !candidate.is_empty() {
                    let _ = ev_tx.send(SignalingEvent::IceCandidate(IceCandidateEvent {
                        peer_id,
                        candidate,
                        sdp_mline_index,
                        sdp_mid,
                    }));
                }
            }
        }
        "peerStatus" => {
            let peer_id = payload
                .get("peer_id")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let element = payload
                .get("element")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let status = payload
                .get("status")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            if !peer_id.is_empty() && !element.is_empty() {
                let _ = ev_tx.send(SignalingEvent::PeerStatus(PeerStatusEvent {
                    peer_id,
                    element,
                    status,
                }));
            }
        }
        "unauthorized" => {
            let _ = ev_tx.send(SignalingEvent::RoomError(
                "Unauthorized: this room requires login or a valid token.".into(),
            ));
        }
        "roomIsLocked" => {
            let _ = ev_tx.send(SignalingEvent::RoomError("Room is locked.".into()));
        }
        "roomIsFull" => {
            let _ = ev_tx.send(SignalingEvent::RoomError("Room is full.".into()));
        }
        "roomBanned" => {
            let _ = ev_tx.send(SignalingEvent::RoomError(
                "You were removed from this room.".into(),
            ));
        }
        other => {
            debug!("Ignoring unhandled Socket.IO event: {other}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builds_wss_socketio_url() {
        assert_eq!(
            build_socketio_ws_url("https://meet.nuritagami.com").unwrap(),
            "wss://meet.nuritagami.com/socket.io/?EIO=4&transport=websocket"
        );
        assert_eq!(
            build_socketio_ws_url("http://127.0.0.1:8089").unwrap(),
            "ws://127.0.0.1:8089/socket.io/?EIO=4&transport=websocket"
        );
    }

    #[test]
    fn encodes_and_decodes_sio4_events() {
        let encoded = encode_sio_event("relayICE", &json!({"peer_id": "abc"})).unwrap();
        assert!(encoded.starts_with("42["));
        let (name, payload) = decode_sio_event(&encoded).unwrap();
        assert_eq!(name, "relayICE");
        assert_eq!(payload["peer_id"], "abc");
    }

    #[test]
    fn parses_add_peer_with_coturn_ice_servers() {
        let (out_tx, _out_rx) = mpsc::unbounded_channel();
        let (ev_tx, mut ev_rx) = mpsc::unbounded_channel();
        let frame = encode_sio_event(
            "addPeer",
            &json!({
                "peer_id": "student-1",
                "should_create_offer": true,
                "iceServers": [
                    {"urls": "stun:151.145.80.94:3478"},
                    {"urls": "turn:151.145.80.94:3478", "username": "mirotalk", "credential": "secret"}
                ],
                "peers": {
                    "student-1": { "peer_name": "Student", "peer_video": true, "peer_audio": true }
                }
            }),
        )
        .unwrap();

        handle_eio_frame(&frame, &out_tx, &ev_tx).unwrap();
        match ev_rx.try_recv().unwrap() {
            SignalingEvent::AddPeer(ev) => {
                assert_eq!(ev.peer_id, "student-1");
                assert_eq!(ev.peer_name, "Student");
                assert!(ev.should_create_offer);
                assert_eq!(ev.ice_servers.len(), 2);
            }
            other => panic!("unexpected event: {other:?}"),
        }
    }

    #[test]
    fn responds_to_eio_open_and_ping() {
        let (out_tx, mut out_rx) = mpsc::unbounded_channel();
        let (ev_tx, mut ev_rx) = mpsc::unbounded_channel();

        handle_eio_frame("0{\"sid\":\"eio\"}", &out_tx, &ev_tx).unwrap();
        assert_eq!(out_rx.try_recv().unwrap(), "40");

        handle_eio_frame("2", &out_tx, &ev_tx).unwrap();
        assert_eq!(out_rx.try_recv().unwrap(), "3");

        handle_eio_frame("40{\"sid\":\"sio123\"}", &out_tx, &ev_tx).unwrap();
        match ev_rx.try_recv().unwrap() {
            SignalingEvent::Connected { socket_id } => assert_eq!(socket_id, "sio123"),
            other => panic!("unexpected event: {other:?}"),
        }
    }
}
