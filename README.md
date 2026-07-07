# FlowLocal

A fully-local push-to-talk dictation tool for macOS — hold RIGHT-⌘, speak, release, and your words appear at the cursor. No cloud. No accounts.

## What it does

FlowLocal lives in your menu bar. Hold the RIGHT Command key, speak, then release. The app:
1. Transcribes your voice locally using [whisper.cpp](https://github.com/ggerganov/whisper.cpp) with Apple Silicon Metal acceleration
2. Applies an optional Ollama LLM cleanup pass (filler-word removal, punctuation, list formatting)
3. Types the result wherever your cursor sits

**Hard constraints:**
- Fully offline STT — all transcription runs on-device via whisper.cpp / Metal
- No network beyond localhost Ollama (cleanup pass only, optional)
- No telemetry, no accounts, nothing leaves your machine
- macOS 14 (Sonoma) or later, Apple Silicon primary

## Prerequisites

| Tool | Version | Install |
|------|---------|---------|
| Rust | stable (1.78+) | `curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs \| sh` |
| Node.js | 18+ | `brew install node` |
| Tauri CLI | v2 | installed via `package.json` devDependencies |
| Xcode Command Line Tools | any | `xcode-select --install` |
| **Ollama** | 0.31+ | `brew install ollama` or [ollama.com](https://ollama.com) |

**Whisper model:** Download a whisper.cpp GGML `.bin` file (not GGUF — whisper.cpp uses its own format) from [Hugging Face](https://huggingface.co/ggerganov/whisper.cpp/tree/main). Recommended: `ggml-large-v3-turbo.bin` for quality, `ggml-base.en.bin` for speed. Note the file path.

**Ollama models:**
```sh
ollama pull gemma3:4b              # required — default cleanup model
ollama pull qwen2.5:7b-instruct   # optional — better list formatting (see Known Limitations)
```

> **Model-path defaults** are set at compile time to `<repo>/models/*.bin`. These are dev-build-only paths; a packaged/installed build must point Settings → Whisper model path to the actual file location.

## Development run

```sh
git clone <repo>
cd FlowLocal
npm install
npm run tauri dev
```

On first launch, FlowLocal opens an onboarding window and prompts for the three required permissions. After granting them, the app starts listening for the hotkey automatically — no restart needed.

Set your model paths via Settings (tray menu → Settings).

## Permissions — what and why

| Permission | Why it's needed |
|-----------|----------------|
| **Microphone** | Captures your voice for local STT transcription |
| **Accessibility** | Synthesises the Cmd+V keystroke that pastes transcribed text at your cursor |
| **Input Monitoring** | Detects when you hold RIGHT-⌘ without intercepting any other keys |

## Human acceptance checklist (v1 DoD)

Run once all permissions are granted and both Whisper and Ollama models are configured:

- [ ] **1. Dictation into apps** — Open TextEdit (plain text), Slack, and a browser text field. Hold RIGHT-⌘, speak "hello world", release. Transcribed text appears within ~3 s in each app.
- [ ] **2. Rambly cleanup + dictated list** — Say "Um, so first update the deployment script, second test it on staging, third roll it out to production, and fourth monitor the error rates for 24 hours." Verify: filler words removed, items on separate lines (or numbered list if using qwen2.5:7b-instruct — see Known Limitations).
- [ ] **3. Tone difference: Mail vs Slack** — Dictate the same sentence in Apple Mail compose window and in a Slack message box. See BENCHMARKS.md for expected tone differences (complete sentences vs concise).
- [ ] **4. Command Mode rewrite on selection** — Select a sentence in TextEdit. Hold SHIFT + RIGHT-⌘, say "make this more professional", release. Selected text is replaced with a cleaned version.
- [ ] **5. Dictionary term** — Settings → Dictionary tab → add "jon" → "John". Dictate "send it to jon". Verify "John" appears.
- [ ] **6. Sub-2 s check + latency log** — After a short dictation, check Console.app (filter "FlowLocal") or stdout for a line like `[pipeline] record_ms=... stt_ms=... cleanup_ms=... inject_ms=... method=Paste`. Verify record-to-paste under ~2.5 s for a 3-second utterance (see BENCHMARKS.md for expected numbers by stage).
- [ ] **7. Wi-Fi OFF full loop** — Disable Wi-Fi. Dictate normally. Transcription and injection must still work (STT is fully offline; cleanup calls localhost Ollama only).
- [ ] **8. Onboarding/permissions** — Revoke Accessibility permission in System Settings → Privacy & Security → Accessibility. Relaunch app. Onboarding window appears. Click **Request Access** — macOS shows the grant dialog and adds the app to the list automatically. Grant permission. Badges update within 1 s; app starts hotkey without restart.
  - **Dev-build note:** A `tauri dev` build (unbundled binary at `src-tauri/target/debug/flowlocal`) may not appear in System Settings automatically. If the app is not listed after clicking Request Access, click **+**, press **⌘⇧G**, paste the binary path shown in the hint, and click Open. The same applies to Input Monitoring.
  - **Tap-dead quirk:** If both badges show Granted but the hotkey doesn't respond, quit and relaunch — the CGEventTap requires a fresh process start after TCC state changes in some macOS versions.

## Architecture

```
RIGHT-⌘ hold/release
        │
   hotkey.rs (CGEventTap via handy-keys)
        │
   pipeline.rs  Idle → Recording → Processing → Idle
        │          │                   │
   audio.rs    capture (cpal)     stt.rs (whisper-rs/Metal)
                                       │
                                  cleanup.rs (Ollama localhost)
                                       │
                                  inject.rs (Cmd+V / AX / char-by-char)
```

Events emitted to the UI: `flowlocal://state`, `flowlocal://permissions`, `flowlocal://transcript` (includes `bundle_id` + `category`), `flowlocal://partial` (overlay live text).

## Per-app context awareness

FlowLocal detects the frontmost application at hotkey PRESS time and adjusts LLM cleanup tone.

| Category | Apps | LLM guidance |
|----------|------|--------------|
| Email | Mail, Outlook, Spark | Complete sentences, professional punctuation |
| WorkChat | Slack, Teams | Concise, sentence case, light punctuation |
| PersonalChat | Messages, WhatsApp | Casual, contractions OK, minimal punctuation |
| Code | Xcode, VS Code, Terminal | Verbatim-leaning, no identifier reformatting |
| Other | Everything else | Neutral default cleanup |

Override via `app_categories` in `~/Library/Application Support/FlowLocal/settings.json`.

## Current status

**v1 feature-complete — Phases 0–4 (dev-run mode)**

- Menu bar app, no Dock icon
- Push-to-talk hotkey via CGEventTap (rebinds immediately on Settings save)
- Local STT with whisper.cpp + Metal (large-v3-turbo final, base.en partial overlay)
- Text injection: Cmd+V paste → char-by-char CGEvent → AX fallback chain
- Permission onboarding with deferred hotkey init
- Ollama LLM cleanup pass (localhost-only, configurable model)
- Live partial transcription overlay during recording
- Per-app context awareness: tone category at press time
- Command Mode: SHIFT + hotkey → spoken instruction → Ollama structured output → replace selection or inject at cursor
- Personal dictionary with auto-learn suggestions
- Settings UI with hotkey, model path, Ollama config, dictionary management
- Microphone picker: choose a specific input device or "System default" (Settings → General); applies on next dictation without restart, falls back to system default if the saved mic is unplugged

See [BENCHMARKS.md](BENCHMARKS.md) for detailed latency measurements.

## Known limitations

> **List auto-formatting:** `gemma3:4b` outputs list items on separate lines (improved from v0 prose) but does not convert "First/Second/Third" ordinals to "1./2./3." numbered format. Switch to `qwen2.5:7b-instruct` (Settings → Ollama model) for automatic numbered list formatting — one setting change, same warm latency profile (~1.8–2.5 s). See BENCHMARKS.md I2 re-verify section for the evidence.

> **Mic re-adoption on replugged device:** If you use a named microphone (Settings → General → Input Device), unplug it, and plug it back in, FlowLocal will not automatically re-adopt it. The setting stores the requested name; re-select it manually via Settings to resume use. On next hotkey press, the capture will recreate with the selected device.

> **Identical device names:** When multiple input devices share the same name (e.g., two identical USB microphone models), FlowLocal cannot distinguish between them in v1. The picker selects the first match it finds. Use unique device names (macOS System Settings → Sound → Input, rename via property editor) or select them by replugging in order.
