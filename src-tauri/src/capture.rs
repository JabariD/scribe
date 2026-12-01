//! Microphone capture: opens the default input device on its own thread and feeds
//! mono samples into `RecordingState` until the session ends or hits the time limit.

use crate::audio;
use crate::cloud::MAX_TRANSCRIPTION_FILE_BYTES;
use crate::recording::RecordingState;
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use std::sync::{mpsc, Arc};
use std::time::{Duration, Instant};

pub const WAV_BYTES_PER_SAMPLE: u64 = 2;
pub const MAX_RECORDING_DURATION: Duration = Duration::from_secs(
    MAX_TRANSCRIPTION_FILE_BYTES / (audio::TARGET_SAMPLE_RATE as u64 * WAV_BYTES_PER_SAMPLE),
);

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

/// Opens the microphone for `session` and returns once audio is flowing. The capture
/// thread runs until the session ends; if it reaches the time limit first it stops the
/// session and calls `on_time_limit`.
pub fn open_microphone(
    state: &Arc<RecordingState>,
    session: u64,
    on_time_limit: impl FnOnce() + Send + 'static,
) -> Result<(), String> {
    let state_clone = Arc::clone(state);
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
                on_time_limit();
                break;
            }

            std::thread::sleep(Duration::from_millis(10));
        }

        drop(stream);
    });

    match ready_rx.recv_timeout(Duration::from_secs(2)) {
        Ok(result) => result,
        Err(_) => {
            state.cancel_session(session);
            Err("Timed out while starting microphone input".into())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recording_duration_stays_below_the_upload_limit() {
        assert_eq!(MAX_RECORDING_DURATION, Duration::from_secs(750));
        let bytes = MAX_RECORDING_DURATION.as_secs()
            * u64::from(audio::TARGET_SAMPLE_RATE)
            * WAV_BYTES_PER_SAMPLE;
        assert!(bytes < 25_000_000);
    }
}
