//! Core library for the Windows-only native low-latency MiroTalk P2P client.

pub mod audio;
pub mod jitter;
pub mod music;
pub mod sdp;
pub mod session;
pub mod settings;
pub mod signaling;
pub mod video;

use serde::Serialize;

#[derive(Debug, Clone, Serialize)]
pub struct DeviceInventory {
    pub microphones: Vec<audio::AudioDeviceInfo>,
    pub speakers: Vec<audio::AudioDeviceInfo>,
    pub cameras: Vec<video::CameraDeviceInfo>,
}

pub fn list_all_devices() -> DeviceInventory {
    DeviceInventory {
        microphones: audio::list_input_devices(),
        speakers: audio::list_output_devices(),
        cameras: video::list_cameras(),
    }
}
