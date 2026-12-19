#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use mirotalk_win_core::music::MusicSearchResult;
use mirotalk_win_core::session::{AppEvent, MiroTalkController};
use mirotalk_win_core::settings::ClientSettings;
use mirotalk_win_core::{DeviceInventory, list_all_devices};
use std::sync::Arc;
use tauri::{Emitter, Manager, State};
use tokio::sync::mpsc;

struct AppState {
    controller: Arc<MiroTalkController>,
}

#[tauri::command]
async fn get_settings(state: State<'_, AppState>) -> Result<ClientSettings, String> {
    Ok(state.controller.get_settings().await)
}

#[tauri::command]
async fn update_settings(
    state: State<'_, AppState>,
    settings: ClientSettings,
) -> Result<ClientSettings, String> {
    state
        .controller
        .update_settings(settings)
        .await
        .map_err(|e| e.to_string())
}

#[tauri::command]
async fn get_devices() -> Result<DeviceInventory, String> {
    tokio::task::spawn_blocking(list_all_devices)
        .await
        .map_err(|e| e.to_string())
}

#[tauri::command]
async fn join_room(state: State<'_, AppState>, settings: ClientSettings) -> Result<(), String> {
    state
        .controller
        .join_room(settings)
        .await
        .map_err(|e| e.to_string())
}

#[tauri::command]
async fn leave_room(state: State<'_, AppState>) -> Result<(), String> {
    state.controller.leave_room().await;
    Ok(())
}

#[tauri::command]
async fn set_audio_enabled(state: State<'_, AppState>, enabled: bool) -> Result<(), String> {
    state
        .controller
        .set_audio_enabled(enabled)
        .await
        .map_err(|e| e.to_string())
}

#[tauri::command]
async fn set_video_enabled(state: State<'_, AppState>, enabled: bool) -> Result<(), String> {
    state
        .controller
        .set_video_enabled(enabled)
        .await
        .map_err(|e| e.to_string())
}

#[tauri::command]
async fn send_chat(state: State<'_, AppState>, text: String) -> Result<(), String> {
    state
        .controller
        .send_chat(text)
        .await
        .map_err(|e| e.to_string())
}

#[tauri::command]
async fn music_search(
    state: State<'_, AppState>,
    query: String,
) -> Result<Vec<MusicSearchResult>, String> {
    state
        .controller
        .music_search(query)
        .await
        .map_err(|e| e.to_string())
}

#[tauri::command]
async fn music_load(state: State<'_, AppState>, url: String) -> Result<(), String> {
    state
        .controller
        .music_load(url)
        .await
        .map_err(|e| e.to_string())
}

#[tauri::command]
fn music_set_playing(state: State<'_, AppState>, playing: bool) {
    state.controller.music_set_playing(playing);
}

#[tauri::command]
fn music_seek(state: State<'_, AppState>, position_secs: f64) {
    state.controller.music_seek(position_secs);
}

#[tauri::command]
async fn music_set_volume(state: State<'_, AppState>, volume: f32) -> Result<(), String> {
    state
        .controller
        .music_set_volume(volume)
        .await
        .map_err(|e| e.to_string())
}

#[tauri::command]
fn music_stop(state: State<'_, AppState>) {
    state.controller.music_stop();
}

fn main() {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "mirotalk_win_core=info,mirotalk_win_app=info".into()),
        )
        .init();

    let (ev_tx, mut ev_rx) = mpsc::unbounded_channel::<AppEvent>();
    let controller = Arc::new(MiroTalkController::new(ev_tx));

    tauri::Builder::default()
        .manage(AppState {
            controller: controller.clone(),
        })
        .setup(move |app| {
            let handle = app.handle().clone();
            tauri::async_runtime::spawn(async move {
                while let Some(event) = ev_rx.recv().await {
                    let _ = handle.emit("mirotalk:event", &event);
                }
            });
            Ok(())
        })
        .on_window_event(move |window, event| {
            if let tauri::WindowEvent::CloseRequested { .. } = event {
                let ctrl = window.state::<AppState>().controller.clone();
                tauri::async_runtime::block_on(async move {
                    ctrl.leave_room().await;
                });
            }
        })
        .invoke_handler(tauri::generate_handler![
            get_settings,
            update_settings,
            get_devices,
            join_room,
            leave_room,
            set_audio_enabled,
            set_video_enabled,
            send_chat,
            music_search,
            music_load,
            music_set_playing,
            music_seek,
            music_set_volume,
            music_stop,
        ])
        .run(tauri::generate_context!())
        .expect("error while running MiroTalk Music Windows client");
}
