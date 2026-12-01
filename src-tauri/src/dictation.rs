//! The dictation session: one recording from hotkey to clipboard. Rust owns the whole
//! lifecycle so there is a single source of truth for what is happening; the UI sends
//! commands and renders the `dictation` events this module emits.
//!
//! `Dictation::claim` is the pure core: it decides what a command means in the current
//! phase and moves the phase under one lock, so overlapping commands (a fast double press,
//! Escape racing the hotkey) cannot both act. Everything else here is the I/O shell.

use crate::engine::{self, Engine};
use crate::local::LocalEngine;
use crate::recording::RecordingState;
use crate::{capture, cloud, config, sounds, storage};
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use std::sync::Arc;
use std::time::Instant;
use tauri::{AppHandle, ClipboardManager, GlobalShortcutManager, Manager};

pub const TOGGLE_SHORTCUT: &str = "CommandOrControl+Shift+Space";
const CANCEL_SHORTCUT: &str = "Escape";
const NO_AUDIO_CONTENT: &str = "No audio detected. Please check microphone permissions in System Settings → Privacy & Security → Microphone";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Phase {
    Idle,
    Starting,
    Recording,
    Paused,
    Processing,
    /// A discard is releasing the microphone; a new start must wait for it.
    Canceling,
    Done,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Command {
    /// Start when idle, finish when recording. The hotkey and the record button.
    Toggle,
    /// Finish the recording, if there is one.
    Stop,
    /// Discard the recording, if there is one.
    Cancel,
    /// Pause or resume the recording, if there is one.
    Pause,
    /// Return a finished session (success or error) to idle once the UI has shown it.
    Dismiss,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Step {
    Begin,
    Finish,
    Discard,
    /// Pause (true) or resume (false); the target comes from the claimed phase.
    SetPaused(bool),
    Dismiss,
    Ignore,
}

/// Where a failure happened, so the UI can decide how loudly to surface it.
#[derive(Debug, Clone, Copy, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Stage {
    /// Missing settings; nothing was started.
    Setup,
    /// The microphone or session could not start.
    Start,
    /// Recording, transcription, or copying failed after the user stopped.
    Finish,
}

/// The `dictation` event payload: the session's new phase plus what the UI needs to show it.
#[derive(Debug, Clone, Serialize)]
#[serde(tag = "phase", rename_all = "lowercase")]
pub enum Event {
    Idle,
    Starting,
    Recording,
    Paused,
    Processing,
    Success {
        transcript: String,
        model: String,
        post_process_applied: bool,
        /// Set when the transcript could not be copied; it is still delivered for history.
        copy_error: Option<String>,
    },
    Error {
        message: String,
        stage: Stage,
    },
}

#[derive(Serialize, Clone)]
struct LogEntry<'a> {
    message: &'a str,
    level: &'a str,
}

struct AppLog<'a>(&'a AppHandle);

impl engine::Log for AppLog<'_> {
    fn info(&self, message: &str) {
        log(self.0, message, "info");
    }
    fn error(&self, message: &str) {
        log(self.0, message, "error");
    }
}

fn log(app: &AppHandle, message: &str, level: &str) {
    app.emit_all("dictation-log", LogEntry { message, level })
        .ok();
}

pub struct Dictation {
    phase: Mutex<Phase>,
    engine: Mutex<Option<Engine>>,
}

impl Default for Dictation {
    fn default() -> Self {
        Self {
            phase: Mutex::new(Phase::Idle),
            engine: Mutex::new(None),
        }
    }
}

impl Dictation {
    /// Decides what `command` does now and claims the transition. Commands that arrive while
    /// a start or finish is in flight are ignored, as is anything that does not apply.
    fn claim(&self, command: Command) -> Step {
        let mut phase = self.phase.lock();
        let (step, next) = match (command, *phase) {
            (Command::Toggle, Phase::Idle | Phase::Done) => (Step::Begin, Phase::Starting),
            (Command::Toggle | Command::Stop, Phase::Recording | Phase::Paused) => {
                (Step::Finish, Phase::Processing)
            }
            (Command::Cancel, Phase::Recording | Phase::Paused) => {
                (Step::Discard, Phase::Canceling)
            }
            (Command::Pause, Phase::Recording) => (Step::SetPaused(true), Phase::Paused),
            (Command::Pause, Phase::Paused) => (Step::SetPaused(false), Phase::Recording),
            (Command::Dismiss, Phase::Done) => (Step::Dismiss, Phase::Idle),
            (_, current) => (Step::Ignore, current),
        };
        *phase = next;
        step
    }

    fn set_phase(&self, phase: Phase) {
        *self.phase.lock() = phase;
    }
}

/// Runs `command` against the session. Safe to call from any thread, including hotkey
/// callbacks: the decision is made here, and the slow work runs off the caller's thread.
pub fn handle(app: &AppHandle, command: Command) {
    let step = app.state::<Dictation>().claim(command);
    let app = app.clone();
    match step {
        Step::Ignore => {}
        // Opening the microphone blocks, and global shortcuts must not be (un)registered
        // from the main thread that runs shortcut callbacks.
        Step::Begin => {
            std::thread::spawn(move || begin(&app));
        }
        Step::Finish => {
            tauri::async_runtime::spawn(async move { finish(&app).await });
        }
        Step::Discard => {
            std::thread::spawn(move || discard(&app));
        }
        // Applied inline so pause events keep the order their claims were made in.
        Step::SetPaused(paused) => set_paused(&app, paused),
        Step::Dismiss => {
            app.tray_handle().set_title("").ok();
            emit(&app, Event::Idle);
        }
    }
}

#[tauri::command]
pub fn dictation_command(app: AppHandle, command: Command) {
    handle(&app, command);
}

fn emit(app: &AppHandle, event: Event) {
    app.emit_all("dictation", event).ok();
}

fn play(app: &AppHandle, sound: &'static str) {
    app.run_on_main_thread(move || sounds::play_on_main_thread(sound))
        .ok();
}

fn fail(app: &AppHandle, message: String, stage: Stage) {
    app.state::<Dictation>().set_phase(Phase::Done);
    if !matches!(stage, Stage::Setup) {
        app.tray_handle().set_title("❌").ok();
    }
    log(app, &message, "error");
    play(app, "error");
    emit(app, Event::Error { message, stage });
}

fn begin(app: &AppHandle) {
    let settings = match config::get_settings() {
        Ok(settings) => settings,
        Err(error) => {
            return fail(
                app,
                format!("Failed to load settings: {error}"),
                Stage::Setup,
            )
        }
    };
    let local_model_installed = app
        .state::<LocalEngine>()
        .status()
        .map(|status| status.installed)
        .unwrap_or(false);
    let mut engine = match Engine::for_settings(&settings, local_model_installed) {
        Ok(engine) => engine,
        Err(message) => return fail(app, message, Stage::Setup),
    };

    emit(app, Event::Starting);

    let recording = app.state::<Arc<RecordingState>>();
    let Some(session) = recording.start() else {
        return fail(
            app,
            "Failed to start recording: Already recording".into(),
            Stage::Start,
        );
    };
    let on_time_limit = {
        let app = app.clone();
        move || handle(&app, Command::Stop)
    };
    if let Err(error) = capture::open_microphone(recording.inner(), session, on_time_limit) {
        return fail(
            app,
            format!("Failed to start recording: {error}"),
            Stage::Start,
        );
    }
    app.tray_handle().set_title("🔴").ok();
    play(app, "start");

    engine.begin(app, &AppLog(app));

    let escape = {
        let app = app.clone();
        app.global_shortcut_manager()
            .register(CANCEL_SHORTCUT, move || handle(&app, Command::Cancel))
    };
    if let Err(error) = escape {
        engine.cancel(app);
        recording.cancel();
        return fail(
            app,
            format!("Failed to start recording: Failed to register escape: {error}"),
            Stage::Start,
        );
    }

    *app.state::<Dictation>().engine.lock() = Some(engine);
    log(app, "Recording started", "info");
    app.state::<Dictation>().set_phase(Phase::Recording);
    emit(app, Event::Recording);
}

async fn finish(app: &AppHandle) {
    emit(app, Event::Processing);
    app.global_shortcut_manager()
        .unregister(CANCEL_SHORTCUT)
        .ok();
    let engine = app.state::<Dictation>().engine.lock().take();
    let Some(engine) = engine else {
        return fail(app, "Recording is not active".into(), Stage::Finish);
    };

    match transcribe(app, engine).await {
        Ok(event) => {
            app.state::<Dictation>().set_phase(Phase::Done);
            let copy_error = match &event {
                Event::Success { copy_error, .. } => copy_error.clone(),
                _ => None,
            };
            if let Some(message) = &copy_error {
                log(app, message, "error");
            }
            let copied = copy_error.is_none();
            app.tray_handle()
                .set_title(if copied { "✅" } else { "❌" })
                .ok();
            play(app, if copied { "success" } else { "error" });
            emit(app, event);
        }
        Err(message) => fail(app, message, Stage::Finish),
    }
}

/// Stops capture, transcribes and optionally cleans up the recording, and copies the result.
async fn transcribe(app: &AppHandle, engine: Engine) -> Result<Event, String> {
    let recording = app.state::<Arc<RecordingState>>();
    let samples = recording.stop();
    app.tray_handle().set_title("").ok();
    play(app, "stop");

    let saved = if samples.is_empty() {
        Err("No audio recorded".to_string())
    } else if !recording.has_audio_content() {
        Err(NO_AUDIO_CONTENT.to_string())
    } else {
        storage::save_recording(&samples, *recording.sample_rate.lock())
    };
    let audio_path = match saved {
        Ok(path) => path,
        Err(error) => {
            engine.cancel(app);
            return Err(error);
        }
    };

    app.tray_handle().set_title("⏳").ok();
    // Cleanup settings are read now, not at start, so a change made mid-recording applies.
    let settings = match config::get_settings() {
        Ok(settings) => settings,
        Err(error) => {
            engine.cancel(app);
            return Err(error);
        }
    };
    log(
        app,
        if settings.post_process_enabled {
            "Finishing transcript with post-processing"
        } else {
            "Finishing transcript"
        },
        "info",
    );

    let started_at = Instant::now();
    let raw = engine.finish(app, &audio_path, &AppLog(app)).await?;
    let cleaned = cloud::finalize_transcript(
        raw.text,
        &settings.openrouter_api_key,
        settings.post_process_enabled,
        &settings.post_process_prompt,
    )
    .await;
    log(
        app,
        &format!(
            "Transcribed with {} in {} ms after stopping",
            raw.model,
            started_at.elapsed().as_millis()
        ),
        "info",
    );
    if let Some(error) = &cleaned.post_process_error {
        log(app, &format!("Post-processing skipped: {error}"), "error");
    }

    let copy_error = match app
        .clipboard_manager()
        .write_text(cleaned.transcript.clone())
    {
        Ok(()) => {
            log(
                app,
                if cleaned.post_process_applied {
                    "Cleaned transcript copied to clipboard"
                } else {
                    "Transcript copied to clipboard"
                },
                "success",
            );
            None
        }
        Err(error) => Some(format!("Failed to copy transcript: {error}")),
    };

    Ok(Event::Success {
        transcript: cleaned.transcript,
        model: raw.model,
        post_process_applied: cleaned.post_process_applied,
        copy_error,
    })
}

fn discard(app: &AppHandle) {
    app.global_shortcut_manager()
        .unregister(CANCEL_SHORTCUT)
        .ok();
    if let Some(engine) = app.state::<Dictation>().engine.lock().take() {
        engine.cancel(app);
    }
    app.state::<Arc<RecordingState>>().cancel();
    app.tray_handle().set_title("").ok();
    play(app, "cancel");
    log(app, "Recording canceled", "info");
    app.state::<Dictation>().set_phase(Phase::Idle);
    emit(app, Event::Idle);
}

fn set_paused(app: &AppHandle, paused: bool) {
    app.state::<Arc<RecordingState>>().set_paused(paused);
    play(app, "pause");
    app.tray_handle()
        .set_title(if paused { "⏸️" } else { "🔴" })
        .ok();
    emit(
        app,
        if paused {
            Event::Paused
        } else {
            Event::Recording
        },
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dictation_in(phase: Phase) -> Dictation {
        let dictation = Dictation::default();
        dictation.set_phase(phase);
        dictation
    }

    #[test]
    fn fast_double_toggle_starts_only_once() {
        let dictation = Dictation::default();

        assert_eq!(dictation.claim(Command::Toggle), Step::Begin);
        assert_eq!(dictation.claim(Command::Toggle), Step::Ignore);
        assert_eq!(dictation.claim(Command::Cancel), Step::Ignore);
    }

    #[test]
    fn stop_while_finishing_is_ignored_until_the_result_is_shown() {
        let dictation = dictation_in(Phase::Recording);

        assert_eq!(dictation.claim(Command::Toggle), Step::Finish);
        assert_eq!(dictation.claim(Command::Toggle), Step::Ignore);
        assert_eq!(dictation.claim(Command::Stop), Step::Ignore);

        dictation.set_phase(Phase::Done);
        assert_eq!(dictation.claim(Command::Toggle), Step::Begin);
    }

    #[test]
    fn concurrent_toggles_claim_exactly_one_start() {
        let dictation = Arc::new(Dictation::default());
        let starts: usize = (0..8)
            .map(|_| {
                let dictation = Arc::clone(&dictation);
                std::thread::spawn(move || dictation.claim(Command::Toggle) == Step::Begin)
            })
            .collect::<Vec<_>>()
            .into_iter()
            .map(|thread| usize::from(thread.join().unwrap()))
            .sum();

        assert_eq!(starts, 1);
    }

    #[test]
    fn pause_flips_and_cancel_discards_from_either_state() {
        let dictation = dictation_in(Phase::Recording);
        assert_eq!(dictation.claim(Command::Pause), Step::SetPaused(true));
        assert_eq!(dictation.claim(Command::Stop), Step::Finish);

        let paused = dictation_in(Phase::Paused);
        assert_eq!(paused.claim(Command::Pause), Step::SetPaused(false));
        assert_eq!(paused.claim(Command::Pause), Step::SetPaused(true));
        assert_eq!(paused.claim(Command::Cancel), Step::Discard);
        // The new recording waits until the discarded one has released the microphone.
        assert_eq!(paused.claim(Command::Toggle), Step::Ignore);
        paused.set_phase(Phase::Idle);
        assert_eq!(paused.claim(Command::Toggle), Step::Begin);
    }

    #[test]
    fn dismiss_only_clears_a_finished_session() {
        assert_eq!(
            dictation_in(Phase::Done).claim(Command::Dismiss),
            Step::Dismiss
        );
        assert_eq!(
            dictation_in(Phase::Recording).claim(Command::Dismiss),
            Step::Ignore
        );
        assert_eq!(
            dictation_in(Phase::Starting).claim(Command::Dismiss),
            Step::Ignore
        );
    }

    #[test]
    fn commands_from_the_ui_use_lowercase_names() {
        let command: Command = serde_json::from_str("\"toggle\"").unwrap();
        assert_eq!(command, Command::Toggle);
        assert!(serde_json::from_str::<Command>("\"start\"").is_err());
    }
}
