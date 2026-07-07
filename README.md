# FlowLocal

A fully-local, offline push-to-talk dictation tool for macOS — hold RIGHT-⌘, speak, release, and your words appear at the cursor. No cloud. No accounts. Nothing leaves your machine.

## What it does

FlowLocal lives in your menu bar. Hold the RIGHT Command key, speak, then release. The app transcribes your voice locally using [whisper.cpp](https://github.com/ggerganov/whisper.cpp) with Apple Silicon Metal acceleration and types the result wherever your cursor sits.

**Hard constraints:**
- Fully offline — all STT runs on-device via whisper.cpp
- No telemetry, no network requests, no external services
- macOS 14 (Sonoma) or later, Apple Silicon primary

## Prerequisites

| Tool | Version | Install |
|------|---------|---------|
| Rust | stable (1.78+) | `curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs \| sh` |
| Node.js | 18+ | `brew install node` |
| Tauri CLI | v2 | installed via `package.json` devDependencies |
| Xcode Command Line Tools | any | `xcode-select --install` |

You also need a Whisper model file (GGUF format). Download one from [Hugging Face](https://huggingface.co/ggerganov/whisper.cpp/tree/main), for example `ggml-base.en.bin`, and note its path.

## Development run

```sh
git clone <repo>
cd FlowLocal
npm install
npm run tauri dev
```

On first launch, FlowLocal opens an onboarding window and prompts for the three required permissions (see below). After granting them, the app starts listening for the hotkey automatically — no restart needed.

Set your model path via the Settings window (tray menu → Settings).

## Permissions — what and why

FlowLocal requests exactly three macOS permissions:

| Permission | Why it's needed |
|-----------|----------------|
| **Microphone** | Captures your voice for local STT transcription |
| **Accessibility** | Synthesises the Cmd+V keystroke that pastes transcribed text at your cursor |
| **Input Monitoring** | Detects when you hold RIGHT-⌘ without intercepting any other keys |

All three are checked at startup. The onboarding window stays open (and auto-updates) until all are granted. The app runs in degraded mode if any are missing — it just cannot record or type.

## Phase 1 acceptance test (manual)

Run once all permissions are granted and a Whisper model is configured:

1. Open TextEdit, create a new plain-text document, click inside it.
2. Hold RIGHT-⌘. Menu bar icon changes to "recording" state (filled circle).
3. Say "hello world". Release RIGHT-⌘. Icon transitions to "processing" (ring+dot).
4. Within a few seconds "hello world" (or close variant) appears in TextEdit. Icon returns to idle (hollow circle).
5. Repeat in a browser address bar and a Slack message input.
6. Check logs (stdout / Console.app, filter "FlowLocal") for a line like:
   ```
   [pipeline] record_ms=2341 stt_ms=890 inject_ms=12 method=Paste
   ```

**Latency targets (Apple Silicon, ggml-base.en):**
- Record-to-paste: < 3 s for a 3-second utterance
- STT: < 1 s

See [BENCHMARKS.md](BENCHMARKS.md) for detailed measurements.

## Architecture

```
RIGHT-⌘ hold/release
        │
   hotkey.rs (CGEventTap via handy-keys)
        │
   pipeline.rs  Idle → Recording → Processing → Idle
        │          │                   │
   audio.rs    capture (cpal)     stt.rs (whisper-rs)
                                       │
                                  inject.rs (Cmd+V / AX)
```

Events emitted to the UI: `flowlocal://state`, `flowlocal://permissions`, `flowlocal://transcript`.

## Current status

**Phase 1 complete** (pending live human verification):
- Menu bar app, no Dock icon
- Push-to-talk hotkey via CGEventTap
- Local STT with whisper.cpp + Metal
- Text injection via Cmd+V paste
- Permission onboarding with deferred hotkey init
- Pipeline state machine with per-stage latency logging

Phases 2–4 (LLM cleanup, multi-model support, preferences sync) are upcoming.
