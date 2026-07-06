-- FlowLocal Phase 0 spike (PLAN.md §6 Phase 0)
-- Hold RIGHT-⌘ → record mic → whisper.cpp → Ollama cleanup (>50 chars) → paste at cursor.
--
-- Install: append `dofile("<abs path to this file>")` to ~/.hammerspoon/init.lua,
-- open Hammerspoon, grant it Accessibility + Input Monitoring + Microphone when prompted.
--
-- Prereqs: brew install whisper-cpp sox; ollama serve with gemma3:4b pulled;
-- models in ../models relative to this file.

local SPIKE_DIR = debug.getinfo(1, "S").source:match("@(.*/)") or "./"
local MODEL = SPIKE_DIR .. "../models/ggml-large-v3-turbo.bin"
local WAV = "/tmp/flowlocal-spike.wav"
local OLLAMA_MODEL = "gemma3:4b"
local CLEANUP_PROMPT = "You clean up dictated text. Remove filler words (um, uh, like, you know), "
  .. "fix grammar and punctuation, and format lists when the speaker enumerates items. "
  .. "Preserve meaning and wording otherwise. Output ONLY the cleaned text."

local recorder = nil
local t0 = nil

local function log(msg) print("[flowlocal-spike] " .. msg) end

local function paste(text)
  local prior = hs.pasteboard.getContents()
  hs.pasteboard.setContents(text)
  hs.eventtap.keyStroke({ "cmd" }, "v")
  -- restore prior clipboard after the paste lands
  hs.timer.doAfter(0.3, function()
    if prior then hs.pasteboard.setContents(prior) end
  end)
end

local function cleanup(raw, sttMs)
  if #raw <= 50 then
    log(("length gate: pasting raw (%d chars), STT %d ms"):format(#raw, sttMs))
    paste(raw)
    return
  end
  local tLlm = hs.timer.absoluteTime()
  local body = hs.json.encode({
    model = OLLAMA_MODEL,
    system = CLEANUP_PROMPT,
    prompt = raw,
    stream = false,
    options = { temperature = 0.1 },
  })
  hs.http.asyncPost("http://localhost:11434/api/generate", body,
    { ["Content-Type"] = "application/json" },
    function(status, respBody)
      local llmMs = math.floor((hs.timer.absoluteTime() - tLlm) / 1e6)
      if status == 200 then
        local ok, resp = pcall(hs.json.decode, respBody)
        local text = ok and resp and resp.response
        if text and #text > 0 then
          text = text:gsub("^%s+", ""):gsub("%s+$", "")
          log(("STT %d ms + LLM %d ms = %d ms end-to-end"):format(sttMs, llmMs, sttMs + llmMs))
          paste(text)
          return
        end
      end
      log("Ollama failed (status " .. tostring(status) .. "), pasting raw transcript")
      paste(raw)
    end)
end

local function transcribe()
  local tStt = hs.timer.absoluteTime()
  hs.task.new("/opt/homebrew/bin/whisper-cli",
    function(exitCode, stdOut, stdErr)
      local sttMs = math.floor((hs.timer.absoluteTime() - tStt) / 1e6)
      if exitCode ~= 0 then
        log("whisper-cli failed: " .. (stdErr or ""))
        return
      end
      local raw = stdOut:gsub("\n", " "):gsub("^%s+", ""):gsub("%s+$", "")
      if #raw == 0 then
        log("empty transcript, nothing to paste")
        return
      end
      cleanup(raw, sttMs)
    end,
    { "-m", MODEL, "-f", WAV, "--no-prints", "--no-timestamps" }):start()
end

local function startRecording()
  t0 = hs.timer.absoluteTime()
  os.remove(WAV)
  -- sox `rec`: 16 kHz mono 16-bit, matches whisper.cpp input contract
  recorder = hs.task.new("/opt/homebrew/bin/rec", nil,
    { "-q", "-r", "16000", "-c", "1", "-b", "16", WAV })
  recorder:start()
  log("recording…")
end

local function stopRecording()
  if not recorder then return end
  recorder:terminate()
  recorder = nil
  local heldMs = math.floor((hs.timer.absoluteTime() - t0) / 1e6)
  log(("recorded %d ms, transcribing…"):format(heldMs))
  -- brief delay so sox flushes the WAV header on SIGTERM
  hs.timer.doAfter(0.15, transcribe)
end

-- push-to-talk on RIGHT-⌘ (keycode 54): down = record, up = transcribe+paste
flowlocalTap = hs.eventtap.new({ hs.eventtap.event.types.flagsChanged }, function(e)
  if e:getKeyCode() ~= 54 then return false end
  if e:getFlags().cmd then startRecording() else stopRecording() end
  return false
end)
flowlocalTap:start()
log("loaded — hold RIGHT-⌘ and speak, release to paste")
