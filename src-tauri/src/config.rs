//! User settings: `config.json` for preferences, macOS Keychain for API keys.

use crate::cloud::DEFAULT_POST_PROCESS_PROMPT;
use security_framework::os::macos::keychain::SecKeychain;
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Mutex as StdMutex;

#[derive(Debug, Serialize, Deserialize, Default)]
pub struct Config {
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
pub enum TranscriptionProvider {
    #[default]
    Openai,
    Openrouter,
    Local,
}

/// Everything the UI needs at launch, read from disk and Keychain once.
#[derive(Serialize)]
pub struct Settings {
    pub api_key: String,
    pub openrouter_api_key: String,
    pub openrouter_model: String,
    pub show_recording_overlay: bool,
    pub realtime_transcription_enabled: bool,
    pub prompt: String,
    pub post_process_enabled: bool,
    pub post_process_prompt: String,
    pub transcription_provider: TranscriptionProvider,
}

const KEYCHAIN_SERVICE: &str = "com.scribe.app";
const KEYCHAIN_ACCOUNT_OPENAI_API_KEY: &str = "openai-api-key";
pub const KEYCHAIN_ACCOUNT_OPENROUTER_API_KEY: &str = "openrouter-api-key";
static CONFIG_IO_LOCK: StdMutex<()> = StdMutex::new(());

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

pub fn load_config() -> Result<Config, String> {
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

pub fn update_config(update: impl FnOnce(&mut Config)) -> Result<(), String> {
    let _guard = CONFIG_IO_LOCK
        .lock()
        .map_err(|_| "Config lock was poisoned".to_string())?;
    let path = get_config_path()?;
    let mut config = load_config_from(&path)?;
    update(&mut config);
    save_config_to(&path, &config)
}

fn get_api_key_from_keychain() -> Option<String> {
    get_keychain_key(KEYCHAIN_ACCOUNT_OPENAI_API_KEY)
}

pub fn get_keychain_key(account: &str) -> Option<String> {
    let keychain = SecKeychain::default().ok()?;
    let (password, _) = keychain
        .find_generic_password(KEYCHAIN_SERVICE, account)
        .ok()?;
    String::from_utf8(password.as_ref().to_vec()).ok()
}

pub fn set_api_key_in_keychain(api_key: &str) -> Result<(), String> {
    set_keychain_key(KEYCHAIN_ACCOUNT_OPENAI_API_KEY, api_key)
}

pub fn set_keychain_key(account: &str, api_key: &str) -> Result<(), String> {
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

pub fn load_api_key() -> Result<String, String> {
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
pub fn get_settings() -> Result<Settings, String> {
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

/// A partial settings change from the UI. Only the fields present are written; unknown
/// fields are rejected so a misspelled key fails loudly instead of being dropped.
#[derive(Debug, Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct SettingsPatch {
    api_key: Option<String>,
    openrouter_api_key: Option<String>,
    openrouter_model: Option<String>,
    show_recording_overlay: Option<bool>,
    realtime_transcription_enabled: Option<bool>,
    prompt: Option<String>,
    post_process_enabled: Option<bool>,
    post_process_prompt: Option<String>,
    transcription_provider: Option<TranscriptionProvider>,
}

impl SettingsPatch {
    /// Copies the preference fields onto `config`. API keys are not stored here; setting the
    /// OpenAI key only clears the legacy plaintext copy, since the key now lives in Keychain.
    fn apply_to(self, config: &mut Config) {
        if self.api_key.is_some() {
            config.api_key = None;
        }
        if let Some(model) = self.openrouter_model {
            config.openrouter_model = Some(model);
        }
        if let Some(show) = self.show_recording_overlay {
            config.show_recording_overlay = Some(show);
        }
        if let Some(enabled) = self.realtime_transcription_enabled {
            config.realtime_transcription_enabled = Some(enabled);
        }
        if let Some(prompt) = self.prompt {
            config.prompt = Some(prompt);
        }
        if let Some(enabled) = self.post_process_enabled {
            config.post_process_enabled = Some(enabled);
        }
        if let Some(prompt) = self.post_process_prompt {
            config.post_process_prompt = Some(prompt);
        }
        if let Some(provider) = self.transcription_provider {
            config.transcription_provider = Some(provider);
        }
    }
}

#[tauri::command]
pub fn update_settings(patch: SettingsPatch) -> Result<(), String> {
    if let Some(api_key) = &patch.api_key {
        set_api_key_in_keychain(api_key)?;
    }
    if let Some(api_key) = &patch.openrouter_api_key {
        set_keychain_key(KEYCHAIN_ACCOUNT_OPENROUTER_API_KEY, api_key.trim())?;
    }
    update_config(|config| patch.apply_to(config))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::unique_temp_dir;
    use serde_json::json;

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
    fn config_save_is_atomic_and_round_trips() {
        let directory = unique_temp_dir();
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
        let directory = unique_temp_dir();
        fs::create_dir_all(&directory).expect("create config test directory");
        let path = directory.join("config.json");
        fs::write(&path, "not json").expect("write invalid config");

        let error = load_config_from(&path).expect_err("invalid config should fail");

        assert!(error.contains("Failed to parse config"));

        fs::remove_dir_all(&directory).expect("remove config test directory");
    }

    #[test]
    fn settings_patch_writes_only_the_fields_it_carries() {
        let mut config = Config {
            api_key: Some("legacy".into()),
            prompt: Some("keep me".into()),
            ..Config::default()
        };
        let patch: SettingsPatch = serde_json::from_value(json!({
            "api_key": "sk-new",
            "transcription_provider": "local",
            "post_process_enabled": true
        }))
        .unwrap();

        patch.apply_to(&mut config);

        assert_eq!(config.api_key, None);
        assert_eq!(config.prompt.as_deref(), Some("keep me"));
        assert_eq!(
            config.transcription_provider,
            Some(TranscriptionProvider::Local)
        );
        assert_eq!(config.post_process_enabled, Some(true));
        assert_eq!(config.show_recording_overlay, None);
    }

    #[test]
    fn settings_patch_rejects_unknown_fields() {
        let error = serde_json::from_value::<SettingsPatch>(json!({ "promt": "typo" }))
            .expect_err("misspelled field should be rejected");
        assert!(error.to_string().contains("promt"));
    }
}
