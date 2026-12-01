import { useCallback, useEffect, useState } from 'react'
import { invoke } from '@tauri-apps/api/tauri'
import { writeText } from '@tauri-apps/api/clipboard'
import type { AppLogLevel } from './dictation'

// Transcript history lives in the webview's localStorage. Its day-based retention also
// prunes the saved WAVs, so text and audio expire together.

export type TranscriptHistoryEntry = {
  id: string
  createdAt: string
  transcript: string
  model: string
  postProcessApplied: boolean
}

type RecordingPruneResult = {
  deleted_count: number
  freed_bytes: number
  failed_count: number
}

type HistoryReporters = {
  log: (message: string, level?: AppLogLevel) => void
  /** Shows the message to the user as well as logging it. */
  reportError: (message: string) => void
}

const HISTORY_STORAGE_KEY = 'scribe.transcriptHistory'
const HISTORY_RETENTION_STORAGE_KEY = 'scribe.historyRetentionDays'
const DEFAULT_HISTORY_RETENTION_DAYS = 30
const MAX_HISTORY_ENTRIES = 200

function pruneHistory(entries: TranscriptHistoryEntry[], retentionDays: number) {
  const sortedEntries = [...entries].sort((a, b) => Date.parse(b.createdAt) - Date.parse(a.createdAt))

  if (retentionDays <= 0) {
    return sortedEntries.slice(0, MAX_HISTORY_ENTRIES)
  }

  const oldestAllowed = Date.now() - retentionDays * 24 * 60 * 60 * 1000
  return sortedEntries
    .filter((entry) => Date.parse(entry.createdAt) >= oldestAllowed)
    .slice(0, MAX_HISTORY_ENTRIES)
}

function formatHistoryTimestamp(createdAt: string) {
  return new Date(createdAt).toLocaleString([], {
    month: 'short',
    day: 'numeric',
    hour: '2-digit',
    minute: '2-digit',
  })
}

function normalizeRetentionDays(value: number) {
  if (!Number.isFinite(value)) return DEFAULT_HISTORY_RETENTION_DAYS
  return Math.max(0, Math.min(3650, Math.round(value)))
}

export function useTranscriptHistory({ log, reportError }: HistoryReporters) {
  const [entries, setEntries] = useState<TranscriptHistoryEntry[]>([])
  const [retentionDays, setRetentionDaysState] = useState(DEFAULT_HISTORY_RETENTION_DAYS)

  const pruneStoredRecordings = useCallback(async (days: number) => {
    try {
      const result = await invoke<RecordingPruneResult>('prune_recordings', { retentionDays: days })
      if (result.deleted_count > 0) {
        const freedMegabytes = (result.freed_bytes / 1_000_000).toFixed(1)
        log(`Deleted ${result.deleted_count} expired recordings (${freedMegabytes} MB)`, 'success')
      }
      if (result.failed_count > 0) {
        log(`Could not delete ${result.failed_count} expired recordings`, 'error')
      }
    } catch (pruneError) {
      log(`Failed to apply recording retention: ${pruneError}`, 'error')
    }
  }, [log])

  const save = useCallback((nextEntries: TranscriptHistoryEntry[]) => {
    try {
      window.localStorage.setItem(HISTORY_STORAGE_KEY, JSON.stringify(nextEntries))
    } catch (storageError) {
      reportError(`Failed to save transcript history: ${storageError}`)
    }
  }, [reportError])

  useEffect(() => {
    const reportLoadError = (label: string, loadError: unknown) => {
      reportError(`Failed to load ${label}: ${loadError}`)
    }

    let savedRetentionDays = DEFAULT_HISTORY_RETENTION_DAYS
    let savedHistory: string | null = null
    let canApplySavedRetention = true
    try {
      const savedRetention = window.localStorage.getItem(HISTORY_RETENTION_STORAGE_KEY)
      const parsedRetention = Number(savedRetention ?? DEFAULT_HISTORY_RETENTION_DAYS)
      if (!Number.isFinite(parsedRetention)) {
        canApplySavedRetention = false
        reportLoadError('history retention', 'saved value is invalid')
      } else {
        savedRetentionDays = normalizeRetentionDays(parsedRetention)
      }
      savedHistory = window.localStorage.getItem(HISTORY_STORAGE_KEY)
    } catch (storageError) {
      canApplySavedRetention = false
      reportLoadError('local history', storageError)
    }
    setRetentionDaysState(savedRetentionDays)
    if (canApplySavedRetention) pruneStoredRecordings(savedRetentionDays)

    if (savedHistory) {
      try {
        const parsedHistory = JSON.parse(savedHistory) as TranscriptHistoryEntry[]
        const nextEntries = pruneHistory(parsedHistory, savedRetentionDays)
        setEntries(nextEntries)
        save(nextEntries)
      } catch (historyError) {
        reportLoadError('transcript history', historyError)
        setEntries([])
        save([])
      }
    }
  }, [pruneStoredRecordings, reportError, save])

  /** Records a finished transcript and expires old text and audio. */
  const add = useCallback((transcript: string, model: string, postProcessApplied: boolean) => {
    const trimmedTranscript = transcript.trim()
    if (trimmedTranscript) {
      const entry: TranscriptHistoryEntry = {
        id: `${Date.now()}-${Math.random().toString(36).slice(2)}`,
        createdAt: new Date().toISOString(),
        transcript: trimmedTranscript,
        model,
        postProcessApplied,
      }
      setEntries((currentEntries) => {
        const nextEntries = pruneHistory([entry, ...currentEntries], retentionDays)
        save(nextEntries)
        return nextEntries
      })
    }
    pruneStoredRecordings(retentionDays)
  }, [pruneStoredRecordings, retentionDays, save])

  const setRetentionDays = useCallback((value: number) => {
    const nextRetentionDays = normalizeRetentionDays(value)
    setRetentionDaysState(nextRetentionDays)
    try {
      window.localStorage.setItem(HISTORY_RETENTION_STORAGE_KEY, String(nextRetentionDays))
    } catch (storageError) {
      reportError(`Failed to save history retention: ${storageError}`)
    }

    setEntries((currentEntries) => {
      const nextEntries = pruneHistory(currentEntries, nextRetentionDays)
      save(nextEntries)
      return nextEntries
    })

    pruneStoredRecordings(nextRetentionDays)
  }, [pruneStoredRecordings, reportError, save])

  const clear = useCallback(() => {
    setEntries([])
    save([])
    log('Transcript history cleared')
  }, [log, save])

  const copy = useCallback(async (entry: TranscriptHistoryEntry) => {
    await writeText(entry.transcript)
    log('History transcript copied to clipboard', 'success')
  }, [log])

  return { entries, retentionDays, add, setRetentionDays, clear, copy }
}

export type TranscriptHistory = ReturnType<typeof useTranscriptHistory>

export function HistoryTab({ history }: { history: TranscriptHistory }) {
  return (
    <div className="panel-stack">
      <section className="panel-block" aria-labelledby="history-heading">
        <div className="panel-block-head">
          <h2 id="history-heading">History</h2>
          <button type="button" className="text-button" onClick={history.clear} disabled={history.entries.length === 0}>
            Clear text history
          </button>
        </div>
        <p className="body-hint">Previous transcriptions and source audio are stored locally on this Mac.</p>

        <label className="field-label" htmlFor="history-retention-days">Expire text and audio after (days)</label>
        <div className="inline-field">
          <input
            id="history-retention-days"
            type="number"
            min="0"
            max="3650"
            className="field-input number"
            value={history.retentionDays}
            onChange={(event) => history.setRetentionDays(Number(event.target.value))}
          />
          <span className="body-hint">0 = never expire</span>
        </div>

        {history.entries.length === 0 ? (
          <p className="empty-state">No saved transcriptions yet.</p>
        ) : (
          <ol className="entry-list">
            {history.entries.map((entry) => (
              <li key={entry.id} className="entry-row">
                <div className="entry-meta">
                  <time>{formatHistoryTimestamp(entry.createdAt)}</time>
                  <span>{entry.model}</span>
                  {entry.postProcessApplied && <span>cleaned</span>}
                </div>
                <p>{entry.transcript}</p>
                <button type="button" className="text-button" onClick={() => history.copy(entry)}>
                  Copy
                </button>
              </li>
            ))}
          </ol>
        )}
      </section>
    </div>
  )
}
