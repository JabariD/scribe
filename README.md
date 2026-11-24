# Scribe 🎙️

Lightweight voice-to-text transcription for **macOS only**. Press a hotkey, speak, get text in your clipboard.

## Why

I wanted something simple: hotkey → speak → clipboard. No subscriptions, no account, no bloat. Just my own API key.

## Features

- **Global Hotkey**: `Cmd+Shift+Space` to start/stop recording
- **Pause & Cancel**: Pause mid-recording or cancel with `Escape`
- **OpenAI, OpenRouter, or on-device transcription**: Use a cloud speech-to-text model, or run NVIDIA Parakeet locally (private, offline, no API key, ~1 s after you stop)
- **Menubar App**: Lives in your system tray
- **Auto-clipboard**: Transcriptions copied automatically
- **Optional realtime mode**: Process speech while recording to reduce the wait after stopping
- **Optional cleanup pass**: Remove filler words and fix punctuation, spelling, and grammar before copying
- **Local history**: Previous transcripts and source recordings use the same configurable expiration

## Install

### Option 1: Download (easiest)
1. Download from [Releases](https://github.com/JabariD/scribe/releases):
   - `Scribe_X.X.X_aarch64.dmg` (recommended) or
   - `Scribe_X.X.X_aarch64.zip`
2. Open DMG and drag to Applications, or unzip and drag `Scribe.app` to `/Applications`
3. First launch: Right-click → Open (macOS blocks unsigned apps)

### Option 2: Build from source
```bash
git clone https://github.com/JabariD/scribe.git
cd scribe
npm install
npm run tauri build
cp -r src-tauri/target/release/bundle/macos/Scribe.app /Applications/
```

Requires: Node.js 18+, Rust, Xcode CLI tools

Local transcription uses a patched copy of `transcribe-rs` 0.3.11 in
`src-tauri/vendor/transcribe-rs` to fix repeated syllables caused by ignored
Parakeet TDT duration predictions. Run `cargo test --workspace --lib --bins`
from `src-tauri` to check both the app and decoder. Patch provenance and removal
criteria are in the vendored library's README.

## First Run

1. Click the Scribe icon in your menubar (or run in dev mode)
2. In **Settings → Transcription**, choose OpenAI and enter its API key, choose OpenRouter and enter its key plus a speech-to-text model, or choose **On this Mac** and download the local model (~670 MB). Cloud keys are stored separately in macOS Keychain.
3. Press `Cmd+Shift+Space` to start recording
4. Speak, then press the hotkey again (or click Stop)
5. Text is automatically copied to your clipboard!

## Usage

OpenRouter sends your recording after you stop to its dedicated [speech-to-text API](https://openrouter.ai/docs/guides/overview/multimodal/stt). The model picker loads its current transcription catalog when you open OpenRouter settings, refreshes every five minutes while that panel is selected, and includes a manual refresh. A failed refresh keeps the previous list and your saved selection. OpenRouter does not use Scribe's realtime mode or vocabulary hints. Optional transcript cleanup also runs on OpenRouter (`openai/gpt-6-luna`), so it uses your OpenRouter key whichever transcription provider you choose.

The microphone overlay opens near the top center of your primary macOS display, including on first launch with multiple displays attached.

| Action | Trigger |
|--------|---------|
| Toggle recording | `Cmd+Shift+Space` |
| Cancel recording | `Escape` |
| Pause/resume | Click ⏸️ button |
| Show/hide window | Click tray icon |

## File Locations

- **Audio recordings**: `~/Library/VoiceTranscripts/` (timestamped Scribe recordings follow the History retention setting)
- **API key**: macOS Keychain
- **Config**: `~/Library/Application Support/scribe/config.json`
- **Local model**: `~/Library/Application Support/scribe/models/`
- **Transcript history**: Stored locally in the app webview storage and expired alongside source audio

## Tech Stack

- **Tauri** (Rust) - Native app shell
- **React** + TypeScript - UI
- **cpal** - Audio capture
- **OpenAI transcription models** (`gpt-transcribe` for saved recordings, `gpt-live-transcribe` while recording) - Speech-to-text
- **NVIDIA Parakeet TDT 0.6B v3** (int8, via [transcribe-rs](https://github.com/cjpais/transcribe-rs) and ONNX Runtime) - Optional on-device speech-to-text, English
- **GPT-6 Luna via OpenRouter** (`openai/gpt-6-luna`) - Optional transcript cleanup

## Permissions Required

On first run, macOS will ask for:
- **Microphone access** - Required for recording

## Cost

Local transcription is free. OpenAI transcription cost depends on the selected OpenAI transcription workflow. See OpenAI's current transcription pricing before estimating usage.

## Roadmap

- [ ] Local transcription with whisper.cpp (offline mode)
- [ ] Auto-stop on silence (VAD)
- [ ] Context-aware corrections
- [x] History view
- [ ] Custom hotkey configuration
