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

> **Methodology note (Fix round 1):** The original A/B run used clip-outer/model-inner
> iteration, so every measurement included Ollama model-reload overhead (~2-3 s cold).
> The table below is relabelled "includes model-swap overhead — not steady-state".
> The fixed script (model-outer/clip-inner with one warm-up call per model) produces
> the corrected warm numbers in the "Warm A/B results" table that follows.

### Latency (ms) by clip and model — original run (includes model-swap overhead, not steady-state)

| Clip | Audio | Raw transcript (chars) | gemma3:4b | qwen2.5:7b-instruct | phi |
|---|---|---|---|---|---|
| short | 0.9 s | "Yes, send it." (14 ch) | — gate | — gate | — gate |
| onesentence | 3.3 s | 73 ch | 6190 ms | 7763 ms | ❌ empty |
| rambly | 11.2 s | 155 ch | 7902 ms | **1951 ms** | ❌ empty |
| list | 12.5 s | 177 ch | 2628 ms | 10 063 ms | ❌ empty |

`—gate` = length ≤ 50 chars, no LLM call made (correct per production code).

### Warm A/B results — fixed methodology (model-outer/clip-inner, one warm-up per model)

**Script re-run:** `./spike/ab-cleanup.sh` — 2026-07-07, Apple M4

| Clip | gemma3:4b (warm) | qwen2.5:7b-instruct (warm) | phi |
|---|---|---|---|
| short | — gate | — gate | [ABI hard-fail — see phi note] |
| onesentence | 1722 ms | 1176 ms | — |
| rambly | 2077 ms | 1826 ms | — |
| list | 2570 ms | 2521 ms | — |

### Quality verdict (human review of outputs)

**phi (phi:latest, Phi-2 Q4_0):** Hard-fails to initialize under Ollama 0.31.1 —
`K cache type q8_0 block size 32 does not divide n_embd_head_k=80` (llama.cpp ABI
incompatibility). No prompt-format change can fix this. **Eliminated.** If a
Phi-family model is wanted, try `phi3` or `phi4-mini`.

**gemma3:4b vs qwen2.5:7b-instruct — per clip:**

| Clip | gemma3:4b output | qwen2.5:7b-instruct output | Winner |
|---|---|---|---|
| onesentence | Unchanged — correct (nothing to clean) | Unchanged — correct | Tie |
| rambly | Removed "like", "you know"; dropped opening "So" | Removed "like", "you know"; kept "So" | Tie (style preference) |
| list | All items as prose, "And" removed from fourth item; correct content preservation | Formatted as **numbered list** per rule 5; perfect structure | qwen2 |

**gemma3:4b:** Consistent quality, low warm-latency variance (1.7–2.6 s warm; the original run's 2.6–7.9 s spread included model-swap overhead). Does NOT auto-format spoken lists as numbered lists (emits prose). Content preservation is solid.

**qwen2.5:7b-instruct:** Better list formatting (correct rule 5 application). Warm latency 1.2–2.5 s — competitive; the original run's "1.9 s vs 10 s" swing was model-swap overhead, not steady-state behaviour.

### Recommended default: `gemma3:4b` (unchanged)

- `phi` is a non-starter.
- `qwen2.5:7b-instruct` has better list formatting and competitive warm latency (the original 10 s tail was swap overhead); it stays non-default for v1 — larger resident footprint (7B vs 4B) and gemma3:4b's more consistent output style. Worth revisiting for list-heavy dictation.
- `gemma3:4b` provides the most consistent quality-vs-latency tradeoff.

**Settings default unchanged** — `gemma3:4b` remains the Ollama cleanup model default in `settings.rs`.

### Latency note — Phase 2 original run vs warm steady-state

Phase 0 showed 1 314 ms for onesentence with gemma3:4b; the original Phase 2 run
showed 6 190 ms for the same clip. Two causes:

1. **Prompt length**: `DEFAULT_SYSTEM_PROMPT` in `cleanup.rs` is ~600 chars vs the
   ~120-char prompt used in Phase 0.
2. **Model-swap overhead (methodology flaw)**: the original script interleaved models
   per clip; Ollama's `keep_alive` only keeps the *last* model warm, so most
   measurements included a 2-3 s model-reload.

Reviewer's live evidence (3 consecutive identical gemma3:4b calls, production prompt):
cold 6767 ms → warm 1089 ms / 1087 ms. A follow-up probe reproduced this
(1052 / 1014 ms) but showed `prompt_eval = 343 tok / ~105 ms` on the repeats —
i.e. a **full KV-cache hit from repeating the identical prompt**, which no real
dictation gets (every dictation is a novel transcript).

Probe with **novel** one-sentence transcripts (production-representative, warm model):
1762 / 1618 / 1661 ms, with `prompt_eval ≈ 820 ms` (full re-eval of the ~344-token
prompt) + generation ≈ 440–570 ms. This matches the fixed A/B re-run above
(onesentence 1722 ms). Two warm regimes therefore exist:

| Regime | Cleanup latency | When it applies |
|---|---|---|
| Warm + full KV-cache hit | ~1.0–1.1 s | Identical repeated prompt only (benchmark artifact) |
| Warm + novel transcript | ~1.6–1.8 s (one sentence) → ~2.6 s (list) | Every production dictation |

### Updated sub-2 s analysis — corrected warm numbers

| Leg | Best case (KV-cached) | Typical (novel transcript) | Source |
|---|---|---|---|
| STT large-v3-turbo (final, warm) | ~476 ms | ~476 ms | Phase 1 integration timing |
| Cleanup gemma3:4b (warm, full prompt) | ~1 090 ms | ~1 700 ms (one sentence) | Live evidence / fixed A/B + probe |
| Inject | ~80 ms | ~80 ms | Clipboard + Cmd+V |
| **Total cleaned path** | **~1.65 s** | **~2.2–2.3 s** | |

**Assessment:** The original Phase 2 conclusion ("cleanup costs 2.6–7.9 s; sub-2 s
target far out of reach") was based on model-swap-contaminated numbers and is
**retracted** — a single warm model removes that penalty entirely. With warm
gemma3:4b (`keep_alive`), a one-sentence cleaned dictation lands at **~2.2 s** —
marginally over the 2 s target; the best-case ~1.65 s is reached only when the
prompt is KV-cached (not the production case). The raw path (≤50 chars, length
gate) remains well under 600 ms.

Levers to close the remaining ~0.2–0.3 s gap (Phase 3+):
1. Shorten `DEFAULT_SYSTEM_PROMPT` — prompt-eval of the ~344-token prompt costs
   ~820 ms; halving the prompt saves ~400 ms and alone brings the typical path
   under 2 s.
2. Ollama prefix caching of the constant system prompt (not observed to engage on
   0.31.1 with novel suffixes — re-test on upgrade).
3. The partials overlay already gives sub-1 s perceived feedback while the final
   cleaned text lands.

## I2 list-formatting re-verify — 2026-07-07

`DEFAULT_SYSTEM_PROMPT` rule 5 was strengthened with an explicit one-shot example:
> input: "first do X second do Y third do Z" → output: "1. Do X\n2. Do Y\n3. Do Z"

Live re-verify with `gemma3:4b` (2 runs, list transcript — same clip as Phase 2 A/B):

```
Transcript: "Here's what we need to do. First, update the deployment script.
Second, test it on staging. Third, roll it out to production.
And fourth, monitor the error rates for 24 hours."
```

Run 1 output:
```
Here's what we need to do. First, update the deployment script.
Second, test it on staging.
Third, roll it out to production.
And fourth, monitor the error rates for 24 hours.
```

Run 2 output: identical.

**Result: PARTIAL IMPROVEMENT.**
- Before fix: all items on one line (pure prose).
- After fix: each item on its own line (newline-separated, structured).
- Still uses "First/Second/Third/And fourth" ordinals rather than "1./2./3./4." numbers.
- The preamble sentence "Here's what we need to do." is preserved (preamble-drop bug fixed).

The one-shot example improved line separation but did not convert ordinal words to numbers.
The updated DEFAULT_SYSTEM_PROMPT is **kept** (newline-separation is a genuine improvement).

**Full numbered-list formatting (1./2./3./4.) requires `qwen2.5:7b-instruct`** — one settings
change away (Settings → Ollama model → `qwen2.5:7b-instruct`), same warm latency profile.

## Partial ticker join latency (I3 fix — 2026-07-07)

Before fix: the tick loop slept 1 000 ms per iteration; `on_press_end`'s ticker join added
avg ~500 ms / worst-case ~1 000 ms to the final pipeline path.

After fix: sleep split into 20×50 ms slices, each checking `stop_flag`.
Join latency after `stop_flag.store(true)`: **≤ 50 ms** (bounded, not avg).
Tick cadence unchanged at ~1 s between inferences.

| Stage | Before | After |
|---|---|---|
| Ticker join (on_press_end) | avg 500 ms / worst 1 000 ms | ≤ 50 ms |

## Phase 4 — Command Mode (Task 6.1)

**Machine:** Apple M4 · **Date:** 2026-07-07 · **Ollama 0.31.1** · model: `gemma3:4b`
**Test:** `cargo test -- --ignored live_ollama_command_mode_rewrite --nocapture`

| Test case | Instruction | Selection | action | payload | Latency |
|---|---|---|---|---|---|
| Rewrite (live #[ignore]) | "make this more professional" | "i think we shuld go ahead with teh plan" | Rewrite | "I recommend proceeding with the plan." | **6116 ms** |

**Notes:**
- Latency includes a cold Ollama model-load for `gemma3:4b` (≈ 2–3 s overhead on first call after idle).
- Warm steady-state Command Mode round-trip expected: **~2–3 s** (similar to the cleanup pass, same model, slightly longer system prompt).
- JSON schema structured output via Ollama `format` field — model reliably returned valid JSON matching the schema on first attempt.
- `stream: false`, 30 s timeout; no dictionary.apply, no cleanup pass (raw STT → instruction).
