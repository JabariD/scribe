// The Rust dictation session (src-tauri/src/dictation.rs) owns the recording lifecycle.
// These types mirror its `Command` and `Event`; the UI only sends commands and renders events.

export type Status = 'idle' | 'starting' | 'recording' | 'paused' | 'processing' | 'success' | 'error'
export type DictationCommand = 'toggle' | 'stop' | 'cancel' | 'pause' | 'dismiss'
export type DictationEvent =
  | { phase: 'idle' | 'starting' | 'recording' | 'paused' | 'processing' }
  | { phase: 'success'; transcript: string; model: string; post_process_applied: boolean; copy_error: string | null }
  | { phase: 'error'; message: string; stage: 'setup' | 'start' | 'finish' }
export type AppLogLevel = 'info' | 'success' | 'error'

export function isRecordingStatus(status: Status) {
  return status === 'recording' || status === 'paused'
}
