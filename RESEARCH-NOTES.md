# Research Notes — Local Whisper Flow Clone

Cited findings from the deep-research pass (5 angles, 25 sources fetched, 119 claims extracted, 25 adversarially verified with 3-vote refutation, 24 confirmed / 1 killed). Feeds `PLAN.md`.

---

## Confirmed findings (high confidence)

### F1 — Wispr Flow is cloud-only, no offline mode  · vote 3-0
Every dictation transmits audio to Wispr's servers; transcription always happens in the cloud. "Privacy Mode" changes only data *retention*, not location. Wispr docs: *"Transcription always occurs on the cloud. This is the best way for us to provide accurate, low latency transcription."* Help Center even has "Fix No Internet Connection" articles.
- https://wisprflow.ai/privacy · https://wisprflow.ai/data-controls · https://www.getvoibe.com/resources/wispr-flow-review/

### F2 — Wispr Flow feature set  · vote 3-0
System-wide hotkey (`fn` on Mac) push-to-talk inserts formatted text into any active app; LLM-style auto-edits remove fillers/typos and format; per-app context-aware tone/punctuation/structure; natural-language **Command Mode** ("make this more professional", "summarize into three bullets"); auto-learning personal dictionary. Cleanup layer *reportedly* a fine-tuned Llama model.
- https://wisprflow.ai/ · https://docs.wisprflow.ai/ · https://docs.wisprflow.ai/articles/4052411709

### F3 — Fully-offline macOS dictation is proven prior art  · vote 3-0
Four open-source reference projects replicate the core loop on-device:
- **local-whisper** (`luisalima/local-whisper`) — whisper.cpp + Ollama `gemma3:4b` + Hammerspoon.
- **parakey** (`rcourtman/parakey`) — Parakeet TDT v3 (CoreML/ANE) + `CGEventTap`, native Swift, audio captured in-memory then discarded.
- **openless** (`Open-Less/openless`) — Qwen3-ASR / Apple Speech + pluggable OpenAI-compatible LLM + `CGEventTap`.
- **Handy** (`cjpais/Handy`, MIT) — whisper.cpp + Parakeet V3, cross-platform Tauri app, self-described "Free, Offline Alternative to WisperFlow."

### F4 — STT engine options for the native layer  · vote 3-0
whisper.cpp (GGML/GGUF, Metal on Apple Silicon) and NVIDIA Parakeet TDT v3 (CoreML on the Apple Neural Engine) are the two proven local choices; Qwen3-ASR (0.6B/1.7B) and Apple Speech are additional viable options.
- **Parakeet TDT v3 benchmarks:** ~6.32% avg WER vs Whisper ~7.44% (~15% relative reduction) at <half the size; transcribes ~35 min of audio in ~18 s vs ~3 min for Whisper Large V3 Turbo (~10× faster). Parakeet.cpp: ~27 ms encoder inference for 10 s audio on Apple Silicon GPU (110M model), ~96× faster than CPU.
- **whisper.cpp Metal:** ~10× real-time on Apple Silicon (large-v3).
- "Streaming" in these tools = **chunked partial transcription** (1 s WAV chunks re-run through a tiny model), NOT true token-level streaming.
- https://github.com/cjpais/Handy · https://github.com/rcourtman/parakey · localaimaster.com/blog/parakeet-vs-whisper

### F5 — Ollama LLM cleanup layer  · vote 3-0
Ollama serves a REST API at `http://localhost:11434`: `POST /api/generate`, `POST /api/chat`, and an OpenAI-compatible `/v1/chat/completions` shim. Default binds `127.0.0.1:11434`. `stream:false` returns one complete JSON object (ideal for synchronous cleanup). Supports JSON-schema **structured outputs**. local-whisper sends text >50 chars to Ollama (recommended `gemma3:4b`, configurable model/prompt) that "fixes punctuation, removes filler words, and formats numbered lists — all on-device." "Murmur" clone uses faster-whisper + Ollama `qwen2.5:7b-instruct` (~5 GB, strong instruction-following).
- https://github.com/ollama/ollama/blob/main/docs/api.md · https://github.com/luisalima/local-whisper · ollama.com/blog/structured-outputs

### F6 — macOS integration must be native  · vote 3-0
Global push-to-talk via `CGEventTap` (or Hammerspoon `eventtap`); text insertion via pasteboard/⌘V paste, char-by-char `CGEvent` keystroke injection, or `AXUIElement`, with an automatic paste fallback for apps that reject streamed keystrokes. `CGEventTap` is mandatory because `rdev` and similar trigger SIGTRAP on macOS 14+.
- https://github.com/rcourtman/parakey · https://github.com/Open-Less/openless · https://github.com/luisalima/local-whisper

### F7 — Required macOS permissions (exactly three)  · vote 3-0 / 2-1
Microphone, Accessibility, Input Monitoring. Synthetic keyboard events: `CGEventCreateKeyboardEvent` + `CGEventPost`, gated by `kTCCServicePostEvent` (surfaced under Accessibility). `kTCCServiceAccessibility` additionally grants `AXUIElement` control to read any UI element and type into any text field.
- ⚠️ The exact rationale→permission mapping is loosely worded in sources (this claim passed only 2-1). Per Apple semantics: observing global keystrokes → Input Monitoring; posting/injecting → Accessibility/PostEvent.
- https://github.com/rcourtman/parakey · hacktricks.wiki (macOS input-monitoring / accessibility)

### F8 — Docker on macOS can't host GPU/audio components  · vote 3-0
Containers run in a Linux VM with **no Metal GPU passthrough** and **no host mic access**. Docker's official blog: *"vllm-metal runs natively on the host. This is necessary because Metal GPU access requires direct hardware access and there is no GPU passthrough for Metal in containers."* → GPU-accelerated STT/LLM inference and audio capture must run natively; Docker is only practical for CPU-bound / networked glue services.
- https://www.docker.com/blog/docker-model-runner-vllm-metal-macos/

---

## Refuted claim (do NOT rely on)

### R1 — "Wispr captures periodic screenshots for context awareness"  · vote 1-2 ✗
One review claimed Wispr grabs active-window screenshots every few seconds and sends them + audio to the cloud. Refuted 2-to-1. **Context awareness is via active-app identity (bundle ID / window title), not screenshots.** Our clone uses `NSWorkspace` frontmost bundle ID only.
- (claimed by) https://www.getvoibe.com/resources/wispr-flow-review/

---

## Caveats / limits of this research

- **Time-sensitive** (mid-2026); the space moves fast. Wispr's exact cloud models are undisclosed (reviews only "reportedly" cite fine-tuned Llama). OSS project internals (engine names like `transcribe-cpp` vs `transcribe-rs`, model backends) change between releases — verify against current repos before coding.
- **"Streaming" is chunked partials, not token-level streaming.** True low-latency streaming STT locally is unsolved in the surveyed tools and would need extra engineering.
- **No end-to-end latency or WER numbers** were benchmarked for the *combined* local stack (STT + Ollama + injection) on Apple Silicon — must be measured during the Phase 0 spike.
- **`faster-whisper`/CTranslate2 has no Metal support** — CPU-only on macOS (~3× real-time), so it's not the primary Mac engine; WhisperX inherits this. distil-whisper, Vosk, Canary, Granite, superwhisper, VoiceInk, WhisperWriter did not surface verified comparative data here.
- Wispr internals are inferred from vendor marketing/docs + third-party reviews, not source code.

## Open questions (carry into build)
1. Real end-to-end latency + WER for whisper.cpp vs Parakeet TDT v3 vs faster-whisper on Apple Silicon — which hits the sub-second feel?
2. Which small Ollama model (`gemma3:4b` vs `qwen2.5` vs `phi` vs `llama3.x`) is the best cleanup quality-vs-latency tradeoff, and best prompt strategy for formatting + command parsing?
3. How to implement true token-level streaming STT locally on macOS?
4. Concrete IPC contract between native client and any containerized services (HTTP vs WebSocket; audio must never leave host), and whether containerizing Ollama on Mac has any benefit (it can't use Metal in Docker — it does not).

---

## Source list (25 fetched)

**Primary:** wisprflow.ai · github.com/luisalima/local-whisper · github.com/rcourtman/parakey · github.com/Open-Less/openless · github.com/cjpais/Handy · github.com/ollama/ollama (docs/api.md) · ollama.com/blog/structured-outputs · docker.com/blog/docker-model-runner-vllm-metal-macos
**Secondary/blog:** docs.wisprflow.ai · getvoibe.com (2 reviews) · tldv.io · willowvoice.com · promptquorum.com · localaimaster.com · whispernotes.app · modelslab.com · northflank.com · ionio.ai · everydayaiwithbrian.com (Murmur) · gaitatzis Medium (Swift key bindings) · hacktricks.wiki · blog.kulman.sk (auto-type on macOS) · techxplainator.com (Docker Mac GPU)
