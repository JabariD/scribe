use parking_lot::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, SyncSender};

pub struct LiveAudioStream {
    pub initial_samples: Vec<f32>,
    pub receiver: Receiver<Vec<f32>>,
}

/// Core recording state machine - manages recording, pause, and audio data
pub struct RecordingState {
    pub is_recording: AtomicBool,
    pub is_paused: AtomicBool,
    /// Bumped on every start so a capture thread or stream left over from an earlier
    /// session can tell it is stale and stop, even if a new session started right away.
    session: AtomicU64,
    pub audio_level: Mutex<f32>,
    pub samples: Mutex<Vec<f32>>,
    pub sample_rate: Mutex<u32>,
    live_audio_sender: Mutex<Option<SyncSender<Vec<f32>>>>,
    live_audio_dropped_samples: AtomicU64,
}

impl Default for RecordingState {
    fn default() -> Self {
        Self {
            is_recording: AtomicBool::new(false),
            is_paused: AtomicBool::new(false),
            session: AtomicU64::new(0),
            audio_level: Mutex::new(0.0),
            samples: Mutex::new(Vec::new()),
            sample_rate: Mutex::new(44100),
            live_audio_sender: Mutex::new(None),
            live_audio_dropped_samples: AtomicU64::new(0),
        }
    }
}

impl RecordingState {
    /// Start recording - clears previous samples and resets pause state.
    /// Returns the new session id, or None if a recording is already active. The check and
    /// the claim are one atomic step, so two overlapping starts cannot both succeed.
    pub fn start(&self) -> Option<u64> {
        if self
            .is_recording
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .is_err()
        {
            return None;
        }
        let session = self.session.fetch_add(1, Ordering::SeqCst) + 1;
        self.samples.lock().clear();
        self.live_audio_sender.lock().take();
        self.live_audio_dropped_samples.store(0, Ordering::SeqCst);
        self.is_paused.store(false, Ordering::SeqCst);
        Some(session)
    }

    /// Stop recording - returns samples if any were captured
    pub fn stop(&self) -> Vec<f32> {
        self.is_recording.store(false, Ordering::SeqCst);
        self.is_paused.store(false, Ordering::SeqCst);
        *self.audio_level.lock() = 0.0;
        self.live_audio_sender.lock().take();
        self.samples.lock().clone()
    }

    /// Cancel recording - discards all samples
    pub fn cancel(&self) {
        self.is_recording.store(false, Ordering::SeqCst);
        self.is_paused.store(false, Ordering::SeqCst);
        *self.audio_level.lock() = 0.0;
        self.samples.lock().clear();
        self.live_audio_sender.lock().take();
    }

    /// Cancel only if `session` is still the active recording, so a late failure from an
    /// earlier session's capture thread cannot discard a newer recording.
    pub fn cancel_session(&self, session: u64) {
        if self.is_session_active(session) {
            self.cancel();
        }
    }

    /// Send captured audio to a bounded realtime consumer without blocking the microphone callback.
    pub fn start_live_audio(&self) -> LiveAudioStream {
        // Lock samples before installing the sender. The audio callback uses the same
        // lock order, so every sample is either in this snapshot or sent afterward.
        let samples = self.samples.lock();
        let (sender, receiver) = mpsc::sync_channel(64);
        *self.live_audio_sender.lock() = Some(sender);
        let initial_samples = samples.clone();
        drop(samples);

        LiveAudioStream {
            initial_samples,
            receiver,
        }
    }

    pub fn stop_live_audio(&self) {
        self.live_audio_sender.lock().take();
    }

    pub fn live_audio_dropped_samples(&self) -> u64 {
        self.live_audio_dropped_samples.load(Ordering::SeqCst)
    }

    /// Toggle pause state - returns new paused state
    pub fn toggle_pause(&self) -> bool {
        let was_paused = self.is_paused.load(Ordering::SeqCst);
        let now_paused = !was_paused;
        self.is_paused.store(now_paused, Ordering::SeqCst);
        if now_paused {
            *self.audio_level.lock() = 0.0;
        }
        now_paused
    }

    /// Check if currently recording (not stopped)
    pub fn is_active(&self) -> bool {
        self.is_recording.load(Ordering::SeqCst)
    }

    /// Check if the given session is still the active recording
    pub fn is_session_active(&self, session: u64) -> bool {
        self.is_active() && self.session.load(Ordering::SeqCst) == session
    }

    /// Check if paused
    #[cfg(test)]
    pub fn is_paused(&self) -> bool {
        self.is_paused.load(Ordering::SeqCst)
    }

    /// Should capture audio? (recording and not paused)
    pub fn should_capture(&self) -> bool {
        self.is_recording.load(Ordering::SeqCst) && !self.is_paused.load(Ordering::SeqCst)
    }

    /// Add samples and update audio level
    pub fn push_samples(&self, data: &[f32]) {
        if !self.should_capture() {
            return;
        }

        // Calculate RMS audio level
        let sum: f32 = data.iter().map(|s| s * s).sum();
        let rms = (sum / data.len() as f32).sqrt();
        *self.audio_level.lock() = rms.min(1.0);

        self.samples.lock().extend_from_slice(data);

        if let Some(sender) = self.live_audio_sender.lock().as_ref() {
            // Dropping a chunk is safer than blocking the real-time audio callback.
            if sender.try_send(data.to_vec()).is_err() {
                self.live_audio_dropped_samples
                    .fetch_add(data.len() as u64, Ordering::SeqCst);
            }
        }
    }

    /// Get current audio level
    pub fn get_audio_level(&self) -> f32 {
        *self.audio_level.lock()
    }

    /// Check if recorded audio has meaningful content (not silent)
    pub fn has_audio_content(&self) -> bool {
        let samples = self.samples.lock();
        if samples.is_empty() {
            return false;
        }
        let sum: f32 = samples.iter().map(|s| s * s).sum();
        let rms = (sum / samples.len() as f32).sqrt();
        rms >= 0.001
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_initial_state() {
        let state = RecordingState::default();
        assert!(!state.is_active());
        assert!(!state.is_paused());
        assert!(state.samples.lock().is_empty());
    }

    #[test]
    fn test_start_recording() {
        let state = RecordingState::default();
        state.start();

        assert!(state.is_active());
        assert!(!state.is_paused());
        assert!(state.should_capture());
    }

    #[test]
    fn test_start_while_active_is_rejected() {
        let state = RecordingState::default();
        let first = state.start();
        assert!(first.is_some());
        assert!(state.start().is_none());
        assert!(state.is_session_active(first.unwrap()));
    }

    #[test]
    fn test_restart_invalidates_previous_session() {
        let state = RecordingState::default();
        let first = state.start().unwrap();
        state.stop();
        let second = state.start().unwrap();

        assert!(!state.is_session_active(first));
        assert!(state.is_session_active(second));
    }

    #[test]
    fn test_start_clears_previous_samples() {
        let state = RecordingState::default();
        state.samples.lock().extend_from_slice(&[0.1, 0.2, 0.3]);

        state.start();

        assert!(state.samples.lock().is_empty());
    }

    #[test]
    fn test_stop_recording() {
        let state = RecordingState::default();
        state.start();
        state.push_samples(&[0.5, 0.5, 0.5]);

        let samples = state.stop();

        assert!(!state.is_active());
        assert_eq!(samples.len(), 3);
        assert_eq!(state.get_audio_level(), 0.0);
    }

    #[test]
    fn test_cancel_discards_samples() {
        let state = RecordingState::default();
        state.start();
        state.push_samples(&[0.5, 0.5, 0.5]);

        state.cancel();

        assert!(!state.is_active());
        assert!(state.samples.lock().is_empty());
    }

    #[test]
    fn test_pause_stops_capture() {
        let state = RecordingState::default();
        state.start();

        let is_paused = state.toggle_pause();

        assert!(is_paused);
        assert!(state.is_active()); // still "recording" session
        assert!(state.is_paused());
        assert!(!state.should_capture()); // but not capturing
    }

    #[test]
    fn test_resume_from_pause() {
        let state = RecordingState::default();
        state.start();
        state.toggle_pause(); // pause

        let is_paused = state.toggle_pause(); // resume

        assert!(!is_paused);
        assert!(state.should_capture());
    }

    #[test]
    fn test_samples_not_captured_when_paused() {
        let state = RecordingState::default();
        state.start();
        state.push_samples(&[0.1, 0.2]);

        state.toggle_pause();
        state.push_samples(&[0.3, 0.4]); // should be ignored

        state.toggle_pause();
        state.push_samples(&[0.5, 0.6]);

        let samples = state.samples.lock();
        assert_eq!(samples.len(), 4); // only pre-pause and post-resume
    }

    #[test]
    fn test_has_audio_content_detects_silence() {
        let state = RecordingState::default();
        state.start();

        // Silent audio
        state
            .samples
            .lock()
            .extend_from_slice(&[0.0001, -0.0001, 0.0]);
        assert!(!state.has_audio_content());

        // Reset and add real audio
        state.samples.lock().clear();
        state.samples.lock().extend_from_slice(&[0.5, -0.3, 0.4]);
        assert!(state.has_audio_content());
    }

    #[test]
    fn test_stop_also_clears_pause() {
        let state = RecordingState::default();
        state.start();
        state.toggle_pause();

        state.stop();

        assert!(!state.is_paused());
    }

    #[test]
    fn live_audio_includes_samples_captured_before_attachment() {
        let state = RecordingState::default();
        state.start();
        state.push_samples(&[0.1, 0.2, 0.3]);

        let live_audio = state.start_live_audio();

        assert_eq!(live_audio.initial_samples, vec![0.1, 0.2, 0.3]);
        assert_eq!(state.live_audio_dropped_samples(), 0);
    }

    #[test]
    fn live_audio_overflow_is_reported_for_batch_fallback() {
        let state = RecordingState::default();
        state.start();
        let _live_audio = state.start_live_audio();

        for _ in 0..65 {
            state.push_samples(&[0.25]);
        }

        assert_eq!(state.live_audio_dropped_samples(), 1);
    }
}
