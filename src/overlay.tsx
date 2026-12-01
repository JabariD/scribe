import { useEffect, useRef, type MutableRefObject } from 'react'
import { isRecordingStatus, type DictationCommand, type Status } from './dictation'

// The floating recording pill: live waveform, pause/cancel/stop controls, and the result.

type OverlayState = Exclude<Status, 'idle'>

const WAVEFORM_BAR_COUNT = 23
const WAVEFORM_MAX_HEIGHT = 24
const WAVEFORM_MIN_HEIGHT = 3

function normalizeAudioLevel(level: number) {
  return Math.min(1, Math.pow(Math.max(level, 0) * 24, 0.6))
}

/**
 * Voice-reactive bars drawn at display rate with direct DOM writes, so the overlay stays
 * smooth without re-rendering React. Level rises fast and falls slowly, like a VU meter.
 */
function Waveform({ levelRef, state }: { levelRef: MutableRefObject<number>, state: OverlayState }) {
  const barsRef = useRef<(HTMLSpanElement | null)[]>([])
  const stateRef = useRef(state)
  stateRef.current = state

  useEffect(() => {
    const reduceMotion = window.matchMedia('(prefers-reduced-motion: reduce)').matches
    const heights = new Array(WAVEFORM_BAR_COUNT).fill(WAVEFORM_MIN_HEIGHT)
    const startedAt = performance.now()
    let smoothedLevel = 0
    let frame = 0

    const draw = (now: number) => {
      const seconds = (now - startedAt) / 1000
      const current = stateRef.current
      const target = current === 'recording' ? normalizeAudioLevel(levelRef.current) : 0
      smoothedLevel += (target - smoothedLevel) * (target > smoothedLevel ? 0.5 : 0.1)

      barsRef.current.forEach((bar, index) => {
        if (!bar) return
        const position = index / (WAVEFORM_BAR_COUNT - 1)
        const offset = position * 2 - 1
        let goal = WAVEFORM_MIN_HEIGHT
        if (current === 'recording') {
          const envelope = Math.exp(-offset * offset * 2.4)
          const shimmer = reduceMotion ? 1 : 0.62 + 0.38 * Math.abs(Math.sin(seconds * 7.5 + index * 1.7) * Math.sin(seconds * 2.3 + index * 0.45))
          goal += (WAVEFORM_MAX_HEIGHT - WAVEFORM_MIN_HEIGHT) * smoothedLevel * envelope * shimmer
        } else if (current === 'processing' && !reduceMotion) {
          // A soft highlight sweeps across while the transcript is prepared.
          const sweep = ((seconds * 0.9) % 1.6) - 0.3
          const distance = position - sweep
          goal += 7 * Math.exp(-(distance * distance) / 0.012)
        }
        heights[index] += (goal - heights[index]) * 0.3
        bar.style.height = `${heights[index].toFixed(1)}px`
      })
      frame = window.requestAnimationFrame(draw)
    }

    frame = window.requestAnimationFrame(draw)
    return () => window.cancelAnimationFrame(frame)
  }, [levelRef])

  return (
    <div className={`pill-waveform ${state}`} aria-hidden="true">
      {Array.from({ length: WAVEFORM_BAR_COUNT }, (_, index) => (
        <span key={index} ref={(bar) => { barsRef.current[index] = bar }} className="pill-bar" />
      ))}
    </div>
  )
}

function PauseIcon() {
  return <svg viewBox="0 0 16 16" aria-hidden="true"><rect x="4" y="3" width="2.6" height="10" rx="1" /><rect x="9.4" y="3" width="2.6" height="10" rx="1" /></svg>
}

function PlayIcon() {
  return <svg viewBox="0 0 16 16" aria-hidden="true"><path d="M5 3.3v9.4a.8.8 0 0 0 1.2.7l7.4-4.7a.8.8 0 0 0 0-1.4L6.2 2.6A.8.8 0 0 0 5 3.3Z" /></svg>
}

function CloseIcon() {
  return <svg viewBox="0 0 16 16" aria-hidden="true"><path d="M4.5 4.5l7 7m0-7l-7 7" fill="none" stroke="currentColor" strokeWidth="1.8" strokeLinecap="round" /></svg>
}

function StopIcon() {
  return <svg viewBox="0 0 16 16" aria-hidden="true"><rect x="3.5" y="3.5" width="9" height="9" rx="2.2" /></svg>
}

function CheckIcon() {
  return <svg viewBox="0 0 16 16" aria-hidden="true"><path className="check-path" d="M3.5 8.4l3 3 6-6.6" fill="none" stroke="currentColor" strokeWidth="2" strokeLinecap="round" strokeLinejoin="round" /></svg>
}

type OverlayPillProps = {
  status: Status
  error: string
  leaving: boolean
  levelRef: MutableRefObject<number>
  onCommand: (command: DictationCommand) => void
}

export function OverlayPill({ status, error, leaving, levelRef, onCommand }: OverlayPillProps) {
  // Idle only shows here in the moment before the first phase event arrives.
  const overlayState: OverlayState = status === 'idle' ? 'starting' : status

  return (
    <div className={`app overlay ${leaving ? 'leaving' : ''}`}>
      <div className={`pill ${overlayState}`} data-tauri-drag-region>
        <span className={`pill-dot ${overlayState}`} aria-hidden="true" />

        {overlayState === 'error' ? (
          <span className="pill-message error" title={error} role="alert">{error || 'Something went wrong'}</span>
        ) : (
          <Waveform levelRef={levelRef} state={overlayState} />
        )}

        <div className="pill-trailing" key={isRecordingStatus(status) ? 'controls' : overlayState}>
          {(overlayState === 'starting' || isRecordingStatus(status)) && (
            <>
              <button
                type="button"
                className="pill-button"
                onClick={() => onCommand('pause')}
                disabled={overlayState === 'starting'}
                title={status === 'paused' ? 'Resume' : 'Pause'}
                aria-label={status === 'paused' ? 'Resume recording' : 'Pause recording'}
              >
                {status === 'paused' ? <PlayIcon /> : <PauseIcon />}
              </button>
              <button
                type="button"
                className="pill-button"
                onClick={() => onCommand('cancel')}
                disabled={overlayState === 'starting'}
                title="Cancel (Esc)"
                aria-label="Cancel recording"
              >
                <CloseIcon />
              </button>
              <button
                type="button"
                className="pill-button stop"
                onClick={() => onCommand('stop')}
                disabled={overlayState === 'starting'}
                title="Stop (⌘⇧Space)"
                aria-label="Stop recording"
              >
                <StopIcon />
              </button>
            </>
          )}

          {overlayState === 'processing' && <span className="pill-label">Transcribing</span>}

          {overlayState === 'success' && (
            <span className="pill-label success"><CheckIcon />Copied</span>
          )}
        </div>
      </div>
    </div>
  )
}
