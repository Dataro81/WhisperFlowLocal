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
    pub cleaned: String,
    /// Milliseconds spent recording audio.
    pub record_ms: u128,
    /// Milliseconds spent on STT inference.
    pub stt_ms: u128,
    /// Milliseconds spent on LLM cleanup (0 when cleanup is disabled or skipped).
    pub cleanup_ms: u128,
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
    use crate::{audio::AudioCapture, cleanup, inject, set_tray_state, settings, stt, TrayState};
    use std::sync::{Arc, Mutex};
    use tauri::{AppHandle, Emitter, Manager};

    /// Full dictation pipeline for macOS.
    ///
    /// Wraps [`PipelineStateMachine`] and drives audio/STT/inject on each
    /// hotkey event.  Emits `flowlocal://state` and `flowlocal://transcript`.
    pub struct Pipeline {
        sm: PipelineStateMachine,
        app: AppHandle,
        capture: Arc<Mutex<Option<AudioCapture>>>,
    }

    impl Pipeline {
        pub fn new(app: AppHandle, capture: Arc<Mutex<Option<AudioCapture>>>) -> Self {
            Self {
                sm: PipelineStateMachine::new(),
                app,
                capture,
            }
        }

        /// Handle hotkey press-start. Starts audio capture.
        pub fn on_press_start(&mut self) {
            if self.sm.on_press_start().is_none() {
                return;
            }
            let _ = set_tray_state(&self.app, TrayState::Recording);
            emit_state(&self.app, "recording");

            let mut guard = self.capture.lock().unwrap_or_else(|e| e.into_inner());
            if guard.is_none() {
                match AudioCapture::new() {
                    Ok(cap) => {
                        log::info!("[audio] re-enumerated input device");
                        *guard = Some(cap);
                    }
                    Err(e) => log::warn!("[audio] re-enumerate failed: {e}"),
                }
            }
            if let Some(cap) = guard.as_mut() {
                if let Err(e) = cap.start() {
                    log::error!("[audio] start failed: {e}");
                }
            }
        }

        /// Handle hotkey press-end. Stops audio, runs STT, injects text.
        pub fn on_press_end(&mut self) {
            let (_, record_ms) = match self.sm.on_press_end() {
                Some(r) => r,
                None => return,
            };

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
                    },
                );
                self.back_to_idle();
                return;
            }

            log::info!("[pipeline] raw transcript: {transcript:?}");

            // ── Cleanup (LLM pass) ────────────────────────────────────────
            let (cleaned, cleanup_ms) = if current_settings.cleanup_enabled {
                let engine = cleanup::CleanupEngine::new(
                    &current_settings.ollama_url,
                    &current_settings.ollama_model,
                    current_settings.cleanup_prompt.as_deref(),
                );
                let cleanup_start = std::time::Instant::now();
                let cleaned = engine
                    .clean(&transcript, None)
                    .unwrap_or_else(|e| {
                        log::warn!("[cleanup] error ({}); using raw transcript", e);
                        transcript.clone()
                    });
                let cleanup_ms = cleanup_start.elapsed().as_millis();
                log::info!("[pipeline] cleanup_ms={cleanup_ms}");
                (cleaned, cleanup_ms)
            } else {
                log::debug!("[pipeline] cleanup disabled");
                (transcript.clone(), 0u128)
            };

            log::info!("[pipeline] cleaned: {cleaned:?}");

            // Emit structured transcript event.
            emit_transcript(
                &self.app,
                TranscriptEvent {
                    raw: transcript.clone(),
                    cleaned: cleaned.clone(),
                    record_ms,
                    stt_ms,
                    cleanup_ms,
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

            self.back_to_idle();
        }

        fn back_to_idle(&mut self) {
            self.sm.finish_processing();
            let _ = set_tray_state(&self.app, TrayState::Idle);
            emit_state(&self.app, "idle");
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
}

// ── Unit tests ────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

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
}
