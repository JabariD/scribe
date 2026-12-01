//! Saved recordings in `~/Library/VoiceTranscripts/`: writing new WAVs and pruning old ones.

use crate::audio;
use serde::Serialize;
use std::fs;
use std::path::{Path, PathBuf};

#[derive(Serialize, Default)]
pub struct RecordingPruneResult {
    deleted_count: u64,
    freed_bytes: u64,
    failed_count: u64,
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

pub fn prune_recordings_in(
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
pub fn prune_recordings(retention_days: u32) -> Result<RecordingPruneResult, String> {
    if retention_days > 3_650 {
        return Err("Recording retention must be between 0 and 3650 days".to_string());
    }

    prune_recordings_in(
        &get_transcripts_dir()?,
        retention_days,
        chrono::Local::now().naive_local(),
    )
}

/// Resamples a finished recording to 16 kHz and saves it as a timestamped WAV.
pub fn save_recording(samples: &[f32], sample_rate: u32) -> Result<PathBuf, String> {
    let timestamp = chrono::Local::now().format("%Y%m%d_%H%M%S");
    let filepath = get_transcripts_dir()?.join(format!("{timestamp}.wav"));
    audio::write_wav_16k(
        &filepath,
        &audio::resample(samples, sample_rate, audio::TARGET_SAMPLE_RATE),
    )?;
    Ok(filepath)
}

/// A fresh, unique directory under the system temp dir for filesystem tests.
#[cfg(test)]
pub fn unique_temp_dir() -> PathBuf {
    use std::sync::atomic::{AtomicU64, Ordering};
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let unique = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("system clock should be after Unix epoch")
        .as_nanos();
    let sequence = NEXT.fetch_add(1, Ordering::Relaxed);
    std::env::temp_dir().join(format!(
        "scribe-test-{}-{unique}-{sequence}",
        std::process::id()
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs::File;

    #[test]
    fn recording_retention_deletes_only_expired_scribe_wavs() {
        let directory = unique_temp_dir();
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
        let directory = unique_temp_dir();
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
}
