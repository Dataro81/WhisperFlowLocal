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

## Phase 2 cleanup-model A/B — pending

`gemma3:4b` vs `qwen2.5:7b-instruct` vs `phi` on real dictations — to be recorded here during Phase 2.
