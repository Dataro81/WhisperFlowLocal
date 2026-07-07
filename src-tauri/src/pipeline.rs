//! Dictation pipeline state machine.
//!
//! ## State machine
//!
//! ```text
//! Idle ──[PressStart]──▶ Recording ──[PressEnd]──▶ Processing ──[done]──▶ Idle
//! ```
//!
//! Illegal-transition safety (all silently ignored):
//! - **Double-press**: `PressStart` while `Recording` or `Processing`.
//! - **Release-without-press**: `PressEnd` while `Idle`.
//! - **Press-while-processing**: `PressStart` while `Processing`.
//! - **Release-while-processing**: `PressEnd` while `Processing`.
//!
//! ## Events
//!
//! `flowlocal://state` (payload: `"idle" | "recording" | "processing"`) and
//! `flowlocal://transcript` (payload: transcribed string) per ARCHITECTURE.md.
//!
//! ## Testability
//!
//! [`PipelineStateMachine`] is pure logic (no I/O, no `AppHandle`).
//! [`Pipeline`] wraps it with I/O (audio/STT/inject) on macOS.

use serde::Serialize;

/// Payload for the `flowlocal://transcript` event (ARCHITECTURE.md binding).
#[derive(Debug, Clone, Serialize)]
pub struct TranscriptEvent {
    /// Raw STT output before LLM cleanup.
    pub raw: String,
    /// Text after cleanup (equals `raw` when cleanup is skipped or fails).
    /// For Command Mode, contains the command payload (produced text).
    pub cleaned: String,
    /// Milliseconds spent recording audio.
    pub record_ms: u128,
    /// Milliseconds spent on STT inference.
    pub stt_ms: u128,
    /// Milliseconds spent on LLM cleanup (0 when cleanup is disabled or skipped).
    /// For Command Mode, contains command round-trip latency.
    pub cleanup_ms: u128,
    /// Bundle ID of the frontmost app at hotkey press time.
    /// `None` when detection was unavailable (non-macOS or NSWorkspace returned nil).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bundle_id: Option<String>,
    /// App category string derived from `bundle_id` via `context::categorize`.
    /// One of: `"Email"`, `"WorkChat"`, `"PersonalChat"`, `"Code"`, `"Other"`.
    pub category: String,
    /// Error message for failed Command Mode operations.
    /// `None` on success or when this is a Dictation-mode transcript.
    /// NEVER inject error text — surface via tray tooltip and this field only.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

// ── State ─────────────────────────────────────────────────────────────────────

/// Pipeline states — used as `flowlocal://state` event payload.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum PipelineState {
    Idle,
    Recording,
    Processing,
}

// ── Pure state machine ────────────────────────────────────────────────────────

/// Pure state machine for dictation pipeline transitions.
/// No I/O, no `AppHandle`. Fully unit-testable without TCC or hardware.
#[derive(Debug)]
pub struct PipelineStateMachine {
    state: PipelineState,
    record_start: Option<std::time::Instant>,
}

impl Default for PipelineStateMachine {
    fn default() -> Self {
        Self::new()
    }
}

impl PipelineStateMachine {
    pub fn new() -> Self {
        Self {
            state: PipelineState::Idle,
            record_start: None,
        }
    }

    /// Current state.
    pub fn state(&self) -> PipelineState {
        self.state
    }

    /// Handle a hotkey press-start event.
    ///
    /// `Idle` → `Recording`: returns `Some(Recording)`.
    /// Any other state: ignored, returns `None`.
    pub fn on_press_start(&mut self) -> Option<PipelineState> {
        match self.state {
            PipelineState::Idle => {
                self.state = PipelineState::Recording;
                self.record_start = Some(std::time::Instant::now());
                log::info!("[pipeline] Idle → Recording");
                Some(PipelineState::Recording)
            }
            PipelineState::Recording => {
                log::warn!("[pipeline] double-press ignored (already Recording)");
                None
            }
            PipelineState::Processing => {
                log::warn!("[pipeline] press ignored (Processing in progress)");
                None
            }
        }
    }

    /// Handle a hotkey press-end event.
    ///
    /// `Recording` → `Processing`: returns `Some((Processing, record_ms))`.
    /// Any other state: ignored, returns `None`.
    pub fn on_press_end(&mut self) -> Option<(PipelineState, u128)> {
        match self.state {
            PipelineState::Recording => {
                let record_ms = self
                    .record_start
                    .take()
                    .map(|t| t.elapsed().as_millis())
                    .unwrap_or(0);
                self.state = PipelineState::Processing;
                log::info!("[pipeline] Recording → Processing (record_ms={record_ms})");
                Some((PipelineState::Processing, record_ms))
            }
            PipelineState::Idle => {
                log::warn!("[pipeline] release-without-press ignored (Idle)");
                None
            }
            PipelineState::Processing => {
                log::warn!("[pipeline] release ignored (already Processing)");
                None
            }
        }
    }

    /// Transition back to `Idle` after processing completes.
    pub fn finish_processing(&mut self) {
        log::info!("[pipeline] Processing → Idle");
        self.state = PipelineState::Idle;
    }
}

// ── Full pipeline (macOS I/O) ─────────────────────────────────────────────────

#[cfg(target_os = "macos")]
pub use macos_pipeline::Pipeline;

#[cfg(target_os = "macos")]
mod macos_pipeline {
    use super::{PipelineStateMachine, TranscriptEvent};
    use crate::{audio::AudioCapture, cleanup, command_mode, context, dictionary, inject, set_tray_state, settings, stt, TrayState};
    use crate::hotkey::HotkeyMode;
    use std::sync::{
        atomic::{AtomicBool, AtomicUsize, Ordering},
        Arc, Mutex,
    };
    use tauri::{AppHandle, Emitter, Manager};

    // ── Partial tick ──────────────────────────────────────────────────────────

    /// RAII guard: clears `busy` on drop so a panic in the tick body
    /// cannot permanently poison the busy flag.
    struct BusyClearGuard(Arc<AtomicBool>);
    impl Drop for BusyClearGuard {
        fn drop(&mut self) {
            self.0.store(false, Ordering::Release);
        }
    }

    /// Manages the background partial-STT tick loop for one recording session.
    ///
    /// Spawned on `on_press_start` (when `partials_enabled`), stopped on
    /// `on_press_end`.  The thread exits when `stop_flag` is set; in-flight
    /// inference finishes naturally but its result is discarded.
    struct PartialTicker {
        stop_flag: Arc<AtomicBool>,
        thread: std::thread::JoinHandle<()>,
    }

    impl PartialTicker {
        /// Spawn the tick loop.
        ///
        /// - Sleeps ~1 s between ticks.
        /// - Skips a tick if the previous partial inference is still running.
        /// - Takes a non-destructive `snapshot()` of the audio buffer each tick.
        /// - Emits `flowlocal://partial` via the `AppHandle`.
        fn start(
            app: AppHandle,
            capture: Arc<Mutex<Option<AudioCapture>>>,
            model_path: String,
        ) -> Self {
            let stop_flag = Arc::new(AtomicBool::new(false));
            let busy_flag = Arc::new(AtomicBool::new(false));
            let stop = Arc::clone(&stop_flag);
            let busy = Arc::clone(&busy_flag);

            let thread = std::thread::Builder::new()
                .name("flowlocal-partial-tick".into())
                .spawn(move || {
                    loop {
                        // Sleep in 50 ms slices so stop_flag is checked promptly.
                        // The effective tick cadence remains ~1 s between inferences.
                        // Join latency after stop_flag.store(true) is ≤ 50 ms
                        // (was avg ~500 ms / worst ~1 s with the previous 1 s sleep).
                        let mut slept_ms = 0u64;
                        while slept_ms < 1_000 {
                            std::thread::sleep(std::time::Duration::from_millis(50));
                            slept_ms += 50;
                            if stop.load(Ordering::Relaxed) {
                                break;
                            }
                        }

                        if stop.load(Ordering::Relaxed) {
                            break;
                        }

                        // Skip-if-busy: never queue partial inferences.
                        if busy
                            .compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed)
                            .is_err()
                        {
                            log::debug!("[partial] tick skip-if-busy");
                            continue;
                        }

                        // Drop guard: clears busy on scope exit (normal or panic), preventing flag poisoning.
                        let _busy_guard = BusyClearGuard(Arc::clone(&busy));

                        // Snapshot the accumulating buffer (non-destructive).
                        let pcm = {
                            let guard =
                                capture.lock().unwrap_or_else(|e| e.into_inner());
                            guard.as_ref().and_then(|cap| cap.snapshot().ok())
                        };

                        if let Some(pcm) = pcm {
                            // Use the second resident STT engine (base.en).
                            let partial_stt =
                                app.state::<stt::PartialSttState>();
                            match partial_stt.transcribe(&pcm, &model_path) {
                                Ok(text) if !text.is_empty() => {
                                    // Discard if recording was released while running.
                                    if !stop.load(Ordering::Relaxed) {
                                        emit_partial(&app, &text);
                                    }
                                }
                                Ok(_) => {} // empty transcript — normal for short clips
                                Err(e) => {
                                    log::warn!("[partial] STT error: {e}");
                                }
                            }
                        }

                        if stop.load(Ordering::Relaxed) { break; }
                    }
                    log::debug!("[partial] tick thread exiting");
                })
                .expect("spawn partial tick thread");

            PartialTicker { stop_flag, thread }
        }

        /// Signals the tick thread to stop and joins it. After this returns, no partial
        /// inference is in flight on the Metal device. Safe to start final STT.
        /// Join latency is ≤ 50 ms (the slice size of the sliced sleep loop).
        fn stop(self) {
            self.stop_flag.store(true, Ordering::Relaxed);
            if let Err(e) = self.thread.join() {
                log::warn!("[partial] ticker thread join error: {e:?}");
            }
        }
    }

    /// Full dictation pipeline for macOS.
    ///
    /// Wraps [`PipelineStateMachine`] and drives audio/STT/inject on each
    /// hotkey event.  Emits `flowlocal://state` and `flowlocal://transcript`.
    pub struct Pipeline {
        sm: PipelineStateMachine,
        app: AppHandle,
        capture: Arc<Mutex<Option<AudioCapture>>>,
        /// Active partial tick loop; `None` when idle or partials are disabled.
        partial_ticker: Option<PartialTicker>,
        /// Frontmost app captured at hotkey PRESS time.
        ///
        /// Captured before the hotkey's own window can steal focus.
        /// This is the intended paste target and determines the tone category
        /// for the LLM cleanup pass.  Cleared at the start of each dictation
        /// so stale context never bleeds into a new session.
        captured_app: Option<context::AppInfo>,
        /// Text selection captured at Command-mode PRESS time.
        ///
        /// For Dictation mode this is always `None`.  For Command mode, the
        /// pipeline grabs the current selection via AX (primary) or ⌘C
        /// (fallback) at press time — before recording changes focus.
        /// `None` = nothing was selected (valid; some commands don't need one).
        captured_selection: Option<String>,
        /// Monotonically increasing counter incremented on every press-start.
        ///
        /// The auto-learn watcher captures the current value at spawn time and
        /// stops early when it observes a change (new hotkey press detected).
        generation: Arc<AtomicUsize>,
        /// The `input_device` setting value that was used when the current `AudioCapture` was created.
        /// Compared against the setting on each press-start to detect device changes.
        capture_device: Option<String>,
    }

    impl Pipeline {
        pub fn new(app: AppHandle, capture: Arc<Mutex<Option<AudioCapture>>>) -> Self {
            Self {
                sm: PipelineStateMachine::new(),
                app,
                capture,
                partial_ticker: None,
                captured_app: None,
                captured_selection: None,
                generation: Arc::new(AtomicUsize::new(0)),
                capture_device: None,
            }
        }

        /// Handle hotkey press-start. Starts audio capture and the partial tick.
        ///
        /// For Command mode (`mode == HotkeyMode::Command`), also captures the
        /// current selection via AX (primary) or ⌘C (fallback) at press time —
        /// before any UI change alters the frontmost app's focus.
        pub fn on_press_start(&mut self, mode: HotkeyMode) {
            if self.sm.on_press_start().is_none() {
                return;
            }

            // Increment generation counter to signal any running auto-learn
            // watcher that a new dictation cycle has started.
            self.generation.fetch_add(1, Ordering::Relaxed);

            // Clear stale session state from a previous cycle.
            self.captured_selection = None;

            // ── Capture frontmost app FIRST ───────────────────────────────────
            // Must run before any UI change (tray icon, overlay) that might
            // steal focus.  This is the paste target app for this dictation.
            self.captured_app = context::frontmost_app();
            match &self.captured_app {
                Some(info) => log::info!(
                    "[context] frontmost at press: {:?} ({})",
                    info.name,
                    info.bundle_id
                ),
                None => log::debug!("[context] frontmost app unknown at press time"),
            }

            // ── Command mode: capture selection BEFORE UI changes ─────────────
            // Must run immediately after frontmost_app() and before set_tray_state,
            // emit_state, overlay show, and audio start.  The overlay w.show() can
            // alter AX focus so reading after it may return text from the overlay
            // instead of the user's app.
            if mode == HotkeyMode::Command {
                self.captured_selection = command_mode::capture_selection(&self.app);
                log::info!(
                    "[command_mode] selection at press: {:?}",
                    self.captured_selection.as_deref().unwrap_or("<none>")
                );
            }

            let _ = set_tray_state(&self.app, TrayState::Recording);
            emit_state(&self.app, "recording");

            // Clear any stale text from the previous dictation before showing
            // the overlay.  The overlay window exists but is hidden; it receives
            // events regardless of visibility, so this lands before w.show().
            emit_partial(&self.app, "");

            // Show overlay window.
            if let Some(w) = self.app.get_webview_window("overlay") {
                let _ = w.show();
            }

            // Load settings first — needed for input_device and partials_enabled.
            let current_settings = {
                let p = settings::app_settings_path(&self.app)
                    .unwrap_or_else(|_| std::path::PathBuf::from("settings.json"));
                settings::load_from(&p)
            };

            let desired_device = current_settings.input_device.clone();
            let mut guard = self.capture.lock().unwrap_or_else(|e| e.into_inner());
            let needs_recreate = guard.is_none()
                || guard.as_ref().map(|c| &c.created_with) != Some(&desired_device);

            if needs_recreate {
                if guard.is_some() {
                    log::info!(
                        "[pipeline] input device changed ({:?} → {:?}); recreating capture",
                        self.capture_device,
                        desired_device
                    );
                    *guard = None; // drop the old capture (sends Shutdown to its thread)
                }
                match AudioCapture::new(desired_device.as_deref()) {
                    Ok(cap) => {
                        log::info!("[audio] re-enumerated input device");
                        *guard = Some(cap);
                        self.capture_device = desired_device.clone();
                    }
                    Err(e) => log::warn!("[audio] enumerate failed: {e}"),
                }
            }
            // Call start(); if it fails the device may have been unplugged after the
            // capture was created (the needs_recreate path only fires on device-name
            // changes, not on physical disconnects).  Drop the dead capture, recreate
            // once (new() already falls back to system default if preferred is gone),
            // and retry start() — keeping self.capture_device in sync with the guard.
            let start_result = guard.as_mut().map(|cap| cap.start());
            if let Some(Err(e)) = start_result {
                log::error!("[audio] start failed: {e}; recreating capture to recover from stale device");
                *guard = None;
                self.capture_device = None; // keep pair in sync; restores recreate on next press if retry also fails
                match AudioCapture::new(desired_device.as_deref()) {
                    Ok(mut new_cap) => {
                        log::warn!("[audio] capture recreated after start failure; retrying start");
                        if let Err(e2) = new_cap.start() {
                            log::error!("[audio] retry start also failed: {e2}; proceeding without audio this press");
                            // guard is None; on_press_end handles the no-capture case gracefully.
                        } else {
                            *guard = Some(new_cap);
                            self.capture_device = desired_device.clone();
                        }
                    }
                    Err(e2) => {
                        log::error!("[audio] recreate after start failure also failed: {e2}; proceeding without audio this press");
                        // guard is None; on_press_end handles the no-capture case gracefully.
                    }
                }
            }
            drop(guard);

            // Start partial tick loop if enabled in settings.
            // Command mode: skip the partial ticker — overlay filling with the
            // spoken instruction is noise while the selection has already been
            // captured.  The recording indicator is managed separately.
            if current_settings.partials_enabled && mode != HotkeyMode::Command {
                self.partial_ticker = Some(PartialTicker::start(
                    self.app.clone(),
                    Arc::clone(&self.capture),
                    current_settings.partial_model_path,
                ));
                log::debug!("[partial] tick loop started");
            }
        }

        /// Handle hotkey press-end. Stops audio, runs STT, then branches on mode:
        /// - `Dictation`: dictionary.apply → LLM cleanup → inject → auto-learn.
        /// - `Command`: instruction → Ollama structured-output → apply per matrix.
        pub fn on_press_end(&mut self, mode: HotkeyMode) {
            let (_, record_ms) = match self.sm.on_press_end() {
                Some(r) => r,
                None => return,
            };

            // stops ticker and joins thread — ensures no partial inference in flight before final STT
            if let Some(ticker) = self.partial_ticker.take() {
                ticker.stop();
                log::debug!("[partial] tick loop stopped on press-end");
            }

            let _ = set_tray_state(&self.app, TrayState::Processing);
            emit_state(&self.app, "processing");

            // Stop audio capture — guard must be dropped before calling back_to_idle.
            let pcm_result: Result<Vec<f32>, ()> = {
                let mut guard = self.capture.lock().unwrap_or_else(|e| e.into_inner());
                match guard.as_mut().map(|c| c.stop()) {
                    Some(Ok(pcm)) => {
                        log::info!(
                            "[audio] captured {} samples ({:.2}s)",
                            pcm.len(),
                            pcm.len() as f64 / 16_000.0
                        );
                        Ok(pcm)
                    }
                    Some(Err(e)) => {
                        log::error!("[audio] stop failed: {e}");
                        Err(())
                    }
                    None => {
                        log::warn!("[pipeline] press end: no audio capture active");
                        Err(())
                    }
                }
            }; // guard dropped here
            let pcm = match pcm_result {
                Ok(pcm) => pcm,
                Err(()) => {
                    self.back_to_idle();
                    return;
                }
            };

            // Load current settings for this run.
            let current_settings = {
                let p = settings::app_settings_path(&self.app)
                    .unwrap_or_else(|_| std::path::PathBuf::from("settings.json"));
                settings::load_from(&p)
            };

            // ── Resolve app context captured at press time ────────────────────
            // Determine tone prompt from the captured frontmost app.
            // `bundle_id_opt` and `category_str` are included in the transcript event.
            let (bundle_id_opt, category_str, tone) =
                if let Some(ref info) = self.captured_app {
                    let category =
                        context::categorize(&info.bundle_id, &current_settings.app_categories);
                    let tone = context::tone_prompt(category);
                    log::info!(
                        "[context] bundle_id={} category={:?}",
                        info.bundle_id,
                        category
                    );
                    (
                        Some(info.bundle_id.clone()),
                        category.as_str().to_string(),
                        tone,
                    )
                } else {
                    (None, context::AppCategory::Other.as_str().to_string(), None)
                };

            // STT.
            let stt = self.app.state::<stt::SttState>();
            let stt_start = std::time::Instant::now();
            let transcript =
                match stt.transcribe(&pcm, &current_settings.stt_model_path) {
                    Ok(t) => t,
                    Err(e) => {
                        let stt_ms = stt_start.elapsed().as_millis();
                        log::error!("[pipeline] STT failed: {e}");
                        log::info!(
                            "[pipeline] record_ms={record_ms} stt_ms={stt_ms} method=failed"
                        );
                        if let Some(tray) = self.app.tray_by_id("main") {
                            let _ = tray.set_tooltip(Some(
                                "FlowLocal — STT model error (check Settings → Model Path)",
                            ));
                        }
                        self.back_to_idle();
                        return;
                    }
                };
            let stt_ms = stt_start.elapsed().as_millis();

            if transcript.is_empty() {
                log::info!("[pipeline] empty transcript (silent or short recording)");
                log::info!(
                    "[pipeline] record_ms={record_ms} stt_ms={stt_ms} method=Skipped"
                );
                emit_transcript(
                    &self.app,
                    TranscriptEvent {
                        raw: String::new(),
                        cleaned: String::new(),
                        record_ms,
                        stt_ms,
                        cleanup_ms: 0,
                        bundle_id: bundle_id_opt,
                        category: category_str,
                        error: None,
                    },
                );
                self.back_to_idle();
                return;
            }

            log::info!("[pipeline] raw transcript: {transcript:?}");

            // ── Branch on mode ────────────────────────────────────────────
            match mode {
                HotkeyMode::Command => {
                    self.run_command_mode(
                        transcript,
                        record_ms,
                        stt_ms,
                        bundle_id_opt,
                        category_str,
                        &current_settings,
                    );
                }
                HotkeyMode::Dictation => {
                    self.run_dictation_mode(
                        transcript,
                        record_ms,
                        stt_ms,
                        bundle_id_opt,
                        category_str,
                        tone,
                        &current_settings,
                    );
                }
            }

            self.back_to_idle();
        }

        /// Command Mode processing: STT output is the spoken INSTRUCTION.
        ///
        /// No dictionary.apply, no cleanup pass (brief binding).
        /// Sends instruction + selection to Ollama with JSON schema structured output.
        /// Applies result per the target×selection matrix.
        /// Failures notify via tray tooltip + transcript event error field — NEVER inject error text.
        #[allow(clippy::too_many_arguments)]
        fn run_command_mode(
            &mut self,
            instruction: String,
            record_ms: u128,
            stt_ms: u128,
            bundle_id_opt: Option<String>,
            category_str: String,
            settings: &settings::Settings,
        ) {
            log::info!("[command_mode] instruction: {instruction:?}");

            let engine = command_mode::CommandEngine::new(
                &settings.ollama_url,
                &settings.ollama_model,
            );
            let selection_ref = self.captured_selection.as_deref();
            let command_start = std::time::Instant::now();

            match engine.run(&instruction, selection_ref) {
                Ok(response) => {
                    let command_ms = command_start.elapsed().as_millis();
                    log::info!(
                        "[command_mode] action={:?} target={:?} payload={:?} command_ms={command_ms}",
                        response.action, response.target, response.payload
                    );

                    emit_transcript(
                        &self.app,
                        TranscriptEvent {
                            raw: instruction.clone(),
                            cleaned: response.payload.clone(),
                            record_ms,
                            stt_ms,
                            cleanup_ms: command_ms,
                            bundle_id: bundle_id_opt,
                            category: category_str,
                            error: None,
                        },
                    );

                    let decision = command_mode::apply_decision(&response, &self.captured_selection);
                    match decision {
                        command_mode::ApplyDecision::Noop => {
                            log::warn!("[command_mode] payload is empty — no-op");
                            if let Some(tray) = self.app.tray_by_id("main") {
                                let _ = tray.set_tooltip(Some(
                                    "FlowLocal — Command Mode: empty payload",
                                ));
                            }
                        }
                        command_mode::ApplyDecision::Replace
                        | command_mode::ApplyDecision::AtCursor => {
                            // Replace works because the selection is still highlighted when we inject.
                            // AtCursor injects at the current caret position.
                            // Both use insert_text — the distinction is semantic, not mechanical.
                            match inject::insert_text(&self.app, &response.payload) {
                                Ok(method) => {
                                    log::info!("[command_mode] injected via {method:?}");
                                    // NO auto-learn in Command mode (brief binding).
                                }
                                Err(e) => {
                                    log::error!("[command_mode] inject failed: {e}");
                                    if let Some(tray) = self.app.tray_by_id("main") {
                                        let _ = tray.set_tooltip(Some(
                                            "FlowLocal — Command Mode: inject failed",
                                        ));
                                    }
                                }
                            }
                        }
                    }
                }
                Err(e) => {
                    let command_ms = command_start.elapsed().as_millis();
                    log::error!("[command_mode] Ollama error: {e}");
                    if let Some(tray) = self.app.tray_by_id("main") {
                        let _ = tray.set_tooltip(Some(
                            "FlowLocal — Command Mode error (check Ollama)",
                        ));
                    }
                    // Emit transcript event with error field.
                    // NEVER inject error text (brief binding).
                    emit_transcript(
                        &self.app,
                        TranscriptEvent {
                            raw: instruction,
                            cleaned: String::new(),
                            record_ms,
                            stt_ms,
                            cleanup_ms: command_ms,
                            bundle_id: bundle_id_opt,
                            category: category_str,
                            error: Some(e),
                        },
                    );
                }
            }
        }

        /// Dictation Mode processing: dictionary.apply → LLM cleanup → inject → auto-learn.
        #[allow(clippy::too_many_arguments)]
        fn run_dictation_mode(
            &mut self,
            transcript: String,
            record_ms: u128,
            stt_ms: u128,
            bundle_id_opt: Option<String>,
            category_str: String,
            tone: Option<&'static str>,
            settings: &settings::Settings,
        ) {
            // ── Dictionary apply ──────────────────────────────────────────
            // Pipeline order (ARCHITECTURE.md binding):
            //   STT → dictionary.apply → cleanup(with glossary) → inject
            //   STT → dictionary.apply → inject          (raw / ≤50 chars)
            let (dict_applied, glossary) = {
                let dict_state = self.app.state::<dictionary::DictionaryState>();
                let entries = dict_state.get_enabled_entries();
                let entries_ref: Vec<(&str, &str)> = entries
                    .iter()
                    .map(|(w, r)| (w.as_str(), r.as_str()))
                    .collect();
                let applied = dictionary::apply_substitutions(&entries_ref, &transcript);
                let right_vals: Vec<&str> = entries.iter().map(|(_, r)| r.as_str()).collect();
                let gloss = dictionary::build_glossary(&right_vals);
                (applied, gloss)
            };
            if dict_applied != transcript {
                log::info!("[dictionary] applied substitutions: {dict_applied:?}");
            }

            // ── Cleanup (LLM pass) ────────────────────────────────────────
            let (cleaned, cleanup_ms) = if settings.cleanup_enabled {
                let engine = cleanup::CleanupEngine::new(
                    &settings.ollama_url,
                    &settings.ollama_model,
                    settings.cleanup_prompt.as_deref(),
                );
                let cleanup_start = std::time::Instant::now();
                let cleaned = engine
                    .clean(&dict_applied, tone, glossary.as_deref())
                    .unwrap_or_else(|e| {
                        log::warn!("[cleanup] error ({}); using dict-applied transcript", e);
                        dict_applied.clone()
                    });
                let cleanup_ms = cleanup_start.elapsed().as_millis();
                log::info!("[pipeline] cleanup_ms={cleanup_ms}");
                (cleaned, cleanup_ms)
            } else {
                log::debug!("[pipeline] cleanup disabled");
                (dict_applied.clone(), 0u128)
            };

            log::info!("[pipeline] cleaned: {cleaned:?}");

            // Emit structured transcript event (includes bundle_id + category per ARCHITECTURE.md).
            emit_transcript(
                &self.app,
                TranscriptEvent {
                    raw: transcript.clone(),
                    cleaned: cleaned.clone(),
                    record_ms,
                    stt_ms,
                    cleanup_ms,
                    bundle_id: bundle_id_opt,
                    category: category_str,
                    error: None,
                },
            );

            // ── Inject ────────────────────────────────────────────────────
            let inject_start = std::time::Instant::now();
            match inject::insert_text(&self.app, &cleaned) {
                Ok(method) => {
                    let inject_ms = inject_start.elapsed().as_millis();
                    log::info!(
                        "[pipeline] record_ms={record_ms} stt_ms={stt_ms} \
                         cleanup_ms={cleanup_ms} inject_ms={inject_ms} method={method:?}"
                    );

                    // ── Auto-learn watcher ────────────────────────────────
                    // Spawn only on successful injection; clipboard-restore is
                    // already complete when insert_text returns.  The watcher
                    // runs on its own thread and stops when the generation
                    // counter changes (next hotkey press) or after 30 s.
                    if settings.auto_learn && !cleaned.is_empty() {
                        let text_injected = cleaned.clone();
                        let current_gen = self.generation.load(Ordering::Relaxed);
                        let gen_arc = Arc::clone(&self.generation);
                        let app_clone = self.app.clone();
                        std::thread::Builder::new()
                            .name("flowlocal-autolearn".into())
                            .spawn(move || {
                                dictionary::auto_learn_watch(
                                    app_clone,
                                    text_injected,
                                    gen_arc,
                                    current_gen,
                                );
                            })
                            .ok();
                    }
                }
                Err(e) => {
                    let inject_ms = inject_start.elapsed().as_millis();
                    log::error!("[inject] all legs failed: {e}");
                    log::info!(
                        "[pipeline] record_ms={record_ms} stt_ms={stt_ms} \
                         cleanup_ms={cleanup_ms} inject_ms={inject_ms} method=failed"
                    );
                }
            }
        }

        fn back_to_idle(&mut self) {
            self.sm.finish_processing();
            let _ = set_tray_state(&self.app, TrayState::Idle);
            emit_state(&self.app, "idle");

            // Hide overlay on Idle.
            if let Some(w) = self.app.get_webview_window("overlay") {
                let _ = w.hide();
            }
        }
    }

    fn emit_state(app: &AppHandle, state: &str) {
        if let Err(e) = app.emit("flowlocal://state", state) {
            log::warn!("[pipeline] failed to emit flowlocal://state: {e}");
        }
    }

    fn emit_transcript(app: &AppHandle, event: TranscriptEvent) {
        if let Err(e) = app.emit("flowlocal://transcript", &event) {
            log::warn!("[pipeline] failed to emit flowlocal://transcript: {e}");
        }
    }

    /// Emit a partial (tier-1) transcript event to the overlay window.
    fn emit_partial(app: &AppHandle, text: &str) {
        if let Err(e) = app.emit("flowlocal://partial", text) {
            log::warn!("[partial] failed to emit flowlocal://partial: {e}");
        }
    }
}

// ── Unit tests ────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::Arc;

    fn fresh() -> PipelineStateMachine {
        PipelineStateMachine::new()
    }

    // ── Happy path ────────────────────────────────────────────────────────────

    #[test]
    fn idle_press_start_transitions_to_recording() {
        let mut sm = fresh();
        assert_eq!(sm.state(), PipelineState::Idle);
        let result = sm.on_press_start();
        assert_eq!(result, Some(PipelineState::Recording));
        assert_eq!(sm.state(), PipelineState::Recording);
    }

    #[test]
    fn recording_press_end_transitions_to_processing() {
        let mut sm = fresh();
        sm.on_press_start();
        let result = sm.on_press_end();
        assert!(result.is_some());
        let (state, _record_ms) = result.unwrap();
        assert_eq!(state, PipelineState::Processing);
        assert_eq!(sm.state(), PipelineState::Processing);
    }

    #[test]
    fn finish_processing_returns_to_idle() {
        let mut sm = fresh();
        sm.on_press_start();
        sm.on_press_end();
        sm.finish_processing();
        assert_eq!(sm.state(), PipelineState::Idle);
    }

    #[test]
    fn full_happy_path() {
        let mut sm = fresh();
        assert_eq!(sm.on_press_start(), Some(PipelineState::Recording));
        let (state, _ms) = sm.on_press_end().unwrap();
        assert_eq!(state, PipelineState::Processing);
        sm.finish_processing();
        assert_eq!(sm.state(), PipelineState::Idle);
    }

    #[test]
    fn multiple_full_cycles() {
        let mut sm = fresh();
        for _ in 0..3 {
            sm.on_press_start();
            sm.on_press_end();
            sm.finish_processing();
        }
        assert_eq!(sm.state(), PipelineState::Idle);
    }

    // ── Illegal-transition safety ─────────────────────────────────────────────

    #[test]
    fn double_press_while_recording_is_ignored() {
        let mut sm = fresh();
        sm.on_press_start();
        let result = sm.on_press_start();
        assert_eq!(result, None, "double-press while Recording must be ignored");
        assert_eq!(sm.state(), PipelineState::Recording);
    }

    #[test]
    fn release_without_press_is_ignored() {
        let mut sm = fresh();
        let result = sm.on_press_end();
        assert_eq!(result, None, "release-without-press must be ignored");
        assert_eq!(sm.state(), PipelineState::Idle);
    }

    #[test]
    fn press_while_processing_is_ignored() {
        let mut sm = fresh();
        sm.on_press_start();
        sm.on_press_end();
        let result = sm.on_press_start();
        assert_eq!(result, None, "press-while-processing must be ignored");
        assert_eq!(sm.state(), PipelineState::Processing);
    }

    #[test]
    fn release_while_processing_is_ignored() {
        let mut sm = fresh();
        sm.on_press_start();
        sm.on_press_end();
        let result = sm.on_press_end();
        assert_eq!(result, None, "release-while-processing must be ignored");
        assert_eq!(sm.state(), PipelineState::Processing);
    }

    #[test]
    fn finish_processing_is_safe_from_any_state() {
        // Should not panic even if called from Idle.
        let mut sm = fresh();
        sm.finish_processing();
        assert_eq!(sm.state(), PipelineState::Idle);
    }

    // ── Record duration ───────────────────────────────────────────────────────

    #[test]
    fn record_ms_is_valid_u128() {
        let mut sm = fresh();
        sm.on_press_start();
        let (_state, record_ms) = sm.on_press_end().unwrap();
        // Just verify it's a sane number (unit test runs in microseconds).
        assert!(record_ms < 1_000, "record_ms={record_ms} should be tiny in tests");
    }

    // ── Partial tick scheduling — skip-if-busy ────────────────────────────────
    //
    // The tick loop uses an AtomicBool as a busy flag:
    //   - compare_exchange(false, true) → Ok means "acquired, start inference"
    //   - compare_exchange(false, true) → Err means "already busy, skip this tick"
    //
    // These tests exercise the CAS logic without a real timer or STT engine.

    /// Helper: simulate one tick attempt and return whether inference ran.
    fn tick_attempt(busy: &Arc<AtomicBool>) -> bool {
        if busy
            .compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed)
            .is_err()
        {
            return false; // skip
        }
        // Simulate instant inference then release.
        busy.store(false, Ordering::Release);
        true
    }

    #[test]
    fn partial_tick_runs_when_not_busy() {
        let busy = Arc::new(AtomicBool::new(false));
        let ran = tick_attempt(&busy);
        assert!(ran, "tick should run when busy=false");
        assert!(!busy.load(Ordering::Relaxed), "busy must be cleared after tick");
    }

    #[test]
    fn partial_tick_skips_when_busy() {
        let busy = Arc::new(AtomicBool::new(false));
        // Simulate a long-running inference: busy=true set externally.
        busy.store(true, Ordering::SeqCst);
        let ran = tick_attempt(&busy);
        assert!(!ran, "tick should be skipped when busy=true");
        // The previous inference is still holding busy; confirm it's still true.
        assert!(busy.load(Ordering::Relaxed), "busy must remain true after skip");
    }

    #[test]
    fn partial_tick_sequential_ticks_run() {
        let busy = Arc::new(AtomicBool::new(false));
        let count = Arc::new(AtomicUsize::new(0));
        for _ in 0..3 {
            if tick_attempt(&busy) {
                count.fetch_add(1, Ordering::Relaxed);
            }
        }
        assert_eq!(
            count.load(Ordering::Relaxed),
            3,
            "all 3 non-overlapping ticks should run"
        );
    }

    #[test]
    fn partial_tick_only_one_runs_when_overlap() {
        let busy = Arc::new(AtomicBool::new(false));
        let count = Arc::new(AtomicUsize::new(0));

        // First tick acquires busy and "runs inference" (doesn't release yet).
        let acquired = busy
            .compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed)
            .is_ok();
        assert!(acquired, "first tick should acquire the busy flag");
        count.fetch_add(1, Ordering::Relaxed);

        // Concurrent second tick should skip (busy still true).
        let ran_second = tick_attempt(&busy);
        assert!(!ran_second, "concurrent second tick should be skipped");

        // Release by first tick.
        busy.store(false, Ordering::Release);

        // Third tick should run now that busy is clear.
        let ran_third = tick_attempt(&busy);
        assert!(ran_third, "tick after release should run");
        count.fetch_add(1, Ordering::Relaxed);

        assert_eq!(count.load(Ordering::Relaxed), 2, "exactly 2 inferences ran");
    }
}
