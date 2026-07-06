# Goal Prompt — Build "FlowLocal", a fully-local Wispr Flow clone for macOS

> Paste everything below this line into a fresh agent session (Claude Code, etc.) started in the directory where the project should live. It assumes `PLAN.md` and `RESEARCH-NOTES.md` from this folder are available — copy them into the project root first.

---

## Mission

Build **FlowLocal**: a macOS voice-dictation app that replicates Wispr Flow's full feature set, but runs **100% locally with no cloud dependency**. Hold a global hotkey anywhere in macOS, speak, release — clean, formatted text appears at the cursor in whatever app is focused.

Read `PLAN.md` (the implementation plan) and `RESEARCH-NOTES.md` (verified research with sources) in full before writing any code. They contain the architecture, component decisions, rationale, and known risks. Follow the plan's phases; do not skip ahead.

## Hard constraints (non-negotiable)

1. **Fully offline.** No audio, transcript, or telemetry ever leaves the machine. All inference is on-device. If a dependency phones home, replace it.
2. **macOS only**, Apple Silicon primary target. No cross-platform abstractions that compromise the Mac experience.
3. **STT runs natively** on the host (Metal or Apple Neural Engine). Start with whisper.cpp + Metal; Parakeet TDT v3 (CoreML/ANE) is the planned v2 engine. Do NOT use faster-whisper/CTranslate2 as the primary engine — it has no Metal support on macOS.
4. **LLM cleanup goes through Ollama** running natively on `localhost:11434` (start with `gemma3:4b`, `stream:false`, length-gated at ~50 chars). Never run Ollama inside Docker on a Mac — no Metal passthrough makes it CPU-only.
5. **Docker is glue-tier only.** Containers may host CPU-bound, stateless services (orchestrator, dictionary/history API, settings dashboard) reaching native Ollama via `host.docker.internal:11434`. Mic capture, hotkey, STT, LLM inference, and text injection must never be containerized — containers on macOS have no mic access and no GPU.
6. **Audio never crosses a process boundary.** Only text (raw transcript + app-context tag) may move between processes, and only over localhost.
7. Exactly **three macOS permissions**: Microphone, Accessibility, Input Monitoring. Build first-run onboarding that walks the user through granting them and degrades gracefully when missing.

## Feature scope (full clone — all five)

1. **Core dictation:** global push-to-talk hotkey (`CGEventTap`; Hammerspoon acceptable only for the Phase 0 spike) → `AVAudioEngine` mic capture (16 kHz mono Float32, in-memory, discarded after use) → local STT → insert at cursor via NSPasteboard + synthesized ⌘V (save/restore prior clipboard), with char-by-char `CGEvent` and `AXUIElement` fallbacks.
2. **AI cleanup:** Ollama pass that strips filler words, fixes grammar/punctuation, and auto-formats (lists, paragraphs). Short utterances skip the LLM and paste raw.
3. **Per-app context awareness:** map the frontmost app's bundle ID (`NSWorkspace`) to a category (email / work chat / personal chat / code / other) and select a matching tone prompt template. **No screenshots** — that Wispr behavior was refuted in research.
4. **Command Mode:** a hotkey variant routes speech to a command-parsing Ollama prompt with a JSON-schema structured output (`{action, target, payload}`) that operates on the current selection ("make this more professional", "summarize into three bullets").
5. **Personal dictionary:** SQLite store of term → correction, applied as post-STT substitution AND injected into the Ollama system prompt as a glossary; auto-learn by tracking the user's manual corrections and offering to add them.

## Execution order

Follow `PLAN.md` §6 exactly:

- **Phase 0 — spike first, no exceptions.** Wire Hammerspoon hotkey → whisper.cpp → Ollama → paste with near-zero code. Measure end-to-end latency (research left this unbenchmarked) and confirm all three permissions on this machine. Record the numbers in a `BENCHMARKS.md`.
- **Phase 1** core dictation MVP → **Phase 2** LLM cleanup + two-tier latency (tiny-model live partials, big-model final on release) → **Phase 3** context + dictionary → **Phase 4** Command Mode → **Phase 5** Parakeet engine + polish → **Phase 6** optional Docker glue tier with `docker-compose.yml`.
- Each phase has an acceptance criterion in the plan — demonstrate it (run the app, show the behavior) before moving on.

## Tech stack

- **App shell:** Tauri (Rust core + React settings UI), modeled on `cjpais/Handy`. Fall back to native Swift (modeled on `rcourtman/parakey`) only if Tauri's macOS event-tap/AX integration proves unworkable — document why if you switch.
- **Reference implementations to study before coding** (read their source, steal their patterns): `cjpais/Handy`, `rcourtman/parakey`, `Open-Less/openless`, `luisalima/local-whisper`.
- **Prereqs to install:** Ollama (native), `ollama pull gemma3:4b`, whisper.cpp built with Metal, Hammerspoon (spike only).

## Definition of done (v1 = Phases 0–4)

- [ ] Hold hotkey → speak → release → clean formatted text appears at the cursor in TextEdit, Slack, and a browser text field.
- [ ] Rambly speech containing "um/uh/like" comes out clean; a dictated list comes out formatted.
- [ ] The same dictation formats with different tone in Mail vs Slack.
- [ ] "Make this more professional" spoken in Command Mode rewrites the current selection.
- [ ] A custom term added to the dictionary transcribes correctly thereafter.
- [ ] Sub-2-second feel for a one-sentence dictation on this machine (measure; if missed, profile STT vs LLM vs injection and report the breakdown).
- [ ] Wi-Fi turned OFF: everything above still works.
- [ ] Onboarding guides all three permission grants; app is a menubar item with a settings window.

## Working rules

- Latency numbers, WER, and model choices in the research are point-in-time (mid-2026) — verify current repo/model states before depending on them.
- A/B the cleanup model (`gemma3:4b` vs `qwen2.5:7b-instruct` vs `phi`) during Phase 2 on real dictations; record results in `BENCHMARKS.md` and make the model user-configurable.
- When something in the plan conflicts with what you observe on the actual machine (permissions behavior, latency, API changes), trust the machine, fix the plan file, and note the deviation.
- Ask before: changing the tech stack, adding any network-touching dependency, or cutting a scoped feature. Don't ask before: routine implementation choices within the plan.
