# FlowLocal v1 architecture contract

Binding decisions for all implementation tasks. Derived from PLAN.md §3–5 and the
reference-pattern study of Handy / parakey / openless / local-whisper (2026-07-06).
Change only with a documented reason.

## Global constraints (from GOAL-PROMPT.md — non-negotiable)

1. Fully offline; no audio/transcript/telemetry leaves the machine.
2. macOS only, Apple Silicon primary; Tauri 2 (Rust core + React settings UI).
3. STT native via whisper.cpp Metal (whisper-rs); never faster-whisper/CTranslate2.
4. LLM cleanup via native Ollama `localhost:11434`, `gemma3:4b` default, `stream:false`,
   length-gated at >50 chars.
5. Audio never crosses a process boundary; only text moves, only over localhost.
6. Exactly three permissions: Microphone, Accessibility, Input Monitoring; onboarding
   walks through them; degrade gracefully when missing.
7. No screenshots for context awareness — frontmost bundle ID only.

## Crate/dependency matrix (versions verified against reference repos 2026-07-06)

| Concern | Choice | Notes |
|---|---|---|
| App shell | tauri 2.x, windows created programmatically (`"windows": []`), `macOSPrivateApi: true` | Handy pattern |
| Global hotkey | `handy-keys 0.2` (CGEventTap via objc2-core-graphics; modifier-only + `fn` support) | fallback: `tauri-plugin-global-shortcut 2.3` (has press/release). rdev is BANNED (SIGTRAP on macOS 14+) |
| Audio capture | `cpal 0.16` at device-native rate → `rubato` FftFixedIn resample → 16 kHz mono f32 | Handy pattern; in-memory only, buffer dropped after transcription |
| STT | `whisper-rs` (metal feature), model context resident for app lifetime | models: `models/ggml-base.en.bin` (tier-1 partials), `models/ggml-large-v3-turbo.bin` (final) |
| Text injection | primary: save clipboard → set → `enigo 0.6` Cmd+V on main thread (60 ms settle, 50 ms before restore) → restore; fallback 1: char-by-char `CGEventKeyboardSetUnicodeString` (keycode 0, flags zeroed, ~1 ms/char); fallback 2: `AXUIElement` setValue | Handy + openless patterns |
| Permissions | `tauri-plugin-macos-permissions 2.3` — defer enigo/event-tap init until Accessibility granted | Handy pattern |
| Frontmost app | `objc2-app-kit` NSWorkspace | Phase 3 |
| HTTP (Ollama) | `reqwest` (localhost only) | Phase 2 |
| Dictionary store | `rusqlite` (bundled) | Phase 3 |

## Rust module layout (`src-tauri/src/`)

- `lib.rs` — app setup, tray/menubar, managed state, command registration
- `hotkey.rs` — push-to-talk binding; emits `HotkeyEvent::{PressStart, PressEnd { mode }}`
  where `mode` = `Dictation` | `Command` (Command wired in Phase 4)
- `audio.rs` — `AudioCapture::start()` / `stop() -> Vec<f32>` (16 kHz mono)
- `stt.rs` — `SttEngine::transcribe(&[f32]) -> Result<String>`; resident whisper context
- `inject.rs` — `insert_text(&str) -> Result<()>` with the fallback chain
- `pipeline.rs` — orchestrates press → record → STT → [cleanup] → inject; single place
  that owns the dictation state machine
- `permissions.rs` — status checks + open-System-Settings helpers
- `cleanup.rs` (Phase 2) · `context.rs`, `dictionary.rs` (Phase 3) · `command_mode.rs` (Phase 4)

## UI (React, `src/`)

- Menubar/tray app, no dock icon. Tray states: idle / recording / processing.
- Windows: `onboarding` (first run, 3-permission walkthrough with live status polling),
  `settings` (hotkey, model pickers, later: dictionary editor, cleanup model A/B).

## Event/command contract (Tauri)

- Rust→UI events: `flowlocal://state` (`idle|recording|processing`),
  `flowlocal://permissions` (statuses), `flowlocal://transcript` (final text, for history UI).
- UI→Rust commands: `get_permissions`, `open_permission_settings(kind)`,
  `get_settings`/`set_settings`, later `dictionary_*`.
- Settings persisted as JSON in `~/Library/Application Support/FlowLocal/settings.json`.

## Info.plist / entitlements (macOS)

- `NSMicrophoneUsageDescription` required. Dev builds (`tauri dev`) inherit terminal's mic
  permission; bundled app needs its own grant.
- macOS 26: bundled app also needs `com.apple.security.device.audio-input` entitlement (parakey finding).
- Accessibility + Input Monitoring have no Info.plist keys — pure TCC grants at runtime.

## Testing rules

- Pure logic (state machine, resampling math, gating, prompt building, dictionary subst)
  gets unit tests run with `cargo test`.
- Hardware/TCC-gated paths (event tap, mic, paste) are trait-abstracted so the pipeline is
  testable with fakes; real-hardware verification is a documented manual step.
