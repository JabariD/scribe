// Prevents additional console window on Windows in release, DO NOT REMOVE!!
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod audio;
mod local;
mod realtime;
mod recording;
mod sounds;

use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use local::LocalEngine;
use recording::RecordingState;
use security_framework::os::macos::keychain::SecKeychain;
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{mpsc, Arc, Mutex as StdMutex, OnceLock};
use std::time::{Duration, Instant};
use tauri::{
    CustomMenuItem, GlobalShortcutManager, Manager, SystemTray, SystemTrayEvent, SystemTrayMenu,
    SystemTrayMenuItem,
};

#[derive(Debug, Serialize, Deserialize, Default)]
struct Config {
    api_key: Option<String>, // legacy; migrated to macOS Keychain on read
    show_recording_overlay: Option<bool>,
    realtime_transcription_enabled: Option<bool>,
    prompt: Option<String>,
    post_process_enabled: Option<bool>,
    post_process_prompt: Option<String>,
    transcription_provider: Option<TranscriptionProvider>,
    openrouter_model: Option<String>,
}

#[derive(Debug, Serialize, Deserialize, Clone, Copy, PartialEq, Eq, Default)]
#[serde(rename_all = "lowercase")]
enum TranscriptionProvider {
    #[default]
    Openai,
    Openrouter,
    Local,
}

/// Everything the UI needs at launch, read from disk and Keychain once.
#[derive(Serialize)]
struct Settings {
    api_key: String,
    openrouter_api_key: String,
    openrouter_model: String,
    show_recording_overlay: bool,
    realtime_transcription_enabled: bool,
    prompt: String,
    post_process_enabled: bool,
    post_process_prompt: String,
    transcription_provider: TranscriptionProvider,
}

#[derive(Serialize)]
struct TranscriptionResult {
    transcript: String,
    post_process_applied: bool,
    post_process_error: Option<String>,
}

#[derive(Serialize, Default)]
struct RecordingPruneResult {
    deleted_count: u64,
    freed_bytes: u64,
    failed_count: u64,
}

#[derive(Deserialize)]
struct FileTranscriptionResponse {
    text: String,
}

#[derive(Default)]
struct LiveTranscriptionState {
    result: tokio::sync::Mutex<Option<tokio::sync::oneshot::Receiver<Result<String, String>>>>,
}

const KEYCHAIN_SERVICE: &str = "com.scribe.app";
const KEYCHAIN_ACCOUNT_OPENAI_API_KEY: &str = "openai-api-key";
const KEYCHAIN_ACCOUNT_OPENROUTER_API_KEY: &str = "openrouter-api-key";
// Cleanup runs on OpenRouter so it needs one key whatever the transcription provider.
// GPT-6 Luna is a reasoning model, so no `temperature`. Effort "none" measured ~1.6 s per
// cleanup vs ~3.5 s at "low" with the same output (Nov 2026); this rewrite needs no reasoning.
const POST_PROCESS_MODEL: &str = "openai/gpt-6-luna";
const POST_PROCESS_REASONING_EFFORT: &str = "none";
const TRANSCRIPTION_LANGUAGE: &str = "en";
const DEFAULT_POST_PROCESS_PROMPT: &str = "Clean up this voice transcript. Remove filler words like um, uh, ah, and you know. Fix punctuation, capitalization, spelling, and grammar. Preserve the speaker's meaning, wording, tone, and formatting as much as possible. Return only the cleaned transcript.";
// Keep mono 16 kHz PCM16 WAV uploads below the Transcriptions API's 25 MB limit.
const MAX_TRANSCRIPTION_FILE_BYTES: u64 = 24_000_000;
const WAV_BYTES_PER_SAMPLE: u64 = 2;
const MAX_RECORDING_DURATION: Duration = Duration::from_secs(
    MAX_TRANSCRIPTION_FILE_BYTES / (audio::TARGET_SAMPLE_RATE as u64 * WAV_BYTES_PER_SAMPLE),
);
const API_CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const API_REQUEST_TIMEOUT: Duration = Duration::from_secs(180);
// Longer than a typical dictation, so the connection warmed at record start is still open.
const API_POOL_IDLE_TIMEOUT: Duration = Duration::from_secs(5 * 60);
static CONFIG_IO_LOCK: StdMutex<()> = StdMutex::new(());

/// One client for the app's lifetime so HTTPS connections are reused instead of
/// paying a TCP + TLS handshake on every transcription.
fn api_client() -> Result<&'static reqwest::Client, String> {
    static CLIENT: OnceLock<reqwest::Client> = OnceLock::new();
    if let Some(client) = CLIENT.get() {
        return Ok(client);
    }
    let client = reqwest::Client::builder()
        .connect_timeout(API_CONNECT_TIMEOUT)
        .pool_idle_timeout(API_POOL_IDLE_TIMEOUT)
        .tcp_keepalive(Duration::from_secs(30))
        .build()
        .map_err(|error| format!("Failed to configure HTTP client: {error}"))?;
    Ok(CLIENT.get_or_init(|| client))
}

fn get_config_path() -> Result<PathBuf, String> {
    let config_dir = dirs::config_dir()
        .ok_or_else(|| "Could not locate the macOS Application Support directory".to_string())?
        .join("scribe");
    fs::create_dir_all(&config_dir)
        .map_err(|error| format!("Failed to create config directory: {error}"))?;
    Ok(config_dir.join("config.json"))
}

fn load_config_from(path: &Path) -> Result<Config, String> {
    if !path.exists() {
        return Ok(Config::default());
    }

    let contents =
        fs::read_to_string(path).map_err(|error| format!("Failed to read config: {error}"))?;
    serde_json::from_str(&contents).map_err(|error| format!("Failed to parse config: {error}"))
}

fn load_config() -> Result<Config, String> {
    let _guard = CONFIG_IO_LOCK
        .lock()
        .map_err(|_| "Config lock was poisoned".to_string())?;
    load_config_from(&get_config_path()?)
}

fn save_config_to(path: &Path, config: &Config) -> Result<(), String> {
    let json = serde_json::to_string_pretty(config)
        .map_err(|error| format!("Failed to encode config: {error}"))?;
    let temporary_path = path.with_extension("json.tmp");
    fs::write(&temporary_path, json).map_err(|error| format!("Failed to write config: {error}"))?;
    fs::rename(&temporary_path, path).map_err(|error| format!("Failed to replace config: {error}"))
}

fn update_config(update: impl FnOnce(&mut Config)) -> Result<(), String> {
    let _guard = CONFIG_IO_LOCK
        .lock()
        .map_err(|_| "Config lock was poisoned".to_string())?;
    let path = get_config_path()?;
    let mut config = load_config_from(&path)?;
    update(&mut config);
    save_config_to(&path, &config)
}

fn get_transcripts_dir() -> Result<PathBuf, String> {
    let dir = dirs::home_dir()
        .ok_or_else(|| "Could not locate the macOS home directory".to_string())?
        .join("Library")
        .join("VoiceTranscripts");
    fs::create_dir_all(&dir)
        .map_err(|error| format!("Failed to create recordings directory: {error}"))?;
    Ok(dir)
}

fn recording_timestamp(path: &Path) -> Option<chrono::NaiveDateTime> {
    let stem = path.file_stem()?.to_str()?;
    chrono::NaiveDateTime::parse_from_str(stem, "%Y%m%d_%H%M%S").ok()
}

fn prune_recordings_in(
    directory: &Path,
    retention_days: u32,
    now: chrono::NaiveDateTime,
) -> Result<RecordingPruneResult, String> {
    let mut result = RecordingPruneResult::default();
    if retention_days == 0 {
        return Ok(result);
    }

    let cutoff = now - chrono::Duration::days(i64::from(retention_days));
    let entries = fs::read_dir(directory)
        .map_err(|error| format!("Failed to read recordings directory: {error}"))?;

    for entry in entries {
        let entry = match entry {
            Ok(entry) => entry,
            Err(_) => {
                result.failed_count += 1;
                continue;
            }
        };
        let path = entry.path();
        if path.extension().and_then(|extension| extension.to_str()) != Some("wav") {
            continue;
        }
        let Some(timestamp) = recording_timestamp(&path) else {
            continue;
        };
        if timestamp >= cutoff {
            continue;
        }

        let bytes = entry.metadata().map(|metadata| metadata.len()).unwrap_or(0);
        match fs::remove_file(&path) {
            Ok(()) => {
                result.deleted_count += 1;
                result.freed_bytes = result.freed_bytes.saturating_add(bytes);
            }
            Err(_) => result.failed_count += 1,
        }
    }

    Ok(result)
}

#[tauri::command]
fn prune_recordings(retention_days: u32) -> Result<RecordingPruneResult, String> {
    if retention_days > 3_650 {
        return Err("Recording retention must be between 0 and 3650 days".to_string());
    }

    prune_recordings_in(
        &get_transcripts_dir()?,
        retention_days,
        chrono::Local::now().naive_local(),
    )
}

fn get_api_key_from_keychain() -> Option<String> {
    get_keychain_key(KEYCHAIN_ACCOUNT_OPENAI_API_KEY)
}

fn get_keychain_key(account: &str) -> Option<String> {
    let keychain = SecKeychain::default().ok()?;
    let (password, _) = keychain
        .find_generic_password(KEYCHAIN_SERVICE, account)
        .ok()?;
    String::from_utf8(password.as_ref().to_vec()).ok()
}

fn set_api_key_in_keychain(api_key: &str) -> Result<(), String> {
    set_keychain_key(KEYCHAIN_ACCOUNT_OPENAI_API_KEY, api_key)
}

fn set_keychain_key(account: &str, api_key: &str) -> Result<(), String> {
    let keychain = SecKeychain::default().map_err(|e| e.to_string())?;

    if api_key.trim().is_empty() {
        if let Ok((_, item)) = keychain.find_generic_password(KEYCHAIN_SERVICE, account) {
            item.delete();
        }
        return Ok(());
    }

    keychain
        .set_generic_password(KEYCHAIN_SERVICE, account, api_key.as_bytes())
        .map_err(|e| e.to_string())
}

fn push_f32_samples(state: &RecordingState, session: u64, data: &[f32], channels: usize) {
    // A stream from an earlier session can still deliver a callback after a fast restart.
    if !state.is_session_active(session) {
        return;
    }
    if channels <= 1 {
        state.push_samples(data);
        return;
    }

    let mono: Vec<f32> = data
        .chunks(channels)
        .map(|frame| frame.iter().sum::<f32>() / frame.len() as f32)
        .collect();
    state.push_samples(&mono);
}

fn push_i16_samples(state: &RecordingState, session: u64, data: &[i16], channels: usize) {
    let samples: Vec<f32> = data.iter().map(|&s| s as f32 / i16::MAX as f32).collect();
    push_f32_samples(state, session, &samples, channels);
}

fn push_u16_samples(state: &RecordingState, session: u64, data: &[u16], channels: usize) {
    let samples: Vec<f32> = data
        .iter()
        .map(|&s| (s as f32 / u16::MAX as f32) * 2.0 - 1.0)
        .collect();
    push_f32_samples(state, session, &samples, channels);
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

fn load_api_key() -> Result<String, String> {
    if let Some(api_key) = get_api_key_from_keychain() {
        return Ok(api_key);
    }

    let config = load_config()?;
    let legacy_api_key = config.api_key.unwrap_or_default();
    if !legacy_api_key.is_empty() && set_api_key_in_keychain(&legacy_api_key).is_ok() {
        update_config(|config| config.api_key = None)?;
    }
    Ok(legacy_api_key)
}

#[tauri::command]
fn get_settings() -> Result<Settings, String> {
    let api_key = load_api_key()?;
    let config = load_config()?;
    Ok(Settings {
        api_key,
        openrouter_api_key: get_keychain_key(KEYCHAIN_ACCOUNT_OPENROUTER_API_KEY)
            .unwrap_or_default(),
        openrouter_model: config.openrouter_model.unwrap_or_default(),
        show_recording_overlay: config.show_recording_overlay.unwrap_or(true),
        realtime_transcription_enabled: config.realtime_transcription_enabled.unwrap_or(false),
        prompt: config.prompt.unwrap_or_default(),
        post_process_enabled: config.post_process_enabled.unwrap_or(false),
        post_process_prompt: config
            .post_process_prompt
            .unwrap_or_else(|| DEFAULT_POST_PROCESS_PROMPT.to_string()),
        transcription_provider: config.transcription_provider.unwrap_or_default(),
    })
}

#[tauri::command]
fn set_api_key(api_key: String) -> Result<(), String> {
    set_api_key_in_keychain(&api_key)?;

    update_config(|config| config.api_key = None)
}

#[tauri::command]
fn set_openrouter_api_key(api_key: String) -> Result<(), String> {
    set_keychain_key(KEYCHAIN_ACCOUNT_OPENROUTER_API_KEY, api_key.trim())
}

#[tauri::command]
fn set_openrouter_model(model: String) -> Result<(), String> {
    update_config(|config| config.openrouter_model = Some(model))
}

#[derive(Debug, Deserialize, Serialize)]
struct OpenrouterModel {
    id: String,
    name: String,
    architecture: ModelArchitecture,
}

#[derive(Debug, Deserialize, Serialize)]
struct ModelArchitecture {
    input_modalities: Vec<String>,
    output_modalities: Vec<String>,
}

#[derive(Deserialize)]
struct OpenrouterCatalog {
    data: Vec<OpenrouterModel>,
}

fn transcription_models(catalog: OpenrouterCatalog) -> Vec<OpenrouterModel> {
    let mut models: Vec<_> = catalog
        .data
        .into_iter()
        .filter(|model| {
            !model.id.trim().is_empty()
                && model
                    .architecture
                    .input_modalities
                    .iter()
                    .any(|m| m == "audio")
                && model
                    .architecture
                    .output_modalities
                    .iter()
                    .any(|m| m == "transcription")
        })
        .collect();
    models.sort_by(|a, b| a.name.cmp(&b.name).then(a.id.cmp(&b.id)));
    models.dedup_by(|a, b| a.id == b.id);
    models
}

#[tauri::command]
async fn get_openrouter_models() -> Result<Vec<OpenrouterModel>, String> {
    let response = api_client()?
        .get("https://openrouter.ai/api/v1/models?output_modalities=transcription")
        .timeout(Duration::from_secs(20))
        .send()
        .await
        .map_err(|e| format!("Could not refresh OpenRouter models: {e}"))?;
    if !response.status().is_success() {
        return Err(format!(
            "OpenRouter model catalog returned {}",
            response.status()
        ));
    }
    let catalog = response
        .json::<OpenrouterCatalog>()
        .await
        .map_err(|e| format!("Invalid OpenRouter model catalog: {e}"))?;
    Ok(transcription_models(catalog))
}

#[tauri::command]
async fn transcribe_openrouter(
    audio_path: String,
    api_key: String,
    model: String,
) -> Result<String, String> {
    use base64::Engine;
    if api_key.trim().is_empty() || model.trim().is_empty() {
        return Err(
            "Choose an OpenRouter speech-to-text model and enter your API key in Settings".into(),
        );
    }
    let audio = tokio::fs::read(audio_path)
        .await
        .map_err(|e| format!("Failed to read audio file: {e}"))?;
    if audio.len() as u64 > MAX_TRANSCRIPTION_FILE_BYTES {
        return Err("Recording exceeds the transcription upload limit".into());
    }
    let response = api_client()?
        .post("https://openrouter.ai/api/v1/audio/transcriptions")
        .bearer_auth(api_key.trim())
        .timeout(API_REQUEST_TIMEOUT)
        .json(&json!({
            "model": model,
            "input_audio": {"data": base64::engine::general_purpose::STANDARD.encode(audio), "format": "wav"},
            "language": TRANSCRIPTION_LANGUAGE,
            "response_format": "json"
        }))
        .send().await.map_err(|e| format!("OpenRouter transcription request failed: {e}"))?;
    if !response.status().is_success() {
        return Err(format!(
            "OpenRouter API error ({}): {}",
            response.status(),
            response.text().await.unwrap_or_default()
        ));
    }
    let result = response
        .json::<FileTranscriptionResponse>()
        .await
        .map_err(|e| format!("Invalid OpenRouter transcription response: {e}"))?;
    Ok(result.text.trim().to_string())
}

#[tauri::command]
fn set_show_recording_overlay(show_recording_overlay: bool) -> Result<(), String> {
    update_config(|config| config.show_recording_overlay = Some(show_recording_overlay))
}

#[tauri::command]
fn set_realtime_transcription_enabled(realtime_transcription_enabled: bool) -> Result<(), String> {
    update_config(|config| {
        config.realtime_transcription_enabled = Some(realtime_transcription_enabled)
    })
}

#[tauri::command]
fn set_prompt(prompt: String) -> Result<(), String> {
    update_config(|config| config.prompt = Some(prompt))
}

#[tauri::command]
fn set_post_process_enabled(post_process_enabled: bool) -> Result<(), String> {
    update_config(|config| config.post_process_enabled = Some(post_process_enabled))
}

#[tauri::command]
fn set_post_process_prompt(post_process_prompt: String) -> Result<(), String> {
    update_config(|config| config.post_process_prompt = Some(post_process_prompt))
}

#[tauri::command]
fn set_transcription_provider(transcription_provider: TranscriptionProvider) -> Result<(), String> {
    update_config(|config| config.transcription_provider = Some(transcription_provider))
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
        .download(api_client()?, |downloaded_bytes, total_bytes| {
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

/// Opens the HTTPS connection to OpenAI while the user is still speaking, so the upload
/// after they stop skips DNS, TCP, and TLS setup.
#[tauri::command]
fn prewarm_openai_connection() -> Result<(), String> {
    let client = api_client()?;
    tauri::async_runtime::spawn(async move {
        client
            .head("https://api.openai.com/v1/models")
            .timeout(API_CONNECT_TIMEOUT)
            .send()
            .await
            .ok();
    });
    Ok(())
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

    let state_clone = Arc::clone(state.inner());
    let handle = app.clone();
    let (ready_tx, ready_rx) = mpsc::channel();

    std::thread::spawn(move || {
        let host = cpal::default_host();
        let Some(device) = host.default_input_device() else {
            state_clone.cancel_session(session);
            let _ = ready_tx.send(Err("No input device available".to_string()));
            return;
        };

        let config = match device.default_input_config() {
            Ok(config) => config,
            Err(error) => {
                state_clone.cancel_session(session);
                let _ = ready_tx.send(Err(format!("Failed to get default input config: {error}")));
                return;
            }
        };

        *state_clone.sample_rate.lock() = config.sample_rate().0;
        let stream_config: cpal::StreamConfig = config.clone().into();
        let channels = usize::from(stream_config.channels);

        let stream_result = match config.sample_format() {
            cpal::SampleFormat::F32 => {
                let state_for_callback = Arc::clone(&state_clone);
                device.build_input_stream(
                    &stream_config,
                    move |data: &[f32], _: &cpal::InputCallbackInfo| {
                        push_f32_samples(&state_for_callback, session, data, channels);
                    },
                    |err| eprintln!("Stream error: {err}"),
                    None,
                )
            }
            cpal::SampleFormat::I16 => {
                let state_for_callback = Arc::clone(&state_clone);
                device.build_input_stream(
                    &stream_config,
                    move |data: &[i16], _: &cpal::InputCallbackInfo| {
                        push_i16_samples(&state_for_callback, session, data, channels);
                    },
                    |err| eprintln!("Stream error: {err}"),
                    None,
                )
            }
            cpal::SampleFormat::U16 => {
                let state_for_callback = Arc::clone(&state_clone);
                device.build_input_stream(
                    &stream_config,
                    move |data: &[u16], _: &cpal::InputCallbackInfo| {
                        push_u16_samples(&state_for_callback, session, data, channels);
                    },
                    |err| eprintln!("Stream error: {err}"),
                    None,
                )
            }
            sample_format => {
                state_clone.cancel_session(session);
                let _ = ready_tx.send(Err(format!(
                    "Unsupported input sample format: {sample_format:?}"
                )));
                return;
            }
        };

        let stream = match stream_result {
            Ok(stream) => stream,
            Err(error) => {
                state_clone.cancel_session(session);
                let _ = ready_tx.send(Err(format!("Failed to build input stream: {error}")));
                return;
            }
        };

        if let Err(error) = stream.play() {
            state_clone.cancel_session(session);
            let _ = ready_tx.send(Err(format!("Failed to start recording: {error}")));
            return;
        }

        let _ = ready_tx.send(Ok(()));
        let started_at = Instant::now();

        while state_clone.is_session_active(session) {
            if started_at.elapsed() >= MAX_RECORDING_DURATION {
                state_clone.stop();
                if let Some(window) = handle.get_window("main") {
                    window.emit("recording-time-limit-reached", ()).ok();
                }
                break;
            }

            std::thread::sleep(Duration::from_millis(10));
        }

        drop(stream);
    });

    match ready_rx.recv_timeout(Duration::from_secs(2)) {
        Ok(Ok(())) => {
            app.tray_handle().set_title("🔴").ok();
            play_sound_internal(&app, "start");
            Ok(())
        }
        Ok(Err(error)) => {
            app.tray_handle().set_title("❌").ok();
            Err(error)
        }
        Err(_) => {
            state.cancel_session(session);
            app.tray_handle().set_title("❌").ok();
            Err("Timed out while starting microphone input".into())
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

    // Generate filename with timestamp
    let timestamp = chrono::Local::now().format("%Y%m%d_%H%M%S");
    let filename = format!("{timestamp}.wav");
    let filepath = get_transcripts_dir()?.join(&filename);

    audio::write_wav_16k(
        &filepath,
        &audio::resample(&samples, sample_rate, audio::TARGET_SAMPLE_RATE),
    )?;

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

fn post_process_request_body(system_prompt: &str, transcript: &str) -> serde_json::Value {
    json!({
        "model": POST_PROCESS_MODEL,
        "reasoning": { "effort": POST_PROCESS_REASONING_EFFORT },
        "messages": [
            {
                "role": "system",
                "content": system_prompt
            },
            {
                "role": "user",
                "content": format!("Clean this transcript and return only the final text:\n\n{transcript}")
            }
        ]
    })
}

async fn post_process_transcript(
    client: &reqwest::Client,
    api_key: &str,
    transcript: &str,
    prompt: Option<String>,
) -> Result<String, String> {
    let system_prompt = prompt
        .filter(|p| !p.trim().is_empty())
        .unwrap_or_else(|| DEFAULT_POST_PROCESS_PROMPT.to_string());

    let response = client
        .post("https://openrouter.ai/api/v1/chat/completions")
        .bearer_auth(api_key.trim())
        .timeout(API_REQUEST_TIMEOUT)
        .json(&post_process_request_body(&system_prompt, transcript))
        .send()
        .await
        .map_err(|e| format!("Post-process request failed: {e}"))?;

    if !response.status().is_success() {
        let error_text = response.text().await.unwrap_or_default();
        return Err(format!("Post-process API error: {error_text}"));
    }

    let body: serde_json::Value = response
        .json()
        .await
        .map_err(|e| format!("Failed to read post-process response: {e}"))?;

    let cleaned = body["choices"][0]["message"]["content"]
        .as_str()
        .unwrap_or("")
        .trim()
        .to_string();

    if cleaned.is_empty() {
        return Err("Post-process returned an empty transcript".to_string());
    }

    Ok(cleaned)
}

#[tauri::command]
async fn transcribe(
    audio_path: String,
    api_key: String,
    prompt: Option<String>,
) -> Result<String, String> {
    let client = api_client()?;

    // Read the audio file
    let audio_data = tokio::fs::read(&audio_path)
        .await
        .map_err(|e| format!("Failed to read audio file: {e}"))?;

    let file_name = std::path::Path::new(&audio_path)
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("audio.wav")
        .to_string();

    // Create multipart form
    let part = reqwest::multipart::Part::bytes(audio_data)
        .file_name(file_name)
        .mime_str("audio/wav")
        .map_err(|e| e.to_string())?;

    let mut form = reqwest::multipart::Form::new()
        .text("model", "gpt-transcribe")
        .text("languages[]", TRANSCRIPTION_LANGUAGE)
        .part("file", part);

    // Add prompt for technical term recognition (e.g., code terms, proper nouns)
    if let Some(p) = prompt {
        if !p.is_empty() {
            form = form.text("prompt", p);
        }
    }

    // Send to OpenAI
    let response = client
        .post("https://api.openai.com/v1/audio/transcriptions")
        .header("Authorization", format!("Bearer {api_key}"))
        .timeout(API_REQUEST_TIMEOUT)
        .multipart(form)
        .send()
        .await
        .map_err(|e| format!("API request failed: {e}"))?;

    if !response.status().is_success() {
        let error_text = response.text().await.unwrap_or_default();
        return Err(format!("OpenAI API error: {error_text}"));
    }

    Ok(response
        .json::<FileTranscriptionResponse>()
        .await
        .map_err(|e| format!("Failed to read transcription response: {e}"))?
        .text
        .trim()
        .to_string())
}

/// Applies the optional OpenRouter cleanup pass; `api_key` is the OpenRouter key. Cleanup failures keep the raw transcript.
#[tauri::command]
async fn finalize_transcript(
    transcript: String,
    api_key: String,
    post_process_enabled: bool,
    post_process_prompt: Option<String>,
) -> Result<TranscriptionResult, String> {
    if !post_process_enabled {
        return Ok(TranscriptionResult {
            transcript,
            post_process_applied: false,
            post_process_error: None,
        });
    }
    if api_key.trim().is_empty() {
        return Ok(TranscriptionResult {
            transcript,
            post_process_applied: false,
            post_process_error: Some("Cleanup needs an OpenRouter API key".into()),
        });
    }

    let client = api_client()?;
    match post_process_transcript(client, &api_key, &transcript, post_process_prompt).await {
        Ok(cleaned) => Ok(TranscriptionResult {
            transcript: cleaned,
            post_process_applied: true,
            post_process_error: None,
        }),
        Err(error) => Ok(TranscriptionResult {
            transcript,
            post_process_applied: false,
            post_process_error: Some(error),
        }),
    }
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
            get_settings,
            set_api_key,
            set_openrouter_api_key,
            set_openrouter_model,
            get_openrouter_models,
            transcribe_openrouter,
            position_recording_overlay,
            set_show_recording_overlay,
            set_realtime_transcription_enabled,
            set_prompt,
            set_post_process_enabled,
            set_post_process_prompt,
            set_transcription_provider,
            get_local_model_status,
            download_local_model,
            prewarm_openai_connection,
            start_local_transcription,
            finish_local_transcription,
            cancel_local_transcription,
            transcribe_local,
            start_live_transcription,
            finish_live_transcription,
            cancel_live_transcription,
            finalize_transcript,
            register_escape_hotkey,
            unregister_escape_hotkey,
            start_recording,
            stop_recording,
            cancel_recording,
            pause_recording,
            is_paused,
            get_audio_level,
            prune_recordings,
            transcribe,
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
    use std::fs::File;
    use std::sync::atomic::{AtomicU64, Ordering};

    static NEXT_TEST_DIRECTORY: AtomicU64 = AtomicU64::new(0);

    fn retention_test_dir() -> PathBuf {
        let unique = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("system clock should be after Unix epoch")
            .as_nanos();
        let sequence = NEXT_TEST_DIRECTORY.fetch_add(1, Ordering::Relaxed);
        std::env::temp_dir().join(format!(
            "scribe-test-{}-{unique}-{sequence}",
            std::process::id()
        ))
    }

    #[test]
    fn recording_duration_stays_below_the_upload_limit() {
        assert_eq!(MAX_RECORDING_DURATION, Duration::from_secs(750));
        let bytes = MAX_RECORDING_DURATION.as_secs()
            * u64::from(audio::TARGET_SAMPLE_RATE)
            * WAV_BYTES_PER_SAMPLE;
        assert!(bytes < 25_000_000);
    }

    #[test]
    fn missing_provider_defaults_to_openai_and_round_trips() {
        let legacy: Config = serde_json::from_str(r#"{"prompt":"x"}"#).expect("parse legacy");
        assert_eq!(
            legacy.transcription_provider.unwrap_or_default(),
            TranscriptionProvider::Openai
        );

        let local: Config =
            serde_json::from_str(r#"{"transcription_provider":"local"}"#).expect("parse local");
        assert_eq!(
            local.transcription_provider,
            Some(TranscriptionProvider::Local)
        );
    }

    #[test]
    fn openrouter_settings_round_trip_without_storing_credentials() {
        let config: Config = serde_json::from_value(json!({
            "transcription_provider": "openrouter",
            "openrouter_model": "provider/speech-model"
        }))
        .unwrap();
        let saved = serde_json::to_value(&config).unwrap();
        assert_eq!(saved["transcription_provider"], "openrouter");
        assert_eq!(saved["openrouter_model"], "provider/speech-model");
        assert!(saved.get("openrouter_api_key").is_none());
    }

    #[test]
    fn cleanup_request_targets_openrouter_luna_without_temperature() {
        let body = post_process_request_body("Clean it.", "um hello");

        assert_eq!(body["model"], "openai/gpt-6-luna");
        assert_eq!(body["reasoning"]["effort"], "none");
        // Reasoning models reject sampling parameters.
        assert!(body.get("temperature").is_none());
        assert_eq!(body["messages"][0]["content"], "Clean it.");
        assert!(body["messages"][1]["content"]
            .as_str()
            .unwrap()
            .ends_with("um hello"));
    }

    #[test]
    fn catalog_only_offers_audio_transcription_models() {
        let catalog = serde_json::from_value(json!({"data": [
            {"id": "z/stt", "name": "Z speech", "architecture": {"input_modalities": ["audio"], "output_modalities": ["transcription"]}},
            {"id": "a/stt", "name": "A speech", "architecture": {"input_modalities": ["audio"], "output_modalities": ["transcription"]}},
            {"id": "chat", "name": "Audio chat", "architecture": {"input_modalities": ["audio"], "output_modalities": ["text"]}},
            {"id": "tts", "name": "Speech output", "architecture": {"input_modalities": ["text"], "output_modalities": ["audio"]}},
            {"id": "", "name": "Broken", "architecture": {"input_modalities": ["audio"], "output_modalities": ["transcription"]}}
        ]})).unwrap();
        let ids: Vec<_> = transcription_models(catalog)
            .into_iter()
            .map(|m| m.id)
            .collect();
        assert_eq!(ids, vec!["a/stt", "z/stt"]);
        assert!(serde_json::from_value::<OpenrouterCatalog>(
            json!({"data": [{"id": "missing-fields"}]})
        )
        .is_err());
    }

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

    #[test]
    fn recording_retention_deletes_only_expired_scribe_wavs() {
        let directory = retention_test_dir();
        fs::create_dir_all(&directory).expect("create retention test directory");
        let expired = directory.join("20240101_120000.wav");
        let retained = directory.join("20240201_120000.wav");
        let unrelated = directory.join("meeting.wav");
        File::create(&expired).expect("create expired recording");
        File::create(&retained).expect("create retained recording");
        File::create(&unrelated).expect("create unrelated wav");

        let now = chrono::NaiveDateTime::parse_from_str("20240215_120000", "%Y%m%d_%H%M%S")
            .expect("parse test timestamp");
        let result = prune_recordings_in(&directory, 30, now).expect("prune recordings");

        assert_eq!(result.deleted_count, 1);
        assert!(!expired.exists());
        assert!(retained.exists());
        assert!(unrelated.exists());

        fs::remove_dir_all(&directory).expect("remove retention test directory");
    }

    #[test]
    fn zero_retention_days_keeps_recordings() {
        let directory = retention_test_dir();
        fs::create_dir_all(&directory).expect("create retention test directory");
        let recording = directory.join("20200101_120000.wav");
        File::create(&recording).expect("create recording");
        let now = chrono::NaiveDateTime::parse_from_str("20240215_120000", "%Y%m%d_%H%M%S")
            .expect("parse test timestamp");

        let result = prune_recordings_in(&directory, 0, now).expect("prune recordings");

        assert_eq!(result.deleted_count, 0);
        assert!(recording.exists());

        fs::remove_dir_all(&directory).expect("remove retention test directory");
    }

    #[test]
    fn config_save_is_atomic_and_round_trips() {
        let directory = retention_test_dir();
        fs::create_dir_all(&directory).expect("create config test directory");
        let path = directory.join("config.json");
        let config = Config {
            show_recording_overlay: Some(false),
            ..Config::default()
        };

        save_config_to(&path, &config).expect("save config");
        let saved = load_config_from(&path).expect("load config");

        assert_eq!(saved.show_recording_overlay, Some(false));
        assert!(!path.with_extension("json.tmp").exists());

        fs::remove_dir_all(&directory).expect("remove config test directory");
    }

    #[test]
    fn invalid_config_is_reported_instead_of_resetting_to_defaults() {
        let directory = retention_test_dir();
        fs::create_dir_all(&directory).expect("create config test directory");
        let path = directory.join("config.json");
        fs::write(&path, "not json").expect("write invalid config");

        let error = load_config_from(&path).expect_err("invalid config should fail");

        assert!(error.contains("Failed to parse config"));

        fs::remove_dir_all(&directory).expect("remove config test directory");
    }
}
