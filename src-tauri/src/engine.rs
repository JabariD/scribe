//! The transcription provider seam. An `Engine` is chosen from settings when dictation
//! starts, may work while the user speaks, and turns the finished recording into raw text.
//! Work done during recording is preferred; any failure there falls back to the saved WAV.

use crate::cloud;
use crate::config::{Settings, TranscriptionProvider};
use crate::local::{self, LocalEngine};
use crate::realtime;
use crate::recording::RecordingState;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use tauri::{AppHandle, Manager};
use tokio::sync::oneshot;

type LiveResult = oneshot::Receiver<Result<String, String>>;

pub struct Transcript {
    pub text: String,
    pub model: String,
}

/// Progress notes for the app log. Failures that fall back are reported here, not returned.
pub trait Log {
    fn info(&self, message: &str);
    fn error(&self, message: &str);
}

pub enum Engine {
    OpenaiFile {
        api_key: String,
        prompt: String,
    },
    OpenaiRealtime {
        api_key: String,
        prompt: String,
        live: Option<LiveResult>,
    },
    Openrouter {
        api_key: String,
        model: String,
    },
    Local {
        live: bool,
    },
}

impl Engine {
    /// Picks the engine for these settings, or explains what the user must set up first.
    pub fn for_settings(settings: &Settings, local_model_installed: bool) -> Result<Self, String> {
        match settings.transcription_provider {
            TranscriptionProvider::Local if !local_model_installed => {
                Err("Download the local model in Settings first".into())
            }
            TranscriptionProvider::Local => Ok(Self::Local { live: false }),
            TranscriptionProvider::Openrouter if settings.openrouter_api_key.trim().is_empty() => {
                Err("Please enter your OpenRouter API key first".into())
            }
            TranscriptionProvider::Openrouter if settings.openrouter_model.is_empty() => {
                Err("Choose an OpenRouter speech-to-text model in Settings first".into())
            }
            TranscriptionProvider::Openrouter => Ok(Self::Openrouter {
                api_key: settings.openrouter_api_key.clone(),
                model: settings.openrouter_model.clone(),
            }),
            TranscriptionProvider::Openai if settings.api_key.is_empty() => {
                Err("Please enter your OpenAI API key first".into())
            }
            TranscriptionProvider::Openai if settings.realtime_transcription_enabled => {
                Ok(Self::OpenaiRealtime {
                    api_key: settings.api_key.clone(),
                    prompt: settings.prompt.clone(),
                    live: None,
                })
            }
            TranscriptionProvider::Openai => Ok(Self::OpenaiFile {
                api_key: settings.api_key.clone(),
                prompt: settings.prompt.clone(),
            }),
        }
    }

    /// Starts any work that can happen while the user speaks. Call once audio is flowing.
    pub fn begin(&mut self, app: &AppHandle, log: &impl Log) {
        match self {
            Self::Local { live } => match start_local(app) {
                Ok(()) => *live = true,
                Err(error) => log.error(&format!(
                    "Local transcription will run after stopping: {error}"
                )),
            },
            Self::OpenaiFile { .. } => cloud::prewarm_openai_connection(),
            Self::OpenaiRealtime {
                api_key,
                prompt,
                live,
            } => {
                let (result, buffered_milliseconds) =
                    start_realtime(app, api_key.clone(), prompt.clone());
                *live = Some(result);
                log.info(&if buffered_milliseconds > 0 {
                    format!(
                        "Realtime transcription started with {buffered_milliseconds} ms of buffered audio"
                    )
                } else {
                    format!(
                        "Realtime transcription started with {}",
                        realtime::LIVE_TRANSCRIPTION_MODEL
                    )
                });
            }
            Self::Openrouter { .. } => {}
        }
    }

    /// Produces the raw transcript of the recording saved at `audio_path`.
    pub async fn finish(
        self,
        app: &AppHandle,
        audio_path: &Path,
        log: &impl Log,
    ) -> Result<Transcript, String> {
        match self {
            Self::Openrouter { api_key, model } => Ok(Transcript {
                text: cloud::transcribe_openrouter(audio_path, &api_key, &model).await?,
                model,
            }),
            Self::Local { live } => {
                if live {
                    match finish_local(app).await {
                        Ok(text) => return Ok(local_transcript(text)),
                        Err(error) => log.error(&format!(
                            "Local transcription failed; retrying from saved audio: {error}"
                        )),
                    }
                }
                Ok(local_transcript(
                    transcribe_local_file(app, audio_path.to_path_buf()).await?,
                ))
            }
            Self::OpenaiRealtime {
                api_key,
                prompt,
                live,
            } => {
                if let Some(result) = live {
                    match finish_realtime(app, result).await {
                        Ok(text) => {
                            log.info("Realtime transcript completed");
                            return Ok(Transcript {
                                text,
                                model: realtime::LIVE_TRANSCRIPTION_MODEL.into(),
                            });
                        }
                        Err(error) => log.error(&format!(
                            "Realtime transcription failed; retrying from saved audio: {error}"
                        )),
                    }
                }
                transcribe_openai_file(audio_path, &api_key, &prompt).await
            }
            Self::OpenaiFile { api_key, prompt } => {
                transcribe_openai_file(audio_path, &api_key, &prompt).await
            }
        }
    }

    /// Stops any work started by `begin`. Call when the recording is discarded.
    pub fn cancel(self, app: &AppHandle) {
        match self {
            Self::Local { live: true } => app.state::<LocalEngine>().cancel_session(),
            Self::OpenaiRealtime { live: Some(_), .. } => {
                app.state::<Arc<RecordingState>>().stop_live_audio()
            }
            _ => {}
        }
    }
}

fn local_transcript(text: String) -> Transcript {
    Transcript {
        text,
        model: local::LOCAL_MODEL_NAME.into(),
    }
}

async fn transcribe_openai_file(
    audio_path: &Path,
    api_key: &str,
    prompt: &str,
) -> Result<Transcript, String> {
    Ok(Transcript {
        text: cloud::transcribe(audio_path, api_key, prompt).await?,
        model: cloud::FILE_TRANSCRIPTION_MODEL.into(),
    })
}

fn start_local(app: &AppHandle) -> Result<(), String> {
    let recording = app.state::<Arc<RecordingState>>();
    let engine = app.state::<LocalEngine>();
    if !recording.is_active() {
        return Err("Start recording before local transcription".into());
    }
    if !engine.status()?.installed {
        return Err("The local model is not downloaded. Download it in Settings.".into());
    }
    engine.start_session(Arc::clone(recording.inner()));
    Ok(())
}

async fn finish_local(app: &AppHandle) -> Result<String, String> {
    let app = app.clone();
    tauri::async_runtime::spawn_blocking(move || app.state::<LocalEngine>().finish_session())
        .await
        .map_err(|error| format!("Local transcription task failed: {error}"))?
}

async fn transcribe_local_file(app: &AppHandle, audio_path: PathBuf) -> Result<String, String> {
    let app = app.clone();
    tauri::async_runtime::spawn_blocking(move || {
        app.state::<LocalEngine>().transcribe_file(&audio_path)
    })
    .await
    .map_err(|error| format!("Local transcription task failed: {error}"))?
}

/// Streams the recording to OpenAI as it is captured, starting with what is already
/// buffered. Returns the pending result and how much audio was buffered.
fn start_realtime(app: &AppHandle, api_key: String, prompt: String) -> (LiveResult, u64) {
    let recording = app.state::<Arc<RecordingState>>();
    let audio = recording.start_live_audio();
    let sample_rate = *recording.sample_rate.lock();
    let buffered_milliseconds = if sample_rate == 0 {
        0
    } else {
        (audio.initial_samples.len() as u64).saturating_mul(1_000) / u64::from(sample_rate)
    };
    let (sender, receiver) = oneshot::channel();
    tauri::async_runtime::spawn(async move {
        let result = realtime::transcribe_audio_stream(
            api_key,
            prompt,
            sample_rate,
            audio.initial_samples,
            audio.receiver,
        )
        .await;
        let _ = sender.send(result);
    });
    (receiver, buffered_milliseconds)
}

async fn finish_realtime(app: &AppHandle, result: LiveResult) -> Result<String, String> {
    let dropped_samples = app
        .state::<Arc<RecordingState>>()
        .live_audio_dropped_samples();
    if dropped_samples > 0 {
        return Err(format!(
            "Realtime audio stream dropped {dropped_samples} samples; using saved recording"
        ));
    }

    tokio::time::timeout(Duration::from_secs(10), result)
        .await
        .map_err(|_| "Timed out while finishing realtime transcription".to_string())?
        .map_err(|_| "Realtime transcription ended unexpectedly".to_string())?
}

#[cfg(test)]
mod tests {
    use super::*;

    fn settings(provider: TranscriptionProvider) -> Settings {
        Settings {
            api_key: String::new(),
            openrouter_api_key: String::new(),
            openrouter_model: String::new(),
            show_recording_overlay: true,
            realtime_transcription_enabled: false,
            prompt: String::new(),
            post_process_enabled: false,
            post_process_prompt: String::new(),
            transcription_provider: provider,
        }
    }

    fn setup_error(settings: &Settings, local_installed: bool) -> Option<String> {
        Engine::for_settings(settings, local_installed).err()
    }

    #[test]
    fn each_provider_names_its_missing_setup() {
        let local = settings(TranscriptionProvider::Local);
        assert_eq!(
            setup_error(&local, false).as_deref(),
            Some("Download the local model in Settings first")
        );
        assert!(matches!(
            Engine::for_settings(&local, true),
            Ok(Engine::Local { live: false })
        ));

        let mut openrouter = settings(TranscriptionProvider::Openrouter);
        openrouter.openrouter_api_key = "   ".into();
        assert_eq!(
            setup_error(&openrouter, false).as_deref(),
            Some("Please enter your OpenRouter API key first")
        );
        openrouter.openrouter_api_key = "sk-or".into();
        assert_eq!(
            setup_error(&openrouter, false).as_deref(),
            Some("Choose an OpenRouter speech-to-text model in Settings first")
        );
        openrouter.openrouter_model = "vendor/stt".into();
        assert!(matches!(
            Engine::for_settings(&openrouter, false),
            Ok(Engine::Openrouter { model, .. }) if model == "vendor/stt"
        ));

        let openai = settings(TranscriptionProvider::Openai);
        assert_eq!(
            setup_error(&openai, true).as_deref(),
            Some("Please enter your OpenAI API key first")
        );
    }

    #[test]
    fn openai_uses_realtime_only_when_enabled() {
        let mut openai = settings(TranscriptionProvider::Openai);
        openai.api_key = "sk".into();
        assert!(matches!(
            Engine::for_settings(&openai, false),
            Ok(Engine::OpenaiFile { .. })
        ));

        openai.realtime_transcription_enabled = true;
        assert!(matches!(
            Engine::for_settings(&openai, false),
            Ok(Engine::OpenaiRealtime { live: None, .. })
        ));
    }
}
