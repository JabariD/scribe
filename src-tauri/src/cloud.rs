//! Cloud APIs: OpenAI and OpenRouter file transcription, the OpenRouter model catalog, and
//! the OpenRouter transcript cleanup pass. One shared HTTP client serves all of them.

use serde::{Deserialize, Serialize};
use serde_json::json;
use std::path::Path;
use std::sync::OnceLock;
use std::time::Duration;

/// A transcript after the optional cleanup pass. Cleanup never fails the transcript: on
/// error the raw text is kept and the reason is reported in `post_process_error`.
pub struct TranscriptionResult {
    pub transcript: String,
    pub post_process_applied: bool,
    pub post_process_error: Option<String>,
}

#[derive(Deserialize)]
struct FileTranscriptionResponse {
    text: String,
}

// Cleanup runs on OpenRouter so it needs one key whatever the transcription provider.
// GPT-6 Luna is a reasoning model, so no `temperature`. Effort "none" measured ~1.6 s per
// cleanup vs ~3.5 s at "low" with the same output (Nov 2026); this rewrite needs no reasoning.
const POST_PROCESS_MODEL: &str = "openai/gpt-6-luna";
const POST_PROCESS_REASONING_EFFORT: &str = "none";
const TRANSCRIPTION_LANGUAGE: &str = "en";
pub const FILE_TRANSCRIPTION_MODEL: &str = "gpt-transcribe";
pub const DEFAULT_POST_PROCESS_PROMPT: &str = "Clean up this voice transcript. Remove filler words like um, uh, ah, and you know. Fix punctuation, capitalization, spelling, and grammar. Preserve the speaker's meaning, wording, tone, and formatting as much as possible. Return only the cleaned transcript.";
// Keep mono 16 kHz PCM16 WAV uploads below the Transcriptions API's 25 MB limit.
pub const MAX_TRANSCRIPTION_FILE_BYTES: u64 = 24_000_000;
pub const API_CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const API_REQUEST_TIMEOUT: Duration = Duration::from_secs(180);
// Longer than a typical dictation, so the connection warmed at record start is still open.
const API_POOL_IDLE_TIMEOUT: Duration = Duration::from_secs(5 * 60);

/// One client for the app's lifetime so HTTPS connections are reused instead of
/// paying a TCP + TLS handshake on every transcription.
pub fn api_client() -> Result<&'static reqwest::Client, String> {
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

#[derive(Debug, Deserialize, Serialize)]
pub struct OpenrouterModel {
    id: String,
    name: String,
    architecture: ModelArchitecture,
}

#[derive(Debug, Deserialize, Serialize)]
pub struct ModelArchitecture {
    input_modalities: Vec<String>,
    output_modalities: Vec<String>,
}

#[derive(Deserialize)]
pub struct OpenrouterCatalog {
    data: Vec<OpenrouterModel>,
}

pub fn transcription_models(catalog: OpenrouterCatalog) -> Vec<OpenrouterModel> {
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
pub async fn get_openrouter_models() -> Result<Vec<OpenrouterModel>, String> {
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

pub async fn transcribe_openrouter(
    audio_path: &Path,
    api_key: &str,
    model: &str,
) -> Result<String, String> {
    use base64::Engine;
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

/// Opens the HTTPS connection to OpenAI while the user is still speaking, so the upload
/// after they stop skips DNS, TCP, and TLS setup.
pub fn prewarm_openai_connection() {
    let Ok(client) = api_client() else {
        return;
    };
    tauri::async_runtime::spawn(async move {
        client
            .head("https://api.openai.com/v1/models")
            .timeout(API_CONNECT_TIMEOUT)
            .send()
            .await
            .ok();
    });
}

pub fn post_process_request_body(system_prompt: &str, transcript: &str) -> serde_json::Value {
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

pub async fn post_process_transcript(
    client: &reqwest::Client,
    api_key: &str,
    transcript: &str,
    prompt: &str,
) -> Result<String, String> {
    let system_prompt = if prompt.trim().is_empty() {
        DEFAULT_POST_PROCESS_PROMPT
    } else {
        prompt
    };

    let response = client
        .post("https://openrouter.ai/api/v1/chat/completions")
        .bearer_auth(api_key.trim())
        .timeout(API_REQUEST_TIMEOUT)
        .json(&post_process_request_body(system_prompt, transcript))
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

/// Transcribes a saved recording with OpenAI. `prompt` holds vocabulary hints; empty means none.
pub async fn transcribe(audio_path: &Path, api_key: &str, prompt: &str) -> Result<String, String> {
    let client = api_client()?;

    // Read the audio file
    let audio_data = tokio::fs::read(audio_path)
        .await
        .map_err(|e| format!("Failed to read audio file: {e}"))?;

    let file_name = audio_path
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
        .text("model", FILE_TRANSCRIPTION_MODEL)
        .text("languages[]", TRANSCRIPTION_LANGUAGE)
        .part("file", part);

    // Add prompt for technical term recognition (e.g., code terms, proper nouns)
    if !prompt.is_empty() {
        form = form.text("prompt", prompt.to_string());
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

/// Applies the optional OpenRouter cleanup pass; `api_key` is the OpenRouter key and an
/// empty `prompt` means the default instructions.
pub async fn finalize_transcript(
    transcript: String,
    api_key: &str,
    post_process_enabled: bool,
    prompt: &str,
) -> TranscriptionResult {
    let raw = |error: Option<String>| TranscriptionResult {
        transcript: transcript.clone(),
        post_process_applied: false,
        post_process_error: error,
    };
    if !post_process_enabled {
        return raw(None);
    }
    if api_key.trim().is_empty() {
        return raw(Some("Cleanup needs an OpenRouter API key".into()));
    }

    let cleaned = match api_client() {
        Ok(client) => post_process_transcript(client, api_key, &transcript, prompt).await,
        Err(error) => Err(error),
    };
    match cleaned {
        Ok(cleaned) => TranscriptionResult {
            transcript: cleaned,
            post_process_applied: true,
            post_process_error: None,
        },
        Err(error) => raw(Some(error)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
}
