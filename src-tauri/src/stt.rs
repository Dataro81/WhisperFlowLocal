//! Resident speech-to-text engine backed by whisper.cpp (Metal) via whisper-rs.
//!
//! ## Design
//!
//! `SttEngine` wraps a `WhisperContext` (model weights, GPU-resident in Metal memory).
//! The context is loaded once and kept alive for the app's lifetime; each call to
//! `transcribe` creates a fresh `WhisperState` from the shared context — the
//! recommended whisper-rs pattern for per-call serialized inference.
//!
//! `SttState` is the Tauri managed-state wrapper.  It holds an `Option<SttEngine>`
//! under a `Mutex` and performs **lazy loading on first use** (on the hotkey-handler
//! thread that already owns the dictation pipeline, avoiding an extra background thread
//! at startup).  The first transcription after launch pays the model-load cost
//! (~500–700 ms for base.en on M4); all subsequent calls use the resident context.
//!
//! The engine is taken out of the mutex before inference so the lock is not held
//! during hundreds-of-milliseconds Metal execution (Handy reference pattern, §A.5).
//!
//! ## Metal SIGABRT safety
//!
//! ggml-metal frees a global Metal device in a C++ static destructor.  If a
//! `WhisperContext` (and its Metal resources) is still alive at that point,
//! the destructor asserts and the process SIGABRTs.  Call `SttState::unload()`
//! from the Tauri `RunEvent::Exit` handler before the process exits.

use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;
use std::time::Instant;

use anyhow::{anyhow, Result};
use whisper_rs::{FullParams, SamplingStrategy, WhisperContext, WhisperContextParameters};

// ── Constants ─────────────────────────────────────────────────────────────────

/// Minimum sample count before attempting transcription.
///
/// Buffers shorter than 0.1 s at 16 kHz tend to produce hallucinations from
/// near-silent audio.  Return `Ok("")` immediately for these.
const MIN_SAMPLES: usize = 1_600; // 0.1 s × 16 000 Hz

// ── SttEngine ─────────────────────────────────────────────────────────────────

/// Resident STT engine.  Holds the whisper.cpp context in Metal GPU memory;
/// safe to keep for the entire app lifetime.
pub struct SttEngine {
    ctx: WhisperContext,
}

// SAFETY: `WhisperContext` wraps `Arc<WhisperInnerContext>` which has
// `unsafe impl Send for WhisperInnerContext` in whisper-rs.  We serialize
// all access through `SttState`'s mutex so concurrent Metal calls cannot occur.
unsafe impl Send for SttEngine {}
unsafe impl Sync for SttEngine {}

impl SttEngine {
    /// Load a whisper.cpp GGML model from `model_path` with Metal GPU acceleration.
    ///
    /// Expensive on first call (~500–700 ms for base.en on M4); keep the result
    /// alive for the app lifetime.
    ///
    /// Also calls `whisper_rs::install_logging_hooks()` (idempotent) to redirect
    /// whisper.cpp and ggml stderr output into the Rust log backend — without the
    /// `log_backend` feature this effectively silences their chatter so test
    /// output stays pristine.
    ///
    /// # Errors
    /// Returns `Err` if the model file does not exist or whisper.cpp fails to
    /// initialise the context (e.g., corrupt model).
    pub fn load(model_path: &Path) -> Result<Self> {
        // Redirect (silence) whisper.cpp / ggml stderr output.  Idempotent.
        whisper_rs::install_logging_hooks();

        if !model_path.exists() {
            return Err(anyhow!(
                "STT model file not found: {}  \
                 (put a ggml-*.bin file there or update stt_model_path in settings)",
                model_path.display()
            ));
        }

        let mut ctx_params = WhisperContextParameters::default();
        ctx_params.use_gpu = true; // Metal on macOS via the `metal` crate feature

        let ctx = WhisperContext::new_with_params(model_path, ctx_params).map_err(|e| {
            anyhow!(
                "whisper model load failed ({}): {:?}",
                model_path.display(),
                e
            )
        })?;

        log::info!("[stt] model loaded: {}", model_path.display());
        Ok(SttEngine { ctx })
    }

    /// Transcribe 16 kHz mono f32 PCM audio.
    ///
    /// Returns `Ok("")` for buffers shorter than `MIN_SAMPLES` (0.1 s).
    ///
    /// Creates a fresh `WhisperState` from the resident context each call —
    /// whisper-rs's per-call pattern.  Inference is wrapped in `catch_unwind`
    /// so a whisper.cpp panic does not poison the context.
    ///
    /// # Errors
    /// Returns `Err` on inference failures.  The `SttState` wrapper logs the
    /// error and leaves the engine available for the next call.
    pub fn transcribe(&self, pcm: &[f32]) -> Result<String> {
        if pcm.len() < MIN_SAMPLES {
            return Ok(String::new());
        }

        let mut params = FullParams::new(SamplingStrategy::Greedy { best_of: 1 });
        params.set_language(Some("en"));
        params.set_no_timestamps(true);
        params.set_print_special(false);
        params.set_print_progress(false);
        params.set_print_realtime(false);
        params.set_print_timestamps(false);
        params.set_suppress_blank(true);
        params.set_suppress_nst(true); // suppress non-speech tokens

        let mut state = self
            .ctx
            .create_state()
            .map_err(|e| anyhow!("whisper create_state failed: {e:?}"))?;

        // Wrap in catch_unwind so a whisper.cpp C++ exception / panic does not
        // poison downstream state (Handy reference, §A.5).
        let inference_result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            state.full(params, pcm)
        }));

        match inference_result {
            Err(_) => {
                return Err(anyhow!(
                    "whisper inference panicked (model may be corrupt or incompatible)"
                ));
            }
            Ok(Err(e)) => {
                return Err(anyhow!("whisper inference error: {e:?}"));
            }
            Ok(Ok(())) => {}
        }

        // Collect text from all segments.
        let n = state.full_n_segments();
        let mut text = String::new();
        for i in 0..n {
            if let Some(seg) = state.get_segment(i) {
                match seg.to_str() {
                    Ok(s) => text.push_str(s),
                    Err(e) => {
                        log::warn!("[stt] segment {i} UTF-8 error: {e:?}; skipping");
                    }
                }
            }
        }

        // Collapse internal whitespace and trim leading/trailing spaces.
        let normalised = text.split_whitespace().collect::<Vec<_>>().join(" ");
        Ok(normalised)
    }
}

// ── SttState (Tauri managed state) ───────────────────────────────────────────

struct SttInner {
    /// The resident engine (`None` until first use or after a failed load).
    engine: Option<SttEngine>,
    /// Model file path the engine was loaded from; detects settings changes.
    loaded_path: String,
}

/// Tauri managed-state wrapper around the resident `SttEngine`.
///
/// Register once in `setup()`:
/// ```text
/// app.manage(stt::SttState::new());
/// ```
/// Retrieve in handlers via `app_handle.state::<stt::SttState>()`.
pub struct SttState {
    inner: Mutex<SttInner>,
    /// Set by `unload()` before the mutex is locked.
    ///
    /// Prevents the restore block in `transcribe()` from putting a live
    /// `WhisperContext` back into the mutex after `unload()` has cleared it,
    /// which would leave Metal resources alive past the ggml-metal global
    /// device destructor and cause a SIGABRT on exit.
    shutdown: AtomicBool,
}

impl SttState {
    pub fn new() -> Self {
        SttState {
            inner: Mutex::new(SttInner {
                engine: None,
                loaded_path: String::new(),
            }),
            shutdown: AtomicBool::new(false),
        }
    }

    /// Transcribe PCM audio using the model at `model_path`.
    ///
    /// Behaviours:
    /// - Buffer < 1600 samples (0.1 s) → `Ok("")` without touching the model.
    /// - Model path changed since last call → reload.
    /// - Model file missing → `Err` (clear message); caller should log and update
    ///   tray tooltip; the app keeps running.
    ///
    /// The engine is taken out of the mutex before Metal inference to avoid
    /// holding the lock for hundreds of milliseconds.  This also serializes
    /// concurrent Metal calls (which would deadlock per local-whisper §D.8 / E.2.23).
    pub fn transcribe(&self, pcm: &[f32], model_path: &str) -> Result<String> {
        // Fast path: skip model load entirely for very short audio.
        if pcm.len() < MIN_SAMPLES {
            return Ok(String::new());
        }

        // ── Load or reload the engine if needed ───────────────────────────────
        {
            let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            if guard.engine.is_none() || guard.loaded_path != model_path {
                log::info!("[stt] loading model: {model_path}");
                match SttEngine::load(Path::new(model_path)) {
                    Ok(engine) => {
                        guard.loaded_path = model_path.to_string();
                        guard.engine = Some(engine);
                    }
                    Err(e) => {
                        guard.engine = None;
                        log::error!("[stt] model load failed: {e}");
                        return Err(e);
                    }
                }
            }
        }

        // ── Take engine out before inference ──────────────────────────────────
        // Releasing the mutex while Metal runs prevents blocking other threads.
        // NOTE: The engine can be unloaded by unload() between the first and second
        // lock acquisitions (e.g., during shutdown on RunEvent::Exit). If this occurs,
        // take() returns None; we return Err rather than panic so the caller can log
        // and gracefully exit.
        let engine = {
            let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            guard.engine.take()
        };
        let engine = engine
            .ok_or_else(|| anyhow!("STT engine was unloaded during shutdown"))?;

        let start = Instant::now();
        let result = engine.transcribe(pcm);
        let elapsed_ms = start.elapsed().as_millis();

        // ── Restore engine ────────────────────────────────────────────────────
        {
            let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            if self.shutdown.load(Ordering::Acquire) {
                // unload() set the shutdown flag (possibly while inference was
                // running with the engine checked out of the mutex).  Drop the
                // engine here instead of restoring it; this prevents a live
                // WhisperContext from outliving the ggml-metal global-device-free
                // static destructor which would SIGABRT on exit.
                guard.loaded_path.clear();
                log::debug!("[stt] post-inference restore skipped (shutdown); engine dropped");
                // `engine` drops here.
            } else if guard.loaded_path == model_path {
                // Normal restore: model path unchanged, put engine back.
                guard.engine = Some(engine);
            }
            // If loaded_path changed (settings update), let the old engine drop
            // and reload on the next transcribe() call.
        }

        // ── Log result ────────────────────────────────────────────────────────
        match &result {
            Ok(text) if text.is_empty() => {
                log::info!("[stt] ({elapsed_ms}ms) (empty transcript)");
            }
            Ok(text) => {
                log::info!("[stt] ({elapsed_ms}ms) {text:?}");
            }
            Err(e) => {
                log::error!("[stt] transcription failed ({elapsed_ms}ms): {e}");
            }
        }

        result
    }

    /// Explicitly drop the loaded engine.
    ///
    /// **Must be called before process exit** to prevent the ggml-metal global
    /// Metal-device-free SIGABRT (Handy reference §A.5, §A.11).  Register in
    /// the Tauri `RunEvent::Exit` handler.
    ///
    /// Sets the `shutdown` flag BEFORE acquiring the mutex so that any concurrent
    /// `transcribe()` call that already holds the engine (checked out of the mutex)
    /// will drop it in the restore block instead of putting it back.
    pub fn unload(&self) {
        // Set the shutdown flag before locking.  A concurrent transcribe() that
        // has already taken the engine out of the mutex will see this flag in its
        // restore block and drop the engine instead of restoring it.
        self.shutdown.store(true, Ordering::Release);
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        guard.loaded_path.clear();
        if guard.engine.take().is_some() {
            log::info!("[stt] engine unloaded (pre-exit)");
        }
    }
}

// ── PartialSttState (second resident engine for tier-1 partials) ─────────────

/// A second resident STT engine for partial (tier-1) transcription ticks.
///
/// Kept as a separate Tauri managed-state type so Tauri can manage it
/// independently from [`SttState`] (managed state is keyed by type).
///
/// Uses a distinct [`SttState`] internally so the two engines never share a
/// whisper context — concurrent Metal inference on a single context is unsafe.
pub struct PartialSttState(pub SttState);

impl PartialSttState {
    pub fn new() -> Self {
        PartialSttState(SttState::new())
    }

    /// Delegate to the inner [`SttState::transcribe`].
    pub fn transcribe(&self, pcm: &[f32], model_path: &str) -> Result<String> {
        self.0.transcribe(pcm, model_path)
    }

    /// Drop the loaded partial engine — must be called from `RunEvent::Exit`
    /// before the Metal global device destructor fires (same SIGABRT caveat as
    /// [`SttState::unload`]).
    pub fn unload(&self) {
        self.0.unload();
    }
}

// ── Unit tests ────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use std::time::Instant;

    /// Resolve the repository root from the crate manifest directory.
    ///
    /// `CARGO_MANIFEST_DIR` = `<repo>/src-tauri`, so parent = repo root.
    fn repo_root() -> PathBuf {
        PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .expect("src-tauri must have a parent directory")
            .to_path_buf()
    }

    // ── Edge-case tests (no model needed) ─────────────────────────────────────

    /// Empty PCM buffer → `Ok("")` without loading any model.
    ///
    /// The model path points to a non-existent file; the MIN_SAMPLES guard must
    /// fire before `SttState` attempts to load it.
    #[test]
    fn test_empty_buffer_returns_ok_empty() {
        let state = SttState::new();
        let result = state.transcribe(&[], "/nonexistent/model.bin");
        assert!(result.is_ok(), "empty buffer must not Err; got {result:?}");
        assert_eq!(
            result.unwrap(),
            "",
            "empty buffer must return empty string"
        );
    }

    /// Buffer below MIN_SAMPLES threshold → `Ok("")` without loading any model.
    #[test]
    fn test_short_buffer_returns_ok_empty() {
        let state = SttState::new();
        let short = vec![0.0f32; MIN_SAMPLES - 1]; // one sample below threshold
        let result = state.transcribe(&short, "/nonexistent/model.bin");
        assert!(result.is_ok(), "short buffer must not Err; got {result:?}");
        assert_eq!(
            result.unwrap(),
            "",
            "short buffer must return empty string"
        );
    }

    /// Missing model file → descriptive `Err`, app keeps running.
    #[test]
    fn test_missing_model_returns_err() {
        let state = SttState::new();
        // Buffer long enough to pass the MIN_SAMPLES guard.
        let pcm = vec![0.0f32; 32_000]; // 2 s of silence
        let result = state.transcribe(&pcm, "/nonexistent/does_not_exist.bin");
        assert!(result.is_err(), "missing model must return Err");
        let msg = result.unwrap_err().to_string();
        assert!(
            msg.contains("not found") || msg.contains("does_not_exist"),
            "error should name the missing file; got: {msg}"
        );
    }

    // ── Real end-to-end transcription test ────────────────────────────────────

    /// Load `models/ggml-base.en.bin`, transcribe `spike/audio/onesentence.wav`,
    /// and assert the result matches the expected transcript case-insensitively
    /// with punctuation stripped.
    ///
    /// Expected: "Can you send me the quarterly report before the end of the day, please?"
    ///
    /// This test uses actual model inference; it is NOT ignored so that
    /// `cargo test` always exercises the real STT path.  Model load latency and
    /// inference latency are printed for review.
    #[test]
    fn test_transcribe_onesentence_base_en() {
        let root = repo_root();
        let model_path = root.join("models").join("ggml-base.en.bin");
        let wav_path = root.join("spike").join("audio").join("onesentence.wav");

        assert!(
            model_path.exists(),
            "model not found: {} (expected a gitignored ggml-base.en.bin in models/)",
            model_path.display()
        );
        assert!(
            wav_path.exists(),
            "test WAV not found: {}",
            wav_path.display()
        );

        // ── Read WAV via hound ────────────────────────────────────────────────
        let mut reader =
            hound::WavReader::open(&wav_path).expect("failed to open onesentence.wav");
        let spec = reader.spec();
        assert_eq!(
            spec.channels, 1,
            "onesentence.wav must be mono (1 channel), got {}",
            spec.channels
        );
        assert_eq!(
            spec.sample_rate, 16_000,
            "onesentence.wav must be 16 kHz, got {} Hz",
            spec.sample_rate
        );

        let pcm: Vec<f32> = match spec.sample_format {
            hound::SampleFormat::Int => {
                // Scale 16-bit integer samples to [-1.0, 1.0].
                reader
                    .samples::<i16>()
                    .map(|s| s.expect("wav sample read error") as f32 / 32_768.0)
                    .collect()
            }
            hound::SampleFormat::Float => reader
                .samples::<f32>()
                .map(|s| s.expect("wav sample read error"))
                .collect(),
        };

        // ── Load model ────────────────────────────────────────────────────────
        let load_start = Instant::now();
        let engine = SttEngine::load(&model_path).expect("failed to load ggml-base.en model");
        let load_ms = load_start.elapsed().as_millis();

        // ── Transcribe ────────────────────────────────────────────────────────
        let infer_start = Instant::now();
        let transcript = engine.transcribe(&pcm).expect("transcription failed");
        let infer_ms = infer_start.elapsed().as_millis();

        println!(
            "\n[stt::test] load={load_ms}ms  infer={infer_ms}ms  total={}ms",
            load_start.elapsed().as_millis()
        );
        println!("[stt::test] transcript: {transcript:?}");

        // ── Assert correctness ────────────────────────────────────────────────
        // Strip punctuation, collapse whitespace, lower-case.
        let normalise = |s: &str| -> String {
            s.chars()
                .filter(|c| c.is_alphanumeric() || c.is_whitespace())
                .collect::<String>()
                .to_lowercase()
                .split_whitespace()
                .collect::<Vec<_>>()
                .join(" ")
        };

        let expected =
            "can you send me the quarterly report before the end of the day please";
        let actual = normalise(&transcript);

        assert_eq!(
            actual, expected,
            "transcript mismatch\n  expected: {expected:?}\n    actual: {actual:?}"
        );
    }
}
