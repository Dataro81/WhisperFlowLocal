# Local Whisper Flow Clone — Implementation Plan

**Target:** macOS only (Apple Silicon assumed) · Fully local / offline · Ollama for LLM cleanup · Docker where practical
**Status:** Draft plan, grounded in deep research (see `RESEARCH-NOTES.md` for cited findings)
**Date:** 2026-07-06

---

## 1. What we're cloning

**Wispr Flow** is an AI voice-dictation app. You hold a global hotkey (the `fn` key on Mac), speak, and it inserts clean, formatted text at your cursor in *any* app. Under the hood it:

1. Captures mic audio on a system-wide push-to-talk hotkey.
2. **Transcribes in the cloud** — there is no offline mode; every dictation is sent to Wispr's servers. "Privacy Mode" only changes data *retention*, not where transcription happens.
3. Runs an **LLM-style cleanup pass** — removes filler words / typos, fixes punctuation, and formats the raw transcript (reportedly a fine-tuned Llama model).
4. **Adapts tone per app** (context awareness): detects the active app category (Email / work chat / personal chat / other) and matches tone, punctuation, and structure.
5. Offers a natural-language **Command Mode** ("make this more professional", "summarize into three bullets").
6. Maintains an **auto-learning personal dictionary** of your unique words/names.
7. Inserts the finished text into the active app.

> ⚠️ One widely-repeated claim — that Wispr captures periodic *screenshots* of your active window for context — was **refuted** during research (1 source, contradicted by 2). Context awareness is almost certainly done via the active app's bundle ID / window title, not screenshots. We'll do the same (app bundle ID only).

**Our job:** reproduce items 1 and 3–7 **entirely on-device**, replacing the cloud transcription (item 2) with a local STT engine and the cloud LLM (item 3) with a local Ollama model.

This is proven, low-risk territory. Multiple open-source projects already do the full loop offline on macOS and are usable as reference architectures:

| Project | Stack | What to steal from it |
|---|---|---|
| **Handy** (`cjpais/Handy`, MIT) | Tauri (React + Rust), whisper.cpp + Parakeet V3 | Overall app skeleton, multi-engine STT, cross-platform hotkey/audio. Bills itself "Free, Offline Alternative to WisprFlow." |
| **parakey** (`rcourtman/parakey`) | Native Swift, Parakeet TDT v3 (CoreML/ANE) | The exact native pipeline: `CGEventTap` hotkey → `AVAudioEngine` capture → STT → clipboard paste. Clean 3-permission model. |
| **openless** (`Open-Less/openless`) | Rust, Qwen3-ASR / Apple Speech + pluggable OpenAI-compatible LLM | Pluggable LLM via any OpenAI endpoint (Ollama shim fits), char-by-char injection with paste fallback, `CGEventTap` rationale. |
| **local-whisper** (`luisalima/local-whisper`) | whisper.cpp + Ollama `gemma3:4b` + Hammerspoon | The *simplest* end-to-end reference: Hammerspoon hotkey, length-gated Ollama cleanup, configurable model/prompt. Great for a v0 spike. |

---

## 2. The hard constraint that shapes everything: Docker on macOS

Docker Desktop on macOS runs containers inside a **Linux VM**. That VM has:

- **No Metal GPU passthrough.** Confirmed by Docker's own engineering blog: *"Metal GPU access requires direct hardware access and there is no GPU passthrough for Metal in containers."* GPU-accelerated inference **cannot** run inside a Mac container.
- **No host microphone access.** The VM cannot see CoreAudio / your mic.

**Consequences:**

- STT inference (needs Metal / Apple Neural Engine) → **must run natively on the host.**
- Ollama LLM inference (needs Metal for acceptable speed) → **must run natively on the host** (Ollama installs as a native macOS app/daemon on `localhost:11434`; do *not* run it in Docker on a Mac — it would be CPU-only and slow).
- Mic capture + global hotkey + cursor text-injection → **must run natively** (needs CoreAudio, `CGEventTap`, and TCC-gated Accessibility/Input-Monitoring permissions, none of which cross the VM boundary).

So **Docker cannot host the performance-critical or hardware-touching parts.** That is not a workaround failure — it's a hard platform limit.

### What Docker *can* realistically do here

Docker is reserved for **stateless, CPU-bound, already-networked glue** that benefits from reproducible packaging and never needs the mic or GPU:

- Personal-dictionary / config **REST service** (SQLite-backed) — optional.
- **Prompt-orchestration / cleanup-router service** that sits between the native client and native Ollama, applying per-app prompt templates, command-mode routing, and dictionary substitution. It talks HTTP to Ollama on the host via `host.docker.internal:11434`.
- A **local web dashboard** for settings, history, dictionary editing.
- Batch/offline transcription of *files* (not live mic) if we ever want it — a container can run CPU whisper.cpp on an uploaded file.

**Honest recommendation:** for a v1, containerizing these buys little on a single-user Mac and adds a moving part. The plan below keeps Docker **optional** and isolates it to the orchestration + dashboard tier so the user's "use Docker where practical" requirement is met *without* crippling latency. See §7 for the two deployment profiles.

---

## 3. Target architecture (hybrid: native host + optional containers)

```
┌──────────────────────────── macOS HOST (native) ─────────────────────────────┐
│                                                                                │
│  ┌───────────────────────────── Native Client (Swift or Tauri/Rust) ───────┐  │
│  │                                                                          │  │
│  │  [1] Global Hotkey    CGEventTap / Hammerspoon  ── push-to-talk fn/⌘R    │  │
│  │        │                                                                 │  │
│  │        ▼                                                                 │  │
│  │  [2] Mic Capture      AVAudioEngine → 16 kHz mono Float32 (in-memory)    │  │
│  │        │                                                                 │  │
│  │        ▼                                                                 │  │
│  │  [3] STT Engine       whisper.cpp (Metal)  ── or ──  Parakeet TDT v3     │  │
│  │        │               (CoreML/ANE)   → raw transcript                   │  │
│  │        │                                                                 │  │
│  │        ▼                                                                 │  │
│  │  [4] Active-app ctx   NSWorkspace frontmost bundle ID → app category     │  │
│  │        │                                                                 │  │
│  │        ▼                                                                 │  │
│  │  [5] Dictionary sub   apply personal-dictionary corrections             │  │
│  │        │                                                                 │  │
│  │        ▼   HTTP (localhost)                                              │  │
│  │  [6] Cleanup call ───────────────►  Orchestrator (native or container)   │  │
│  │        ▲                                    │                            │  │
│  │        │  cleaned text                      ▼  HTTP host.docker.internal │  │
│  │        │                            [7] OLLAMA (native, :11434, Metal)   │  │
│  │        │                                gemma3:4b / qwen2.5 / phi        │  │
│  │        ▼                                                                 │  │
│  │  [8] Insert at cursor  Pasteboard + ⌘V  (fallback: CGEvent keystrokes /  │  │
│  │                        AXUIElement)                                      │  │
│  └──────────────────────────────────────────────────────────────────────────┘│
│                                                                                │
│   Ollama runs NATIVELY (Metal). Mic, hotkey, STT, injection all NATIVE.        │
└────────────────────────────────────────────────────────────────────────────────┘
        │  (optional)
        ▼
┌──────────────── Docker (optional glue tier — CPU only, no mic/GPU) ───────────┐
│  • Orchestrator/cleanup-router service (per-app prompts, command routing)      │
│  • Personal-dictionary + history REST API (SQLite)                             │
│  • Settings web dashboard                                                      │
│  → talks to native Ollama via host.docker.internal:11434                       │
└────────────────────────────────────────────────────────────────────────────────┘
```

**Data-flow contract (audio never leaves the host):** raw audio is captured and transcribed entirely in the native client; only *text* (raw transcript + app-context tag) ever crosses a process boundary, and only over `localhost`. This preserves the "fully local/offline" guarantee even with the optional container tier.

---

## 4. Component decisions & rationale

### 4.1 STT engine — pick **whisper.cpp (Metal)** for v1, keep Parakeet as an upgrade path

Two proven local choices on Apple Silicon:

| Option | Pros | Cons | Verdict |
|---|---|---|---|
| **whisper.cpp** (GGML/GGUF, Metal) | Mature, huge ecosystem, easy Metal accel, many model sizes (tiny→large-v3-turbo), great docs, used by Handy & local-whisper | Whisper WER slightly higher than Parakeet; "streaming" is chunked, not token-level | **v1 default.** Lowest-risk, best-documented. Start with `large-v3-turbo` or `medium` for quality; `tiny`/`base` for live partials. |
| **Parakeet TDT v3** (CoreML / ANE) | ~15% lower WER than Whisper in cited benchmarks (~6.3% vs ~7.4%), ~10× faster throughput, runs on the Neural Engine (frees GPU), multilingual | Newer, fewer integration examples, CoreML conversion step | **v2 upgrade.** Best accuracy+speed; adopt once v1 loop works. parakey is the reference. |

> **Note on `faster-whisper` / CTranslate2:** research indicates **no Apple Metal support** — it's CPU-only on macOS (~3× real-time vs whisper.cpp's ~10× on Apple Silicon). **Do not use it as the primary Mac engine.** WhisperX builds on faster-whisper and inherits this. Vosk is lower accuracy. Canary/Granite score well on WER leaderboards but are heavier and less proven for this live use case — out of scope for v1.

**Streaming caveat (important for the "low-latency" feel):** none of the surveyed local tools do *true* token-level streaming STT. They approximate it with **chunked partial transcription** — record ~1 s WAV chunks, run a `tiny` model for live partials, then run the chosen larger model on the full buffer at hotkey-release for the final result. We'll implement the same two-tier trick to feel responsive. True streaming STT is an open research/engineering item, not required for v1.

### 4.2 LLM cleanup layer — **Ollama, native, `stream:false`**

- Ollama exposes a REST API at `http://localhost:11434`, native and Metal-accelerated. Endpoints: `POST /api/generate`, `POST /api/chat`, plus an **OpenAI-compatible** `/v1/chat/completions` shim (lets us reuse OpenAI SDKs and swap engines like openless does).
- Use **`stream:false`** for cleanup — returns one complete JSON response, ideal for a synchronous "clean this transcript" call.
- **Model choice:** start with **`gemma3:4b`** (what local-whisper uses and recommends) for the punctuation/filler/format pass — small, fast, on-device. Alternatives to A/B test: `qwen2.5:7b-instruct` (stronger instruction-following, ~5 GB, used by the "Murmur" clone), `phi`, `llama3.x`. Bigger = better cleanup but higher latency; measure the tradeoff (open question #2 in research).
- **Latency gate:** only send text over a length threshold (local-whisper gates at >50 chars) to Ollama — short dictations skip the LLM entirely and paste the raw transcript, avoiding LLM latency on "yes"/"ok"/"send it".
- Use **structured outputs** (Ollama supports JSON schema constraints) for Command Mode so the model returns `{action, target, payload}` reliably instead of prose.

### 4.3 Feature → mechanism mapping (the "full clone" scope)

| Feature | How we build it |
|---|---|
| **Global push-to-talk hotkey** | `CGEventTap` (native, required — `rdev`/other libs trigger SIGTRAP on macOS 14+). For a fast spike, **Hammerspoon `eventtap`** on Right-⌘ (local-whisper's approach). Requires **Input Monitoring**. |
| **Mic capture** | `AVAudioEngine` → 16 kHz mono Float32, in-memory buffer, discarded after transcription. Requires **Microphone** permission. |
| **Low-latency transcription** | Two-tier: `tiny` whisper.cpp for live partials on 1 s chunks; `large-v3-turbo`/Parakeet on full buffer at release. |
| **LLM cleanup** (fillers, punctuation, formatting) | Ollama `gemma3:4b`, `stream:false`, per-app prompt template, length-gated. |
| **Per-app tone / context awareness** | `NSWorkspace.frontmostApplication.bundleIdentifier` → map to category (Email / work-chat / personal-chat / code / other) → select prompt template. **No screenshots.** |
| **Command Mode** (voice editing) | Detect a wake phrase or a modifier-hotkey variant → route transcript to Ollama with a command-parsing prompt + JSON schema → apply action to selection (via clipboard read of current selection). |
| **Custom vocabulary / personal dictionary** | SQLite of term → correction. Applied as (a) post-STT string substitution and (b) injected into the Ollama system prompt as a glossary. Auto-learn: track user's manual corrections and offer to add. |
| **Insert text at cursor** | Primary: write to **NSPasteboard + synthesize ⌘V** (fast, reliable, preserves formatting-free paste). Fallbacks: char-by-char `CGEventCreateKeyboardEvent` + `CGEventPost`, or `AXUIElement` `setValue` into the focused element. Requires **Accessibility**. Save/restore prior clipboard contents. |

### 4.4 Required macOS permissions (exactly three)

1. **Microphone** — mic capture.
2. **Accessibility** (`kTCCServiceAccessibility` / `PostEvent`) — inject keystrokes (⌘V or char-by-char) and/or drive `AXUIElement` to type into any app.
3. **Input Monitoring** — observe the global hotkey via `CGEventTap`.

First-run onboarding must walk the user through granting all three in System Settings → Privacy & Security (they can't be requested purely programmatically for global event taps). parakey's onboarding is the reference.

> Research nuance: the exact "which permission for which action" mapping is loosely documented across sources (one claim passed only 2-1). Practically: **observing** global keystrokes → Input Monitoring; **posting/injecting** events → Accessibility/PostEvent; **reading/writing** other apps' UI → Accessibility (AXUIElement). We request all three and handle "not yet granted" gracefully.

---

## 5. Technology stack decision

Two viable native-client approaches:

| Approach | Language | Pros | Cons |
|---|---|---|---|
| **A. Native Swift app** | Swift + AppKit | Best macOS integration, smallest binary, direct CoreAudio/CGEvent/AX APIs, matches parakey | Swift-only team; more UI work |
| **B. Tauri (Rust + web UI)** | Rust core + React | Matches Handy (proven), web-tech settings UI, easier dashboard, Rust FFI to whisper.cpp | Heavier; global hotkey/AX still needs native Rust `objc`/FFI shims |

**Recommendation:** **Tauri (Option B), following Handy's architecture**, because it gives us a clean home for the settings/dashboard/dictionary UI (which the "full clone" needs) while keeping a native Rust backend for hotkey/audio/injection. Swift (Option A / parakey) is the fallback if we want the leanest possible menubar-only app with no dashboard.

**Ollama:** native install (`brew install ollama` or the app), `ollama pull gemma3:4b`. Runs as a background service on `:11434`.

**Docker (optional tier):** `docker-compose.yml` with the orchestrator + dictionary-API + dashboard services, each talking to native Ollama via `host.docker.internal:11434`. Not on the audio path.

---

## 6. Build phases (milestones)

**Phase 0 — Spike (prove the loop, ~1 day)**
Reproduce `local-whisper` locally: Hammerspoon hotkey → record → whisper.cpp → Ollama `gemma3:4b` cleanup → paste. Validates the whole chain and the three permissions with almost no code. Ship nothing; learn the latency.

**Phase 1 — Core dictation MVP**
- Native client (Tauri/Rust or Swift): `CGEventTap` push-to-talk, `AVAudioEngine` capture.
- whisper.cpp (Metal) integration, single-tier (transcribe on release).
- Pasteboard + ⌘V insertion with clipboard save/restore + CGEvent fallback.
- Onboarding for the 3 permissions.
- **Acceptance:** hold hotkey, speak, clean-ish text appears at cursor in TextEdit, Slack, and a browser field.

**Phase 2 — LLM cleanup + latency**
- Ollama cleanup pass, `stream:false`, length-gated, with a good default prompt (strip fillers, fix punctuation, format lists).
- Two-tier STT (tiny partials + turbo final) for responsiveness.
- **Acceptance:** rambly speech with "um/uh" comes out clean and formatted; short utterances stay fast.

**Phase 3 — Context awareness + dictionary**
- `NSWorkspace` frontmost bundle ID → app category → per-app prompt templates (email vs chat vs code).
- SQLite personal dictionary: substitution + glossary injection + auto-learn from corrections.
- **Acceptance:** same speech formats differently in Mail vs Slack; custom names transcribe correctly.

**Phase 4 — Command Mode**
- Modifier-variant hotkey (or wake phrase) → Ollama command-parsing prompt with JSON-schema structured output → operate on current selection.
- **Acceptance:** select text, say "make this more professional", selection is replaced.

**Phase 5 — Parakeet upgrade + polish**
- Add Parakeet TDT v3 (CoreML/ANE) as a selectable engine (accuracy + frees GPU for Ollama).
- Settings dashboard (optionally the Docker tier), history, model picker.

**Phase 6 — Optional Docker glue tier**
- Containerize orchestrator + dictionary API + dashboard; wire to native Ollama via `host.docker.internal`. Ship `docker-compose.yml`. Keep audio/STT/injection native.

---

## 7. Two deployment profiles (how the "use Docker" requirement lands)

**Profile A — All-native (recommended for lowest latency / simplest):**
Native client + native whisper.cpp/Parakeet + native Ollama. No Docker. Everything on `localhost`. This is what every reference project ships.

**Profile B — Native core + Docker glue (satisfies "containerize where practical"):**
Same native audio/STT/injection/Ollama, **plus** a `docker-compose` stack for the orchestrator, dictionary/history API, and web dashboard. These containers are CPU-only, hold no audio, and reach Ollama on the host via `host.docker.internal:11434`. This is the honest maximum for Docker on a Mac given no Metal/mic passthrough.

Ship Profile A first (Phases 1–5); layer Profile B in Phase 6 for users who want the containerized services.

---

## 8. Key risks & open questions (from research)

1. **Latency of the full loop is unmeasured for this exact stack.** whisper.cpp Metal is ~10× real-time and Parakeet faster still, but end-to-end (capture → STT → Ollama → paste) needs a real benchmark. Mitigate with two-tier STT + length-gated LLM. *(Open Q #1)*
2. **Best cleanup model is unproven.** `gemma3:4b` vs `qwen2.5:7b` vs `phi` — quality-vs-latency tradeoff must be A/B tested on real dictation. *(Open Q #2)*
3. **True streaming STT is not solved locally.** We ship chunked-partials; genuine token-level streaming is future work. *(Open Q #3)*
4. **Docker adds no benefit on the audio path and can only host glue.** Don't over-invest in containers on a Mac. *(Open Q #4)*
5. **Permission mapping is loosely documented.** Request all three, degrade gracefully, follow parakey's onboarding.
6. Wispr's *exact* cloud models are undisclosed (reviews only "reportedly" cite fine-tuned Llama) — we're matching behavior, not internals.

---

## 9. First actions

1. Install prereqs: `brew install ollama`, `ollama pull gemma3:4b`, build/get whisper.cpp with Metal, install Hammerspoon (spike only).
2. Do **Phase 0 spike** to feel the latency and confirm all three permissions on this machine.
3. Decide Tauri vs Swift based on how much dashboard/settings UI we want.
4. Start Phase 1.

*See `RESEARCH-NOTES.md` in this folder for the full cited research findings, sources, and refuted claims.*
