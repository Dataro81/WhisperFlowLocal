#!/bin/bash
# Phase 0 spike benchmark: measure STT (whisper.cpp Metal) and LLM-cleanup (Ollama)
# latency on this machine, per PLAN.md §6 Phase 0 and GOAL-PROMPT execution order.
#
# Usage: ./benchmark.sh [ollama_model]   (default gemma3:4b)
set -euo pipefail

cd "$(dirname "$0")"
MODELS_DIR="../models"
OLLAMA_MODEL="${1:-gemma3:4b}"
OLLAMA_URL="http://localhost:11434/api/generate"

CLEANUP_PROMPT='You clean up dictated text. Remove filler words (um, uh, like, you know), fix grammar and punctuation, and format lists as numbered or bulleted lists when the speaker is enumerating items. Preserve the speaker'"'"'s meaning and wording otherwise. Output ONLY the cleaned text, no commentary.'

millis() { python3 -c 'import time; print(int(time.time()*1000))'; }

stt() { # stt <model_file> <wav> -> transcript on stdout, latency_ms on fd 3
  local t0 t1
  t0=$(millis)
  local out
  out=$(whisper-cli -m "$MODELS_DIR/$1" -f "audio/$2" --no-prints --no-timestamps 2>/dev/null)
  t1=$(millis)
  echo "$((t1 - t0))" >&3
  echo "$out" | tr -d '\n' | sed 's/^ *//; s/ *$//'
}

llm() { # llm <text> -> cleaned text on stdout, latency_ms on fd 3
  local t0 t1 resp
  t0=$(millis)
  resp=$(curl -s "$OLLAMA_URL" -d "$(python3 -c '
import json, sys
print(json.dumps({
  "model": sys.argv[1],
  "system": sys.argv[2],
  "prompt": sys.argv[3],
  "stream": False,
  "options": {"temperature": 0.1},
}))' "$OLLAMA_MODEL" "$CLEANUP_PROMPT" "$1")")
  t1=$(millis)
  echo "$((t1 - t0))" >&3
  echo "$resp" | python3 -c 'import json,sys; print(json.load(sys.stdin)["response"].strip())'
}

echo "# Benchmark run — $(sysctl -n machdep.cpu.brand_string), $(sw_vers -productVersion), ollama model: $OLLAMA_MODEL"
echo

for wav in short.wav onesentence.wav rambly.wav list.wav; do
  dur=$(python3 -c "import wave; w=wave.open('audio/$wav'); print(round(w.getnframes()/w.getframerate(),1))")
  echo "## $wav (${dur}s audio)"
  for m in ggml-base.en.bin ggml-large-v3-turbo.bin; do
    [ -f "$MODELS_DIR/$m" ] || { echo "- $m: MISSING, skipped"; continue; }
    exec 3>/tmp/stt_ms.$$
    txt=$(stt "$m" "$wav" 3>/tmp/stt_ms.$$)
    ms=$(cat /tmp/stt_ms.$$)
    echo "- STT $m: ${ms} ms → \"$txt\""
    # LLM pass only for the big model's transcript, and only >50 chars (the length gate)
    if [ "$m" = "ggml-large-v3-turbo.bin" ]; then
      if [ "${#txt}" -gt 50 ]; then
        cleaned=$(llm "$txt" 3>/tmp/llm_ms.$$)
        lms=$(cat /tmp/llm_ms.$$)
        echo "- LLM cleanup ($OLLAMA_MODEL): ${lms} ms → \"$cleaned\""
        echo "- **end-to-end (STT+LLM): $((ms + lms)) ms**"
      else
        echo "- LLM cleanup: skipped (≤50 chars, length gate) — **end-to-end: ${ms} ms**"
      fi
    fi
  done
  echo
done
rm -f /tmp/stt_ms.$$ /tmp/llm_ms.$$
