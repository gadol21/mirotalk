use anyhow::Result;
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::PathBuf;

pub const SERVER_URL: &str = "https://meet.nuritagami.com";

/// How channels from a mono or multi-channel audio interface are mapped into Opus.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "snake_case")]
pub enum InputChannelMode {
    /// Smart mono: locks onto the active channel at 0 dB unity gain when only one input has
    /// signal (avoiding -6/-12 dB loss and unused-preamp noise on 2/4/8-ch pro interfaces),
    /// or equal-power mixes two active channels.
    #[default]
    Auto,
    /// Capture Input 1 (Left / Ch 1) directly at 0 dB unity gain.
    Channel1,
    /// Capture Input 2 (Right / Ch 2) directly at 0 dB unity gain (falls back to Ch 1 if mono).
    Channel2,
    /// Equal-power mono mix of Input 1 + Input 2 (ignores empty channels 3..N).
    Mix12,
    /// True 48 kHz stereo Opus from Input 1 (L) and Input 2 (R).
    Stereo,
}

impl InputChannelMode {
    pub fn is_stereo(self) -> bool {
        matches!(self, Self::Stereo)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct ClientSettings {
    pub room_id: String,
    pub peer_name: String,
    pub mic_device_id: Option<String>,
    pub speaker_device_id: Option<String>,
    pub camera_device_id: Option<String>,
    /// Use Windows WASAPI Exclusive mode for minimal audio driver latency (~3–5 ms).
    /// Automatically falls back to low-latency event-driven RAW Shared mode if the device refuses exclusive access.
    pub wasapi_exclusive: bool,
    /// Input channel routing for mono or multi-channel pro audio interfaces.
    pub input_channel_mode: InputChannelMode,
    /// Digital microphone input gain in dB (-12.0 ..= +24.0 dB), protected by a transparent -1 dBFS soft limiter.
    pub mic_gain_db: f32,
    /// Target receive jitter buffer in milliseconds (10–60 ms; 10 ms default for low-latency lessons).
    pub jitter_buffer_ms: u16,
    pub audio_enabled: bool,
    pub video_enabled: bool,
    /// Optional master output gain (0.0 ..= 1.5).
    pub output_volume: f32,
    /// Built-in YouTube / YouTube Music backing-track volume (0.0 ..= 1.0).
    pub music_volume: f32,
}

impl Default for ClientSettings {
    fn default() -> Self {
        Self {
            room_id: String::new(),
            peer_name: "Teacher".to_string(),
            mic_device_id: None,
            speaker_device_id: None,
            camera_device_id: None,
            wasapi_exclusive: true,
            input_channel_mode: InputChannelMode::Auto,
            mic_gain_db: 0.0,
            jitter_buffer_ms: 10,
            audio_enabled: true,
            video_enabled: true,
            output_volume: 1.0,
            music_volume: 0.5,
        }
    }
}

impl ClientSettings {
    pub fn config_path() -> PathBuf {
        let base = dirs::config_dir().unwrap_or_else(|| PathBuf::from("."));
        base.join("MiroTalkMusic").join("settings.json")
    }

    pub fn load() -> Self {
        Self::load_from(&Self::config_path()).unwrap_or_default()
    }

    pub fn load_from(path: &PathBuf) -> Result<Self> {
        let raw = fs::read_to_string(path)?;
        let mut settings: Self = serde_json::from_str(&raw)?;
        settings.clamp();
        Ok(settings)
    }

    pub fn save(&self) -> Result<()> {
        self.save_to(&Self::config_path())
    }

    pub fn save_to(&self, path: &PathBuf) -> Result<()> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        let mut copy = self.clone();
        copy.clamp();
        let json = serde_json::to_string_pretty(&copy)?;
        fs::write(path, json)?;
        Ok(())
    }

    pub fn clamp(&mut self) {
        self.jitter_buffer_ms = self.jitter_buffer_ms.clamp(10, 120);
        if !self.output_volume.is_finite() {
            self.output_volume = 1.0;
        }
        self.output_volume = self.output_volume.clamp(0.0, 1.5);
        if !self.music_volume.is_finite() {
            self.music_volume = 0.5;
        }
        self.music_volume = self.music_volume.clamp(0.0, 1.0);
        if !self.mic_gain_db.is_finite() {
            self.mic_gain_db = 0.0;
        }
        self.mic_gain_db = self.mic_gain_db.clamp(-12.0, 24.0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trips_and_clamps_settings() {
        let dir = std::env::temp_dir().join(format!("mirotalk-settings-{}", uuid::Uuid::new_v4()));
        let path = dir.join("settings.json");

        let settings = ClientSettings {
            room_id: "vocal-lesson-1".into(),
            peer_name: "Nurit".into(),
            jitter_buffer_ms: 2, // should clamp up to 10
            output_volume: 5.0,  // should clamp down to 1.5
            mic_gain_db: 40.0,   // should clamp down to 24.0
            input_channel_mode: InputChannelMode::Channel1,
            wasapi_exclusive: true,
            ..Default::default()
        };
        settings.save_to(&path).unwrap();

        let saved_json = fs::read_to_string(&path).unwrap();
        assert!(!saved_json.contains("server_url"));

        let loaded = ClientSettings::load_from(&path).unwrap();
        assert_eq!(loaded.room_id, "vocal-lesson-1");
        assert_eq!(loaded.jitter_buffer_ms, 10);
        assert_eq!(loaded.output_volume, 1.5);
        assert_eq!(loaded.mic_gain_db, 24.0);
        assert_eq!(loaded.input_channel_mode, InputChannelMode::Channel1);
        assert!(loaded.wasapi_exclusive);

        // Legacy settings.json files with a server_url field should load cleanly and ignore it.
        fs::write(
            &path,
            r#"{"server_url":"https://other.example.com","room_id":"lesson-2"}"#,
        )
        .unwrap();
        let legacy = ClientSettings::load_from(&path).unwrap();
        assert_eq!(legacy.room_id, "lesson-2");

        let _ = fs::remove_dir_all(dir);
    }
}
