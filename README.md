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

Events emitted to the UI: `flowlocal://state`, `flowlocal://permissions`, `flowlocal://transcript` (includes `bundle_id` + `category` as of Phase 3).

## Per-app context awareness (Phase 3 / Task 5.1)

FlowLocal detects the frontmost application at hotkey PRESS time and adjusts the
LLM cleanup tone accordingly.  Bundle ID only — no window titles, no screenshots.

| Category | Apps | LLM guidance |
|----------|------|--------------|
| Email | Mail, Outlook, Spark | Complete sentences, greeting/sign-off preserved, professional punctuation |
| WorkChat | Slack, Teams | Concise, sentence case, light punctuation, no salutations |
| PersonalChat | Messages, WhatsApp, Telegram, Discord | Casual, contractions OK, minimal punctuation |
| Code | Xcode, VS Code, Cursor, JetBrains, Terminal, iTerm, Ghostty, Warp | Verbatim-leaning, no identifier reformatting, no smart quotes |
| Other | Everything else | Neutral default cleanup |

### Overriding categories

Add an `app_categories` object to `settings.json`
(`~/Library/Application Support/FlowLocal/settings.json`):

```json
{
  "app_categories": {
    "com.yourcompany.internalchat": "WorkChat",
    "com.example.customeditor": "Code"
  }
}
```

Valid values: `"Email"`, `"WorkChat"`, `"PersonalChat"`, `"Code"`, `"Other"`.

> **Phase 5 note**: A visual category-override editor in the Settings window
> (bundle ID → category dropdown) is deferred to Phase 5 polish.  The
> `app_categories` field is fully wired; edit `settings.json` directly for now.

## Current status

**Phases 1–3 (Task 5.1) complete:**
- Menu bar app, no Dock icon
- Push-to-talk hotkey via CGEventTap
- Local STT with whisper.cpp + Metal
- Text injection via Cmd+V paste
- Permission onboarding with deferred hotkey init
- Pipeline state machine with per-stage latency logging
- Ollama LLM cleanup pass with configurable model
- Live partial transcription overlay (base.en tick)
- Per-app context awareness: bundle-ID → tone category at press time

Phases 4–5 (multi-model A/B, preferences UI polish) are upcoming.
