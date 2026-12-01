// Prevents additional console window on Windows in release, DO NOT REMOVE!!
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod audio;
mod capture;
mod cloud;
mod config;
mod local;
mod realtime;
mod recording;
mod sounds;
mod storage;

use local::LocalEngine;
use recording::RecordingState;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;
use tauri::{
    CustomMenuItem, GlobalShortcutManager, Manager, SystemTray, SystemTrayEvent, SystemTrayMenu,
    SystemTrayMenuItem,
};

#[derive(Default)]
struct LiveTranscriptionState {
    result: tokio::sync::Mutex<Option<tokio::sync::oneshot::Receiver<Result<String, String>>>>,
}

// Update tray status indicator
#[tauri::command]
fn set_tray_status(app: tauri::AppHandle, status: String) {
    let indicator = match status.as_str() {
        "recording" => "🔴",
        "processing" => "⏳",
        "success" => "✅",
        "error" => "❌",
        _ => "", // idle - no indicator
    };

    app.tray_handle().set_title(indicator).ok();
}

fn play_sound_internal(app: &tauri::AppHandle, sound: &'static str) {
    app.run_on_main_thread(move || sounds::play_on_main_thread(sound))
        .ok();
}

#[tauri::command]
fn play_sound(app: tauri::AppHandle, sound: String) {
    app.run_on_main_thread(move || sounds::play_on_main_thread(&sound))
        .ok();
}

#[tauri::command]
fn get_local_model_status(
    engine: tauri::State<'_, LocalEngine>,
) -> Result<local::LocalModelStatus, String> {
    engine.status()
}

#[tauri::command]
async fn download_local_model(
    window: tauri::Window,
    engine: tauri::State<'_, LocalEngine>,
) -> Result<(), String> {
    engine
        .download(cloud::api_client()?, |downloaded_bytes, total_bytes| {
            window
                .emit(
                    "local-model-download-progress",
                    local::DownloadProgress {
                        downloaded_bytes,
                        total_bytes,
                    },
                )
                .ok();
        })
        .await
}

#[tauri::command]
fn start_local_transcription(
    state: tauri::State<'_, Arc<RecordingState>>,
    engine: tauri::State<'_, LocalEngine>,
) -> Result<(), String> {
    if !state.is_active() {
        return Err("Start recording before local transcription".into());
    }
    if !engine.status()?.installed {
        return Err("The local model is not downloaded. Download it in Settings.".into());
    }
    engine.start_session(Arc::clone(state.inner()));
    Ok(())
}

#[tauri::command]
async fn finish_local_transcription(app: tauri::AppHandle) -> Result<String, String> {
    tauri::async_runtime::spawn_blocking(move || app.state::<LocalEngine>().finish_session())
        .await
        .map_err(|error| format!("Local transcription task failed: {error}"))?
}

#[tauri::command]
fn cancel_local_transcription(engine: tauri::State<'_, LocalEngine>) {
    engine.cancel_session();
}

#[tauri::command]
async fn transcribe_local(app: tauri::AppHandle, audio_path: String) -> Result<String, String> {
    tauri::async_runtime::spawn_blocking(move || {
        app.state::<LocalEngine>()
            .transcribe_file(Path::new(&audio_path))
    })
    .await
    .map_err(|error| format!("Local transcription task failed: {error}"))?
}

#[tauri::command]
async fn start_live_transcription(
    state: tauri::State<'_, Arc<RecordingState>>,
    live_state: tauri::State<'_, LiveTranscriptionState>,
    api_key: String,
    prompt: String,
) -> Result<u64, String> {
    if !state.is_active() {
        return Err("Start recording before realtime transcription".into());
    }

    let mut current_result = live_state.result.lock().await;
    if current_result.is_some() {
        return Err("Realtime transcription is already active".into());
    }

    let audio = state.start_live_audio();
    let sample_rate = *state.sample_rate.lock();
    let buffered_milliseconds = if sample_rate == 0 {
        0
    } else {
        (audio.initial_samples.len() as u64).saturating_mul(1_000) / u64::from(sample_rate)
    };
    let (result_sender, result_receiver) = tokio::sync::oneshot::channel();
    *current_result = Some(result_receiver);

    tauri::async_runtime::spawn(async move {
        let result = realtime::transcribe_audio_stream(
            api_key,
            prompt,
            sample_rate,
            audio.initial_samples,
            audio.receiver,
        )
        .await;
        let _ = result_sender.send(result);
    });

    Ok(buffered_milliseconds)
}

#[tauri::command]
async fn finish_live_transcription(
    state: tauri::State<'_, Arc<RecordingState>>,
    live_state: tauri::State<'_, LiveTranscriptionState>,
) -> Result<String, String> {
    let result_receiver = live_state
        .result
        .lock()
        .await
        .take()
        .ok_or_else(|| "Realtime transcription is not active".to_string())?;

    let dropped_samples = state.live_audio_dropped_samples();
    if dropped_samples > 0 {
        return Err(format!(
            "Realtime audio stream dropped {dropped_samples} samples; using saved recording"
        ));
    }

    tokio::time::timeout(Duration::from_secs(10), result_receiver)
        .await
        .map_err(|_| "Timed out while finishing realtime transcription".to_string())?
        .map_err(|_| "Realtime transcription ended unexpectedly".to_string())?
}

#[tauri::command]
async fn cancel_live_transcription(
    state: tauri::State<'_, Arc<RecordingState>>,
    live_state: tauri::State<'_, LiveTranscriptionState>,
) -> Result<(), String> {
    state.stop_live_audio();
    live_state.result.lock().await.take();
    Ok(())
}

#[tauri::command]
fn register_escape_hotkey(app: tauri::AppHandle) -> Result<(), String> {
    let handle = app.clone();
    app.global_shortcut_manager()
        .register("Escape", move || {
            if let Some(window) = handle.get_window("main") {
                window.emit("cancel-recording", ()).ok();
            }
        })
        .map_err(|e| format!("Failed to register escape: {e}"))
}

#[tauri::command]
fn unregister_escape_hotkey(app: tauri::AppHandle) -> Result<(), String> {
    app.global_shortcut_manager()
        .unregister("Escape")
        .map_err(|e| format!("Failed to unregister escape: {e}"))
}

// Runs off the main thread so the window keeps animating while the microphone opens/closes.
#[tauri::command(async)]
fn start_recording(
    app: tauri::AppHandle,
    state: tauri::State<'_, Arc<RecordingState>>,
) -> Result<(), String> {
    let Some(session) = state.start() else {
        return Err("Already recording".into());
    };

    let handle = app.clone();
    let opened = capture::open_microphone(state.inner(), session, move || {
        if let Some(window) = handle.get_window("main") {
            window.emit("recording-time-limit-reached", ()).ok();
        }
    });

    match opened {
        Ok(()) => {
            app.tray_handle().set_title("🔴").ok();
            play_sound_internal(&app, "start");
            Ok(())
        }
        Err(error) => {
            app.tray_handle().set_title("❌").ok();
            Err(error)
        }
    }
}

#[tauri::command]
fn get_audio_level(state: tauri::State<'_, Arc<RecordingState>>) -> f32 {
    state.get_audio_level()
}

// Runs off the main thread so the window keeps animating while the microphone opens/closes.
#[tauri::command(async)]
fn stop_recording(
    app: tauri::AppHandle,
    state: tauri::State<'_, Arc<RecordingState>>,
) -> Result<String, String> {
    let samples = state.stop();

    // Remove red dot from menu bar
    app.tray_handle().set_title("").ok();

    // Play stop sound
    play_sound_internal(&app, "stop");

    let sample_rate = *state.sample_rate.lock();

    if samples.is_empty() {
        return Err("No audio recorded".into());
    }

    // Check if audio is silent (likely microphone permission issue)
    if !state.has_audio_content() {
        return Err("No audio detected. Please check microphone permissions in System Settings → Privacy & Security → Microphone".into());
    }

    let filepath = storage::save_recording(&samples, sample_rate)?;
    Ok(filepath.to_string_lossy().to_string())
}

#[tauri::command]
fn cancel_recording(
    app: tauri::AppHandle,
    state: tauri::State<'_, Arc<RecordingState>>,
) -> Result<(), String> {
    if !state.is_active() {
        return Err("Not recording".into());
    }

    state.cancel();

    // Remove indicator from menu bar
    app.tray_handle().set_title("").ok();

    // Play cancel sound (subtle)
    play_sound_internal(&app, "cancel");

    Ok(())
}

#[tauri::command]
fn pause_recording(
    app: tauri::AppHandle,
    state: tauri::State<'_, Arc<RecordingState>>,
) -> Result<bool, String> {
    if !state.is_active() {
        return Err("Not recording".into());
    }

    let now_paused = state.toggle_pause();
    play_sound_internal(&app, "pause");

    // Update tray indicator
    if now_paused {
        app.tray_handle().set_title("⏸️").ok();
    } else {
        app.tray_handle().set_title("🔴").ok();
    }

    Ok(now_paused)
}

#[tauri::command]
fn is_paused(state: tauri::State<'_, Arc<RecordingState>>) -> bool {
    state.is_paused()
}

/// The settings panel fills the window, so it needs the native macOS shadow; the overlay
/// pill floats inside a larger transparent window and draws its own CSS shadow, where the
/// native one would add a second, rectangular shadow.
#[tauri::command]
fn set_window_shadow(window: tauri::Window, enabled: bool) -> Result<(), String> {
    let ns_window = window.ns_window().map_err(|error| error.to_string())?;
    set_native_shadow(ns_window, enabled);
    Ok(())
}

fn overlay_position(
    origin: tauri::PhysicalPosition<i32>,
    screen: tauri::PhysicalSize<u32>,
    size: tauri::LogicalSize<f64>,
    scale: f64,
) -> tauri::LogicalPosition<f64> {
    // macOS uses points for global window positions. Convert the target monitor's
    // geometry with its own scale, never the hidden window's potentially stale scale.
    let origin = origin.to_logical::<f64>(scale);
    let screen = screen.to_logical::<f64>(scale);
    let x = origin.x + ((screen.width - size.width).max(0.0) / 2.0).round();
    let y = origin.y + 40.0_f64.min((screen.height - size.height).max(0.0));
    tauri::LogicalPosition::new(x, y)
}

#[tauri::command]
fn position_recording_overlay(
    window: tauri::Window,
    width: f64,
    height: f64,
) -> Result<(), String> {
    if !width.is_finite() || !height.is_finite() || width <= 0.0 || height <= 0.0 {
        return Err("Invalid overlay dimensions".into());
    }
    // The hidden window's current monitor can be stale on first launch. Always use the
    // primary display and query its native geometry after the frontend has resized.
    let monitor = window
        .primary_monitor()
        .map_err(|e| e.to_string())?
        .ok_or("No primary display available")?;
    let size = tauri::LogicalSize::new(width, height);
    window
        .set_position(overlay_position(
            *monitor.position(),
            *monitor.size(),
            size,
            monitor.scale_factor(),
        ))
        .map_err(|e| e.to_string())
}

// objc 0.2's macros reference a `cargo-clippy` cfg that current rustc flags as unknown.
#[allow(unexpected_cfgs)]
fn set_native_shadow(ns_window: *mut std::ffi::c_void, enabled: bool) {
    use objc::{msg_send, sel, sel_impl};
    let ns_window = ns_window as *mut objc::runtime::Object;
    let enabled = if enabled {
        objc::runtime::YES
    } else {
        objc::runtime::NO
    };
    unsafe {
        let _: () = msg_send![ns_window, setHasShadow: enabled];
        // Recompute the shadow from the current (rounded, transparent) content.
        let _: () = msg_send![ns_window, invalidateShadow];
    }
}

fn main() {
    let tray_menu = SystemTrayMenu::new()
        .add_item(CustomMenuItem::new("show", "Show Scribe"))
        .add_native_item(SystemTrayMenuItem::Separator)
        .add_item(CustomMenuItem::new("quit", "Quit"));

    let system_tray = SystemTray::new().with_menu(tray_menu);

    let recording_state = Arc::new(RecordingState::default());
    let local_engine = LocalEngine::new(
        local::default_model_dir()
            .expect("Could not locate the macOS Application Support directory"),
    );
    local_engine.start_idle_unloader();

    tauri::Builder::default()
        .manage(recording_state)
        .manage(LiveTranscriptionState::default())
        .manage(local_engine)
        .system_tray(system_tray)
        .setup(|app| {
            // Register global shortcut from Rust (more reliable than JS)
            let handle = app.handle();
            app.global_shortcut_manager()
                .register("CommandOrControl+Shift+Space", move || {
                    if let Some(window) = handle.get_window("main") {
                        // Just emit event - don't show window (user wants it hidden)
                        window.emit("toggle-recording", ()).ok();
                    }
                })
                .expect("Failed to register global shortcut");

            Ok(())
        })
        .on_system_tray_event(|app, event| match event {
            SystemTrayEvent::LeftClick { .. } => {
                if let Some(window) = app.get_window("main") {
                    if window.is_visible().unwrap_or(false) {
                        window.hide().ok();
                    } else {
                        window.emit("show-settings", ()).ok();
                        window.show().ok();
                        window.set_focus().ok();
                    }
                }
            }
            SystemTrayEvent::MenuItemClick { id, .. } => match id.as_str() {
                "show" => {
                    if let Some(window) = app.get_window("main") {
                        window.emit("show-settings", ()).ok();
                        window.show().ok();
                        window.set_focus().ok();
                    }
                }
                "quit" => {
                    std::process::exit(0);
                }
                _ => {}
            },
            _ => {}
        })
        .invoke_handler(tauri::generate_handler![
            config::get_settings,
            config::set_api_key,
            config::set_openrouter_api_key,
            config::set_openrouter_model,
            cloud::get_openrouter_models,
            cloud::transcribe_openrouter,
            position_recording_overlay,
            config::set_show_recording_overlay,
            config::set_realtime_transcription_enabled,
            config::set_prompt,
            config::set_post_process_enabled,
            config::set_post_process_prompt,
            config::set_transcription_provider,
            get_local_model_status,
            download_local_model,
            cloud::prewarm_openai_connection,
            start_local_transcription,
            finish_local_transcription,
            cancel_local_transcription,
            transcribe_local,
            start_live_transcription,
            finish_live_transcription,
            cancel_live_transcription,
            cloud::finalize_transcript,
            register_escape_hotkey,
            unregister_escape_hotkey,
            start_recording,
            stop_recording,
            cancel_recording,
            pause_recording,
            is_paused,
            get_audio_level,
            storage::prune_recordings,
            cloud::transcribe,
            play_sound,
            set_tray_status,
            set_window_shadow
        ])
        .run(tauri::generate_context!())
        .expect("error while running tauri application");
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn overlay_uses_target_display_origin_and_scale() {
        let size = tauri::LogicalSize::new(380.0, 92.0);
        for (origin, screen, scale, expected) in [
            ((0, 0), (3024, 1964), 2.0, (566.0, 40.0)),
            ((-1920, 120), (1920, 1080), 1.0, (-1150.0, 160.0)),
            ((3840, -800), (3840, 2160), 2.0, (2690.0, -360.0)),
        ] {
            let position = overlay_position(origin.into(), screen.into(), size, scale);
            assert_eq!(position, tauri::LogicalPosition::from(expected));
        }
    }
}
