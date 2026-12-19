use anyhow::Result;
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::PathBuf;

pub const DEFAULT_SERVER_URL: &str = "https://meet.nuritagami.com";

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct ClientSettings {
    pub server_url: String,
    pub room_id: String,
    pub peer_name: String,
    pub mic_device_id: Option<String>,
    pub speaker_device_id: Option<String>,
    pub camera_device_id: Option<String>,
    /// Use Windows WASAPI Exclusive mode for minimal audio driver latency (~3–5 ms).
    /// Automatically falls back to low-latency event-driven Shared mode if the device refuses exclusive access.
    pub wasapi_exclusive: bool,
    /// Target receive jitter buffer in milliseconds (10–60 ms; 10 ms default for low-latency lessons).
    pub jitter_buffer_ms: u16,
    pub audio_enabled: bool,
    pub video_enabled: bool,
    /// Optional master output gain (0.0 ..= 1.5).
    pub output_volume: f32,
}

impl Default for ClientSettings {
    fn default() -> Self {
        Self {
            server_url: DEFAULT_SERVER_URL.to_string(),
            room_id: String::new(),
            peer_name: "Teacher".to_string(),
            mic_device_id: None,
            speaker_device_id: None,
            camera_device_id: None,
            wasapi_exclusive: true,
            jitter_buffer_ms: 10,
            audio_enabled: true,
            video_enabled: true,
            output_volume: 1.0,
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
        self.output_volume = self.output_volume.clamp(0.0, 1.5);
        self.server_url = self.server_url.trim().trim_end_matches('/').to_string();
        if self.server_url.is_empty() {
            self.server_url = DEFAULT_SERVER_URL.to_string();
        }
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
            server_url: "https://meet.nuritagami.com/".into(),
            room_id: "vocal-lesson-1".into(),
            peer_name: "Nurit".into(),
            jitter_buffer_ms: 2, // should clamp up to 10
            output_volume: 5.0,  // should clamp down to 1.5
            wasapi_exclusive: true,
            ..Default::default()
        };
        settings.save_to(&path).unwrap();

        let loaded = ClientSettings::load_from(&path).unwrap();
        assert_eq!(loaded.server_url, "https://meet.nuritagami.com");
        assert_eq!(loaded.room_id, "vocal-lesson-1");
        assert_eq!(loaded.jitter_buffer_ms, 10);
        assert_eq!(loaded.output_volume, 1.5);
        assert!(loaded.wasapi_exclusive);

        let _ = fs::remove_dir_all(dir);
    }
}
