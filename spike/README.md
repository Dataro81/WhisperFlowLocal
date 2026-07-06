# Phase 0 spike

Proves the whole loop (hotkey → mic → whisper.cpp → Ollama → paste) with near-zero code,
per `../PLAN.md` §6 Phase 0. Latency numbers live in `../BENCHMARKS.md`.

## Pieces

- `benchmark.sh` — measures STT + LLM latency on synthesized speech (`audio/*.wav`,
  generated with macOS `say`). Runs with **no permissions needed**. Re-run any time:
  `./benchmark.sh [ollama-model]`.
- `hammerspoon-init.lua` — the live push-to-talk loop. **Needs a human**: grant
  Hammerspoon Microphone + Accessibility + Input Monitoring, then hold RIGHT-⌘, speak,
  release.

## Running the live spike (user steps)

1. `brew install whisper-cpp sox hammerspoon ollama` and `ollama pull gemma3:4b`
   (already done on this machine 2026-07-06).
2. Append to `~/.hammerspoon/init.lua`:
   `dofile("/Users/chao.gan/Code/HealthCatalyst/central_ai_workspace/Repos/FlowLocal/spike/hammerspoon-init.lua")`
3. Open Hammerspoon.app; when macOS prompts, grant **Accessibility**, **Input Monitoring**,
   and **Microphone** (System Settings → Privacy & Security if the prompts don't appear).
4. Focus any text field, hold **RIGHT-⌘**, speak, release. Cleaned text pastes at the cursor.
   Timings print to the Hammerspoon console (`[flowlocal-spike] …`).

## What the spike already proved without the user

- whisper.cpp runs Metal-accelerated on this M4; both models transcribe cleanly.
- Ollama `gemma3:4b` cleanup works and strips fillers; ~1.3–1.6 s per pass warm.
- The >50-char length gate keeps short utterances fast.
- See `../BENCHMARKS.md` for the numbers and the sub-2s analysis.
