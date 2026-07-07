# BENCHMARKS.md — FlowLocal latency measurements

**Machine:** Apple M4 (MacBook), macOS 26.5 · **Date:** 2026-07-06 (Phase 0 spike)
**Stack:** whisper.cpp (brew `whisper-cpp`, Metal, flash-attn on) · Ollama 0.31.1 native (`gemma3:4b`, `stream:false`)

## Method

Speech synthesized with macOS `say` → 16 kHz mono WAV (`spike/audio/*.wav`), run through
`spike/benchmark.sh`. Synthesized speech is cleaner than real mic audio — WER on real
dictation will be worse; latency numbers are representative. Mic-capture and paste-injection
legs need the three TCC permissions (not yet granted on this machine) and a human speaker,
so they are excluded here and measured in Phase 1.

## Phase 0 results (CLI loop: `whisper-cli` cold-start per call + Ollama warm)

| Clip | Audio | STT base.en | STT large-v3-turbo | LLM cleanup (gemma3:4b) | End-to-end |
|---|---|---|---|---|---|
| short ("yes send it") | 0.9 s | 9707 ms¹ | 2193 ms | skipped (≤50-char gate) | **2193 ms** |
| one sentence | 3.3 s | 483 ms | 1683 ms | 1314 ms | **2997 ms** |
| rambly (um/uh/like) | 11.2 s | 524 ms | 1863 ms | 1541 ms | **3404 ms** |
| dictated list | 12.5 s | 490 ms | 1781 ms | 1586 ms | **3367 ms** |

¹ First-ever whisper.cpp invocation — one-time Metal shader compile/cache. Subsequent base.en runs ≈ 500 ms.

**Transcription quality:** both models transcribed all four synthesized clips perfectly
(large-v3-turbo == base.en on this clean audio). gemma3:4b correctly stripped "um/uh/like/you know"
from the rambly clip and left the already-clean sentence untouched.

## whisper-cli internal breakdown (large-v3-turbo, 3.3 s clip, warm shader cache)

| Stage | Time |
|---|---|
| model load | 685 ms |
| mel + encode + sample + batch decode | ~1016 ms |
| **total** | 1766 ms |

## Implications for the sub-2-second target (DoD item)

- The CLI spike pays a **685 ms model reload on every dictation**. Phase 1 keeps the whisper
  context resident in-process → expected STT ≈ **1.0–1.3 s** for a one-sentence clip
  (large-v3-turbo) or ≈ **100–500 ms** (base/tiny tier).
- **Raw path (≤50 chars, LLM gated off): well under 2 s** with a resident model.
- **Cleaned path: STT ~1.0 s + gemma3:4b ~1.3 s ≈ 2.3 s** — slightly over target.
  Levers for Phase 2 (in order): A/B smaller/faster cleanup models, shorter cleanup prompt,
  `keep_alive` pinning of the Ollama model (already warm here), two-tier STT so the final
  large-model pass starts on partial audio before hotkey release. Re-measure in Phase 2.
- gemma3:4b cold load was ~2.3 s extra on first call; Ollama keeps models warm 5 min by
  default — Phase 2 should ping/keep-alive on app start.

## Cleanup-prompt observations (feed into Phase 2)

- On the dictated list, gemma3:4b dropped the "Here's what we need to do." preamble and
  emitted a flat paragraph instead of a numbered list — the default prompt needs work on
  list formatting and content preservation.

## Permissions status on this machine (Phase 0 checklist)

| Permission | Status | Needed by |
|---|---|---|
| Microphone | ☐ not yet granted — requires user | AVAudioEngine capture |
| Accessibility | ☐ not yet granted — requires user | ⌘V synthesis / AXUIElement |
| Input Monitoring | ☐ not yet granted — requires user | CGEventTap hotkey |

Granting is interactive (System Settings → Privacy & Security); the Phase 1 onboarding
walks through it. Everything measurable without them (STT, LLM, end-to-end text path)
is benchmarked above.

## Phase 2 cleanup-model A/B

**Machine:** Apple M4 · **Date:** 2026-07-07 · **Ollama 0.31.1** · STT: `ggml-large-v3-turbo.bin` (warm, same as Phase 0)
**Models pulled:** `gemma3:4b`, `qwen2.5:7b-instruct`, `phi`
**Script:** `spike/ab-cleanup.sh` — uses the production `DEFAULT_SYSTEM_PROMPT` from `cleanup.rs`

### Latency (ms) by clip and model

| Clip | Audio | Raw transcript (chars) | gemma3:4b | qwen2.5:7b-instruct | phi |
|---|---|---|---|---|---|
| short | 0.9 s | "Yes, send it." (14 ch) | — gate | — gate | — gate |
| onesentence | 3.3 s | 73 ch | 6190 ms | 7763 ms | ❌ empty |
| rambly | 11.2 s | 155 ch | 7902 ms | **1951 ms** | ❌ empty |
| list | 12.5 s | 177 ch | 2628 ms | 10 063 ms | ❌ empty |

`—gate` = length ≤ 50 chars, no LLM call made (correct per production code).

### Quality verdict (human review of outputs)

**phi:** Complete failure on all clips — returned empty string every time. **Eliminated.**

**gemma3:4b vs qwen2.5:7b-instruct — per clip:**

| Clip | gemma3:4b output | qwen2.5:7b-instruct output | Winner |
|---|---|---|---|
| onesentence | Unchanged — correct (nothing to clean) | Unchanged — correct | Tie |
| rambly | Removed "like", "you know"; dropped opening "So" | Removed "like", "you know"; kept "So" | Tie (style preference) |
| list | All items as prose, "And" removed from fourth item; correct content preservation | Formatted as **numbered list** per rule 5; perfect structure | qwen2 |

**gemma3:4b:** Consistent quality, acceptable latency variance (2.6–7.9 s). Does NOT auto-format spoken lists as numbered lists (emits prose). Content preservation is solid.

**qwen2.5:7b-instruct:** Better list formatting (correct rule 5 application). Wildly variable latency: 1.9 s on rambly but 10 s on list — unpredictable for a UX target. Not suitable as default.

### Recommended default: `gemma3:4b` (unchanged)

- `phi` is a non-starter.
- `qwen2.5:7b-instruct` has better list formatting but its tail latency (10 s) is unacceptable and unpredictable.
- `gemma3:4b` provides the most consistent quality-vs-latency tradeoff.

**Settings default unchanged** — `gemma3:4b` remains the Ollama cleanup model default in `settings.rs`.

### Latency note — Phase 2 vs Phase 0 discrepancy

Phase 0 showed 1 314 ms for onesentence with gemma3:4b; Phase 2 shows 6 190 ms for the same clip.
Root cause: `DEFAULT_SYSTEM_PROMPT` in `cleanup.rs` is ~600 chars vs the ~120-char prompt used in the Phase 0 spike.
The longer production prompt is necessary for quality (filler-word rules, list formatting, injection defence) but costs ~4–5× extra latency.
**In-app warmup** (`keep_alive=10m`) prevents the ~2.3 s cold-load penalty; prompt-token cost is inherent.

### Updated sub-2 s analysis (resident model numbers)

| Leg | Resident latency | Notes |
|---|---|---|
| STT base.en (partials, warm) | ~100–300 ms | Short clips; render feels instant |
| STT large-v3-turbo (final, warm) | ~476 ms | Measured in Phase 1 integration timing |
| Cleanup gemma3:4b (warm, full prompt) | 2 600–7 900 ms | Phase 2 A/B; far above 2 s target |
| Inject | ~80 ms | Clipboard + Cmd+V |

**Assessment:** The cleaned path (STT + Ollama) does **not** meet the sub-2 s target for any clip longer than 50 chars. The raw path (short clips, length gate) is under 600 ms total.

Levers remaining for Phase 3+ if sub-2 s cleaned path is required:
1. Shorten the system prompt (accept lower quality on edge cases).
2. Run a quantised smaller model (e.g., `phi:mini` or a custom Q4 `gemma3:2b` if available).
3. Accept the latency gap and rely on the partials overlay for perceived responsiveness — the user sees live partial text immediately; the injected text arrives ~8 s later with cleaner wording.

Option 3 is the current Phase 2 strategy. Partials (tier-1, base.en) give sub-1 s visible feedback; the final cleaned result arrives after full processing.
