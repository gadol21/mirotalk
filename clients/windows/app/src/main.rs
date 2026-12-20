#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use mirotalk_win_core::music::{
    MusicSearchResult, NetscapeCookie, YoutubeAuthStatus, clear_youtube_cookies, save_cookies_txt,
    youtube_auth_status,
};
use mirotalk_win_core::session::{AppEvent, MiroTalkController};
use mirotalk_win_core::settings::ClientSettings;
use mirotalk_win_core::{DeviceInventory, list_all_devices};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use tauri::{Emitter, Manager, State, WebviewUrl, WebviewWindowBuilder};
use tokio::sync::mpsc;
use tracing::warn;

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

#[tauri::command]
fn get_youtube_auth_status() -> YoutubeAuthStatus {
    youtube_auth_status()
}

#[tauri::command]
fn logout_youtube(app: tauri::AppHandle) -> Result<YoutubeAuthStatus, String> {
    clear_youtube_cookies().map_err(|e| e.to_string())?;
    let status = youtube_auth_status();
    let _ = app.emit("mirotalk:event", &AppEvent::YoutubeAuthStatus(status.clone()));
    Ok(status)
}

#[tauri::command]
async fn open_youtube_signin(app: tauri::AppHandle) -> Result<(), String> {
    const LABEL: &str = "youtube-signin";
    if let Some(existing) = app.get_webview_window(LABEL) {
        let _ = existing.show();
        let _ = existing.set_focus();
        return Ok(());
    }

    let url = tauri::Url::parse("https://www.youtube.com/").map_err(|e| e.to_string())?;
    let win = WebviewWindowBuilder::new(&app, LABEL, WebviewUrl::External(url))
        .title("Sign in to YouTube — Close this window when done")
        .inner_size(1024.0, 760.0)
        .center()
        .build()
        .map_err(|e| format!("Failed to open YouTube sign-in window: {e}"))?;

    let win_for_event = win.clone();
    let app_for_event = app.clone();
    let closing = Arc::new(AtomicBool::new(false));

    win.on_window_event(move |event| {
        if let tauri::WindowEvent::CloseRequested { api, .. } = event {
            if closing.swap(true, Ordering::SeqCst) {
                return;
            }
            api.prevent_close();

            let win_cookies = win_for_event.clone();
            let win_destroy = win_for_event.clone();
            let app_handle = app_for_event.clone();

            tauri::async_runtime::spawn(async move {
                // Must read WebView2 cookies on a separate blocking thread to avoid wry#583 deadlock.
                let saved_res = tokio::task::spawn_blocking(move || -> anyhow::Result<usize> {
                    let targets = [
                        ("https://www.youtube.com/", ".youtube.com"),
                        ("https://music.youtube.com/", ".youtube.com"),
                        ("https://accounts.google.com/", "accounts.google.com"),
                    ];
                    let mut collected = Vec::new();
                    for (raw_url, fallback_domain) in targets {
                        let Ok(parsed) = tauri::Url::parse(raw_url) else {
                            continue;
                        };
                        match win_cookies.cookies_for_url(parsed) {
                            Ok(cookies) => {
                                for c in cookies {
                                    let expires = c
                                        .expires_datetime()
                                        .map(|dt| dt.unix_timestamp().max(0) as u64)
                                        .unwrap_or(0);
                                    collected.push(NetscapeCookie {
                                        domain: c.domain().unwrap_or(fallback_domain).to_string(),
                                        path: c.path().unwrap_or("/").to_string(),
                                        secure: c.secure().unwrap_or(true),
                                        expires,
                                        name: c.name().to_string(),
                                        value: c.value().to_string(),
                                    });
                                }
                            }
                            Err(err) => {
                                warn!("Failed to read cookies for {raw_url}: {err}");
                            }
                        }
                    }
                    save_cookies_txt(&collected)
                })
                .await;

                let _ = win_destroy.destroy();

                match saved_res {
                    Ok(Ok(count)) if count > 0 => {
                        let status = youtube_auth_status();
                        let _ = app_handle
                            .emit("mirotalk:event", &AppEvent::YoutubeAuthStatus(status));
                        app_handle
                            .state::<AppState>()
                            .controller
                            .retry_pending_music_load()
                            .await;
                    }
                    Ok(Ok(_)) => {
                        warn!("No YouTube/Google cookies found when closing sign-in window");
                    }
                    Ok(Err(err)) => {
                        warn!("Failed to save YouTube cookies: {err}");
                    }
                    Err(err) => {
                        warn!("Cookie export thread failed: {err}");
                    }
                }
            });
        }
    });

    Ok(())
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
            if let tauri::WindowEvent::CloseRequested { .. } = event
                && window.label() == "main"
            {
                if let Some(signin_win) = window.app_handle().get_webview_window("youtube-signin") {
                    let _ = signin_win.destroy();
                }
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
            get_youtube_auth_status,
            logout_youtube,
            open_youtube_signin,
        ])
        .run(tauri::generate_context!())
        .expect("error while running MiroTalk Music Windows client");
}
