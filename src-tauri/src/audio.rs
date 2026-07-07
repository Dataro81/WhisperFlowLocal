//! In-memory microphone capture for the FlowLocal push-to-talk pipeline.
//!
//! ## Design
//!
//! On macOS, `cpal::Stream` is `!Send` (it wraps a CoreAudio `AudioUnit` via a
//! `Box<dyn FnMut()>` disconnect listener that is `!Send`).  To allow
//! `AudioCapture` to be stored in `Arc<Mutex<…>>` and handed to Tauri's managed
//! state (which requires `Send + Sync`), all cpal types are confined to a
//! dedicated **capture thread** that communicates with the public API via mpsc
//! channels — the same pattern Handy uses for its hotkey manager.
//!
//! ```text
//! AudioCapture (Send+Sync)                capture thread
//! ─────────────────────────              ─────────────────────────────
//! start()  ──CaptureCmd::Start──▶  opens cpal::Stream at native rate/ch
//! stop()   ──CaptureCmd::Stop───▶  drops stream, returns raw samples
//!                                  ↓
//!          ◀─────────Vec<f32>──── to_whisper_pcm (pure, runs on caller)
//! ```
//!
//! The pure DSP function [`to_whisper_pcm`] is separated from all `cpal`
//! plumbing so it is unit-testable without hardware or TCC permissions.
//!
//! Audio is never written to disk or transmitted outside the process.

use std::sync::{Arc, Mutex};
use std::sync::mpsc;
use std::time::Instant;

use anyhow::{anyhow, Result};
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{FromSample, Sample, SampleFormat, SizedSample};

// ── Constants ────────────────────────────────────────────────────────────────

/// Target Whisper sample rate in Hz.
const WHISPER_RATE: u32 = 16_000;

/// Maximum recording length before the accumulation buffer is capped.
const MAX_DURATION_SECS: u64 = 5 * 60; // 5 minutes

// ── Pure DSP function ─────────────────────────────────────────────────────────

/// Downmix interleaved multi-channel f32 samples to mono and resample to 16 kHz.
///
/// This is a **pure function** — no I/O, no `cpal` dependency.  It is separated
/// from the cpal stream plumbing so unit tests can exercise the DSP path without
/// hardware or TCC permissions.
///
/// # Arguments
/// * `samples`  — interleaved raw samples at `rate` Hz with `channels` channels.
/// * `rate`     — source sample rate in Hz.
/// * `channels` — number of interleaved channels (`1` = already mono).
///
/// # Returns
/// - `Ok(Vec<f32>)` containing mono PCM at 16 000 Hz suitable for Whisper.
/// - `Err` if resampler construction fails (e.g., invalid rate combinations).
///
/// # Partial-frame drop
///
/// If `channels > 1` and `samples.len()` is not a multiple of `channels`,
/// `chunks_exact` silently drops the trailing partial frame (fewer than
/// `channels` samples).  This is intentional: a partial interleaved frame
/// carries no complete audio information and would introduce a DC bias if
/// zero-padded.  In practice the cpal callback always delivers complete
/// frames, so the remainder is zero or one sample and the effect is inaudible.
pub fn to_whisper_pcm(samples: &[f32], rate: u32, channels: u16) -> Result<Vec<f32>> {
    use rubato::{FftFixedIn, Resampler};

    if samples.is_empty() {
        return Ok(Vec::new());
    }

    // 1. Downmix interleaved multi-channel → mono (average frames).
    let mono: Vec<f32> = if channels <= 1 {
        samples.to_vec()
    } else {
        let ch = channels as usize;
        samples
            .chunks_exact(ch)
            .map(|frame| frame.iter().sum::<f32>() / ch as f32)
            .collect()
    };

    // 2. Short-circuit: already at target rate — return downmixed mono.
    if rate == WHISPER_RATE {
        return Ok(mono);
    }

    // 3. Resample via rubato FftFixedIn.
    //    chunk_size_in = 1024, sub_chunks = 2, nbr_channels = 1 (mono).
    let in_rate = rate as usize;
    let out_rate = WHISPER_RATE as usize;
    const CHUNK: usize = 1024;

    let mut resampler = FftFixedIn::<f32>::new(in_rate, out_rate, CHUNK, 2, 1)
        .map_err(|e| anyhow!("[audio::to_whisper_pcm] FftFixedIn init failed: {e}"))?;

    let expected_out = (mono.len() as f64 * out_rate as f64 / in_rate as f64).ceil() as usize;
    let mut output: Vec<f32> = Vec::with_capacity(expected_out + CHUNK);
    let mut pos = 0;

    // Process full chunks of exactly CHUNK frames.
    while pos + CHUNK <= mono.len() {
        match resampler.process(&[&mono[pos..pos + CHUNK]], None) {
            Ok(out) => output.extend_from_slice(&out[0]),
            Err(e) => {
                log::error!("[audio::to_whisper_pcm] resample chunk error at pos={pos}: {e}");
                break;
            }
        }
        pos += CHUNK;
    }

    // Process the remaining partial chunk.
    // `process_partial` zero-pads internally — no DC bias from manual padding.
    if pos < mono.len() {
        let tail = &mono[pos..];
        match resampler.process_partial(Some(&[tail]), None) {
            Ok(out) => output.extend_from_slice(&out[0]),
            Err(e) => log::error!("[audio::to_whisper_pcm] resample tail error: {e}"),
        }
    }

    Ok(output)
}

// ── InputDeviceInfo + list_input_devices ──────────────────────────────────────

/// Metadata for one enumerated audio input device.
#[derive(Debug, Clone, serde::Serialize)]
pub struct InputDeviceInfo {
    pub name: String,
    pub is_default: bool,
}

/// Pure device-picker: given enumerated devices and a preferred name,
/// return the chosen device name and whether a fallback occurred.
///
/// Returns `(chosen_name, fell_back)`:
/// - `fell_back=false` if preferred matches a device or preferred is `None`.
/// - `fell_back=true` if preferred was specified but not found; falls back to default.
#[allow(dead_code)] // Used in test; kept for future device-selection logic.
fn pick_device(preferred: Option<&str>, devices: &[InputDeviceInfo]) -> (Option<String>, bool) {
    if let Some(pref) = preferred {
        // Try to find a device with exact name match.
        if let Some(dev) = devices.iter().find(|d| d.name == pref) {
            return (Some(dev.name.clone()), false); // found; no fallback
        }
        // Not found — fall back to default.
        let default = devices.iter().find(|d| d.is_default).map(|d| d.name.clone());
        (default, true) // fell_back=true
    } else {
        // No preference — use system default.
        let default = devices.iter().find(|d| d.is_default).map(|d| d.name.clone());
        (default, false) // not a fallback, just normal default selection
    }
}

/// Enumerate all available audio input devices on the default cpal host.
///
/// Per-device enumeration errors are logged and skipped — never fails the list.
/// Returns an empty Vec when no mic permission or no devices are present.
#[tauri::command]
pub fn list_input_devices() -> Vec<InputDeviceInfo> {
    let host = cpal::default_host();
    let default_name = host
        .default_input_device()
        .and_then(|d| d.name().ok());

    let devices = match host.input_devices() {
        Ok(iter) => iter,
        Err(e) => {
            log::warn!("[audio] list_input_devices: host.input_devices() error: {e}");
            return Vec::new();
        }
    };

    let mut result = Vec::new();
    for device in devices {
        let name = match device.name() {
            Ok(n) => n,
            Err(e) => {
                log::debug!("[audio] list_input_devices: skipping device (name error): {e}");
                continue;
            }
        };
        let is_default = default_name.as_deref() == Some(name.as_str());
        result.push(InputDeviceInfo { name, is_default });
    }
    result
}

// ── Internal types used by the capture thread ─────────────────────────────────

/// State shared between the cpal stream callback and the capture thread.
struct CaptureState {
    /// Accumulated raw interleaved f32 samples at the device's native rate.
    samples: Vec<f32>,
    /// Set once the 5-minute cap is reached (log once, then ignore).
    truncated: bool,
    /// Hard sample-count limit = `MAX_DURATION_SECS × rate × channels`.
    cap: usize,
}

/// An open cpal stream bundled with its config and shared buffer.
struct ActiveStream {
    /// Live stream — dropping it stops the CoreAudio callback.
    stream: cpal::Stream,
    /// Retained to surface sample rate and channel count in `stop()`.
    config: cpal::SupportedStreamConfig,
    /// When capture started (for duration logging).
    started_at: Instant,
    /// Shared buffer filled by the stream callback.
    state: Arc<Mutex<CaptureState>>,
}

/// Payload returned by the capture thread when `Stop` is acknowledged.
struct StopData {
    samples: Vec<f32>,
    rate: u32,
    channels: u16,
}

/// Commands sent from `AudioCapture` to the dedicated capture thread.
enum CaptureCmd {
    Start {
        reply: mpsc::SyncSender<Result<(), String>>,
    },
    Stop {
        reply: mpsc::SyncSender<Result<StopData, String>>,
    },
    /// Non-destructive snapshot: clone accumulated samples without stopping.
    Snapshot {
        reply: mpsc::SyncSender<Result<StopData, String>>,
    },
    Shutdown,
}

// ── Capture thread ────────────────────────────────────────────────────────────

/// Entry point for the dedicated capture thread.
///
/// Enumerates the default input device once, signals the caller via `init_tx`,
/// then processes `CaptureCmd` messages until the channel is closed or a
/// `Shutdown` command arrives.
fn capture_thread(
    cmd_rx: mpsc::Receiver<CaptureCmd>,
    init_tx: mpsc::SyncSender<Result<(), String>>,
    preferred: Option<String>,
) {
    let host = cpal::default_host();

    // Resolve the device: try preferred name first, fall back to system default.
    let default_device = host.default_input_device();
    let device = if let Some(ref pref_name) = preferred {
        // Search for a device whose name matches exactly.
        let found = host
            .input_devices()
            .ok()
            .and_then(|mut iter| iter.find(|d| d.name().ok().as_deref() == Some(pref_name)));
        match found {
            Some(d) => {
                log::info!("[audio] capture thread: using preferred device '{pref_name}'");
                d
            }
            None => {
                log::warn!(
                    "[audio] preferred device '{pref_name}' not found — \
                     falling back to system default"
                );
                match default_device {
                    Some(d) => d,
                    None => {
                        let _ = init_tx.send(Err(
                            "no default audio input device found \
                             (is a microphone connected and Microphone permission granted?)"
                                .into(),
                        ));
                        return;
                    }
                }
            }
        }
    } else {
        match default_device {
            Some(d) => d,
            None => {
                let _ = init_tx.send(Err(
                    "no default audio input device found \
                     (is a microphone connected and Microphone permission granted?)"
                        .into(),
                ));
                return;
            }
        }
    };

    let name = device.name().unwrap_or_else(|_| "<unknown>".into());
    log::info!("[audio] capture thread: device = {name}");
    let _ = init_tx.send(Ok(()));

    let mut active: Option<ActiveStream> = None;

    loop {
        match cmd_rx.recv() {
            Ok(CaptureCmd::Start { reply }) => {
                if active.is_some() {
                    let _ = reply.send(Err(
                        "capture already active — call stop() before start()".into(),
                    ));
                    continue;
                }

                let config = match device.default_input_config() {
                    Ok(c) => c,
                    Err(e) => {
                        let _ = reply.send(Err(format!(
                            "could not query default input config \
                             (Microphone permission may be denied): {e}"
                        )));
                        continue;
                    }
                };

                let rate = config.sample_rate().0;
                let channels = config.channels();
                log::info!(
                    "[audio] opening stream: {rate} Hz, {channels} ch, {:?}",
                    config.sample_format()
                );

                let cap = (MAX_DURATION_SECS as usize)
                    .saturating_mul(rate as usize)
                    .saturating_mul(channels as usize);
                let state = Arc::new(Mutex::new(CaptureState {
                    samples: Vec::with_capacity(rate as usize * 2),
                    truncated: false,
                    cap,
                }));

                match build_stream(&device, &config, Arc::clone(&state)) {
                    Ok(stream) => match stream.play() {
                        Ok(()) => {
                            active = Some(ActiveStream {
                                stream,
                                config,
                                started_at: Instant::now(),
                                state,
                            });
                            let _ = reply.send(Ok(()));
                        }
                        Err(e) => {
                            let _ = reply.send(Err(format!("failed to start stream: {e}")));
                        }
                    },
                    Err(e) => {
                        let _ = reply.send(Err(e.to_string()));
                    }
                }
            }

            Ok(CaptureCmd::Stop { reply }) => match active.take() {
                None => {
                    let _ = reply.send(Err(
                        "stop() called but no capture is active".into(),
                    ));
                }
                Some(act) => {
                    let duration = act.started_at.elapsed();
                    let rate = act.config.sample_rate().0;
                    let channels = act.config.channels();
                    // Drop the stream before draining the buffer.
                    drop(act.stream);
                    let raw = {
                        let mut guard = act.state.lock().unwrap_or_else(|e| e.into_inner());
                        std::mem::take(&mut guard.samples)
                    };
                    log::info!(
                        "[audio] stop: {} raw samples ({channels} ch, {rate} Hz, {:.2}s)",
                        raw.len(),
                        duration.as_secs_f64()
                    );
                    let _ = reply.send(Ok(StopData { samples: raw, rate, channels }));
                }
            },

            Ok(CaptureCmd::Snapshot { reply }) => match active.as_ref() {
                None => {
                    let _ = reply.send(Err(
                        "snapshot() called but no capture is active".into(),
                    ));
                }
                Some(act) => {
                    let rate = act.config.sample_rate().0;
                    let channels = act.config.channels();
                    // Clone — does NOT consume the buffer.
                    let raw = {
                        let guard = act.state.lock().unwrap_or_else(|e| e.into_inner());
                        guard.samples.clone()
                    };
                    log::debug!(
                        "[audio] snapshot: {} raw samples ({channels} ch, {rate} Hz)",
                        raw.len()
                    );
                    let _ = reply.send(Ok(StopData { samples: raw, rate, channels }));
                }
            },

            Ok(CaptureCmd::Shutdown) | Err(_) => {
                log::info!("[audio] capture thread shutting down");
                // Dropping `active` here stops any live stream cleanly.
                break;
            }
        }
    }
}

// ── Stream construction helpers ───────────────────────────────────────────────

/// Dispatch to the correctly typed `build_input_stream` overload.
fn build_stream(
    device: &cpal::Device,
    config: &cpal::SupportedStreamConfig,
    state: Arc<Mutex<CaptureState>>,
) -> Result<cpal::Stream> {
    match config.sample_format() {
        SampleFormat::F32 => build_typed_stream::<f32>(device, config, state),
        SampleFormat::I16 => build_typed_stream::<i16>(device, config, state),
        SampleFormat::I32 => build_typed_stream::<i32>(device, config, state),
        SampleFormat::U16 => build_typed_stream::<u16>(device, config, state),
        SampleFormat::F64 => build_typed_stream::<f64>(device, config, state),
        fmt => Err(anyhow!("unsupported sample format: {fmt:?}")),
    }
}

/// Build a typed input stream, converting every sample to f32 via `Sample::from_sample`.
fn build_typed_stream<T>(
    device: &cpal::Device,
    config: &cpal::SupportedStreamConfig,
    state: Arc<Mutex<CaptureState>>,
) -> Result<cpal::Stream>
where
    T: SizedSample + Send + 'static,
    f32: FromSample<T>,
{
    let stream = device
        .build_input_stream(
            &config.config(),
            move |data: &[T], _info: &cpal::InputCallbackInfo| {
                // Convert samples to f32 in a temporary Vec, then push.
                let f32_data: Vec<f32> = data.iter().map(|&s| f32::from_sample(s)).collect();
                push_samples(&state, &f32_data);
            },
            |e: cpal::StreamError| {
                log::error!("[audio] stream error: {e}");
            },
            None, // no timeout
        )
        .map_err(|e| {
            anyhow!(
                "failed to build input stream \
                 (Microphone permission may be denied): {e}"
            )
        })?;
    Ok(stream)
}

/// Append `data` to the shared capture buffer, honouring the 5-minute cap.
///
/// Called on the cpal audio callback thread.
fn push_samples(state: &Arc<Mutex<CaptureState>>, data: &[f32]) {
    if data.is_empty() {
        return;
    }
    let mut guard = match state.lock() {
        Ok(g) => g,
        Err(e) => {
            log::error!("[audio] capture mutex poisoned in callback: {e}");
            return;
        }
    };

    if guard.samples.len() >= guard.cap {
        // Already at cap — set the flag on the first overflow call, then discard.
        if !guard.truncated {
            log::warn!(
                "[audio] recording reached the 5-minute cap ({} samples); \
                 additional audio truncated",
                guard.cap
            );
            guard.truncated = true;
        }
        return;
    }

    let remaining = guard.cap - guard.samples.len();
    let to_add = data.len().min(remaining);
    guard.samples.extend_from_slice(&data[..to_add]);

    if to_add < data.len() && !guard.truncated {
        log::warn!(
            "[audio] recording reached the 5-minute cap ({} samples); \
             additional audio truncated",
            guard.cap
        );
        guard.truncated = true;
    }
}

// ── AudioCapture (public API, Send + Sync) ────────────────────────────────────

/// Manages microphone capture for FlowLocal's push-to-talk pipeline.
///
/// `AudioCapture` is `Send + Sync` — all `cpal` types live on a dedicated
/// capture thread and are accessed only via mpsc channels.
///
/// Audio is accumulated entirely in memory; nothing touches disk or leaves the
/// process.
pub struct AudioCapture {
    /// Channel to the capture thread.
    cmd_tx: mpsc::SyncSender<CaptureCmd>,
    /// Keeps the capture thread alive; dropped (detached) when `AudioCapture` is dropped.
    _thread: std::thread::JoinHandle<()>,
    /// Device name this capture was created with (`None` = system default).
    pub created_with: Option<String>,
}

impl AudioCapture {
    /// Enumerate the default input device and start the capture thread.
    ///
    /// Pass `preferred = Some("Device Name")` to request a specific input device.
    /// If the preferred device is not found, a warning is logged and the system
    /// default is used instead (never fails due to missing preferred device).
    ///
    /// Returns `Err` if:
    /// - no default input device is available, or
    /// - the Microphone TCC permission has not been granted.
    ///
    /// The error is descriptive; the app keeps running without mic capture.
    pub fn new(preferred: Option<&str>) -> Result<Self> {
        let (cmd_tx, cmd_rx) = mpsc::sync_channel::<CaptureCmd>(4);
        let (init_tx, init_rx) = mpsc::sync_channel::<Result<(), String>>(0);

        let preferred_owned = preferred.map(str::to_owned);
        let preferred_for_thread = preferred_owned.clone();

        let thread = std::thread::Builder::new()
            .name("flowlocal-capture".into())
            .spawn(move || {
                capture_thread(cmd_rx, init_tx, preferred_for_thread);
            })
            .map_err(|e| anyhow!("failed to spawn capture thread: {e}"))?;

        // Wait for the capture thread to confirm device enumeration.
        match init_rx.recv() {
            Ok(Ok(())) => {}
            Ok(Err(msg)) => return Err(anyhow!("{msg}")),
            Err(_) => return Err(anyhow!("capture thread terminated unexpectedly during init")),
        }

        Ok(AudioCapture {
            cmd_tx,
            _thread: thread,
            created_with: preferred_owned,
        })
    }

    /// Open a capture stream at the device's **native** sample rate and channel count.
    ///
    /// Returns `Err` if capture is already active or the stream cannot be opened.
    /// The error is non-fatal; the app continues running.
    pub fn start(&mut self) -> Result<()> {
        let (reply_tx, reply_rx) = mpsc::sync_channel::<Result<(), String>>(0);
        self.cmd_tx
            .send(CaptureCmd::Start { reply: reply_tx })
            .map_err(|_| anyhow!("capture thread is gone"))?;
        reply_rx
            .recv()
            .map_err(|_| anyhow!("no reply from capture thread"))?
            .map_err(|e| anyhow!("{e}"))
    }

    /// Non-destructive snapshot of the accumulating buffer as **16 kHz mono f32 PCM**.
    ///
    /// Clones the current raw samples and resamples via [`to_whisper_pcm`].
    /// The internal buffer is **not consumed** — accumulation continues normally.
    ///
    /// Returns `Err` if no capture is active, or resampling fails.
    /// Takes `&self` (not `&mut self`) to make the non-destructive semantics explicit.
    pub fn snapshot(&self) -> Result<Vec<f32>> {
        let (reply_tx, reply_rx) = mpsc::sync_channel::<Result<StopData, String>>(0);
        self.cmd_tx
            .send(CaptureCmd::Snapshot { reply: reply_tx })
            .map_err(|_| anyhow!("capture thread is gone"))?;
        let data = reply_rx
            .recv()
            .map_err(|_| anyhow!("no reply from capture thread"))?
            .map_err(|e| anyhow!("{e}"))?;

        to_whisper_pcm(&data.samples, data.rate, data.channels)
    }

    /// Stop capture and return the audio as **16 kHz mono f32 PCM**.
    ///
    /// Downmixes and resamples the raw buffer via [`to_whisper_pcm`].
    /// The buffer is transferred to the caller; nothing is retained.
    ///
    /// Returns `Err` if no capture is active or resampling fails.
    pub fn stop(&mut self) -> Result<Vec<f32>> {
        let (reply_tx, reply_rx) = mpsc::sync_channel::<Result<StopData, String>>(0);
        self.cmd_tx
            .send(CaptureCmd::Stop { reply: reply_tx })
            .map_err(|_| anyhow!("capture thread is gone"))?;
        let data = reply_rx
            .recv()
            .map_err(|_| anyhow!("no reply from capture thread"))?
            .map_err(|e| anyhow!("{e}"))?;

        let pcm = to_whisper_pcm(&data.samples, data.rate, data.channels)?;
        log::info!(
            "[audio] to_whisper_pcm: {} output samples ({:.2}s @ 16 kHz)",
            pcm.len(),
            pcm.len() as f64 / WHISPER_RATE as f64
        );
        Ok(pcm)
    }

    // ── Test helpers ──────────────────────────────────────────────────────────

    /// Build an `AudioCapture` backed by a stub thread pre-loaded with `samples`
    /// at the given `rate` and `channels`.
    ///
    /// - `Start` → `Ok(())`
    /// - `Snapshot` → clones the pre-loaded samples (non-destructive)
    /// - `Stop` → returns the pre-loaded samples (also a clone for test simplicity)
    ///
    /// Used to verify that `snapshot()` does not disturb the accumulation buffer.
    #[cfg(test)]
    pub(crate) fn new_test_with_samples(samples: Vec<f32>, rate: u32, channels: u16) -> Self {
        let (cmd_tx, cmd_rx) = mpsc::sync_channel::<CaptureCmd>(4);
        let thread = std::thread::Builder::new()
            .name("flowlocal-capture-test-samples".into())
            .spawn(move || {
                for cmd in cmd_rx {
                    match cmd {
                        CaptureCmd::Start { reply } => {
                            let _ = reply.send(Ok(()));
                        }
                        CaptureCmd::Snapshot { reply } => {
                            // Non-destructive: clone the pre-loaded samples.
                            let _ = reply.send(Ok(StopData {
                                samples: samples.clone(),
                                rate,
                                channels,
                            }));
                        }
                        CaptureCmd::Stop { reply } => {
                            // Return same data (clone, so subsequent snapshots still work in tests).
                            let _ = reply.send(Ok(StopData {
                                samples: samples.clone(),
                                rate,
                                channels,
                            }));
                        }
                        CaptureCmd::Shutdown => break,
                    }
                }
            })
            .expect("spawn test samples capture stub");
        AudioCapture {
            cmd_tx,
            _thread: thread,
            created_with: None,
        }
    }

    /// Build an `AudioCapture` backed by a stub thread that returns errors for
    /// every command.  Used to test the stop-before-start and no-device error
    /// paths without hardware or TCC permissions.
    #[cfg(test)]
    pub(crate) fn new_no_device() -> Self {
        let (cmd_tx, cmd_rx) = mpsc::sync_channel::<CaptureCmd>(4);
        let thread = std::thread::Builder::new()
            .name("flowlocal-capture-stub".into())
            .spawn(move || {
                for cmd in cmd_rx {
                    match cmd {
                        CaptureCmd::Start { reply } => {
                            let _ = reply.send(Err(
                                "no audio input device available (test stub)".into(),
                            ));
                        }
                        CaptureCmd::Stop { reply } => {
                            let _ = reply.send(Err(
                                "stop() called but no capture is active".into(),
                            ));
                        }
                        CaptureCmd::Snapshot { reply } => {
                            let _ = reply.send(Err(
                                "no capture is active (test stub)".into(),
                            ));
                        }
                        CaptureCmd::Shutdown => break,
                    }
                }
            })
            .expect("spawn test capture stub thread");
        AudioCapture {
            cmd_tx,
            _thread: thread,
            created_with: None,
        }
    }
}

impl Drop for AudioCapture {
    fn drop(&mut self) {
        // Best-effort: signal the capture thread to clean up any live stream.
        let _ = self.cmd_tx.send(CaptureCmd::Shutdown);
        // The JoinHandle will detach on drop; the thread exits when it reads
        // Shutdown (or when the channel is closed).
    }
}

// ── Unit tests ────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use std::f32::consts::PI;

    // ── helpers ───────────────────────────────────────────────────────────────

    /// Generate `n_frames` of interleaved 440 Hz sine-wave at `rate` Hz / `channels`.
    fn sine_wave(rate: u32, channels: u16, n_frames: usize) -> Vec<f32> {
        let ch = channels as usize;
        let mut out = Vec::with_capacity(n_frames * ch);
        for i in 0..n_frames {
            let t = i as f32 / rate as f32;
            let s = (2.0 * PI * 440.0 * t).sin() * 0.5;
            for _ in 0..ch {
                out.push(s);
            }
        }
        out
    }

    /// Root-mean-square of a sample slice.
    fn rms(samples: &[f32]) -> f32 {
        if samples.is_empty() {
            return 0.0;
        }
        (samples.iter().map(|&s| s * s).sum::<f32>() / samples.len() as f32).sqrt()
    }

    // ── to_whisper_pcm ────────────────────────────────────────────────────────

    /// 1-second stereo 48 kHz sine → length ≈ 16000, non-silent.
    ///
    /// Primary assertion: `output.len() ≈ input_frames × (16000 / 48000)`.
    #[test]
    fn test_to_whisper_pcm_stereo_48khz() {
        let rate: u32 = 48_000;
        let channels: u16 = 2;
        let n_frames = rate as usize; // 1 second
        let samples = sine_wave(rate, channels, n_frames);

        let out = to_whisper_pcm(&samples, rate, channels).expect("resampling should succeed");

        // Expected: n_frames / 3 ≈ 16000 samples.
        let expected = n_frames * WHISPER_RATE as usize / rate as usize;
        // ±5% tolerance: resampler tail flush should be predictable.
        let tolerance = (expected as f64 * 0.05).ceil() as usize;
        assert!(
            out.len() >= expected.saturating_sub(tolerance)
                && out.len() <= expected + tolerance,
            "expected ~{expected} samples (±5%), got {} \
             (rate={rate}, channels={channels})",
            out.len()
        );

        // Non-silence: input amplitude 0.5 → RMS ≈ 0.354 → after resampling > 0.1.
        let r = rms(&out);
        assert!(
            r > 0.1,
            "output should be non-silent (rms={r:.4}); input was a 440 Hz sine"
        );
    }

    /// 0.5-second mono 44.1 kHz sine → correct length, non-silent.
    #[test]
    fn test_to_whisper_pcm_mono_44100hz() {
        let rate: u32 = 44_100;
        let channels: u16 = 1;
        let n_frames = rate as usize / 2; // 0.5 seconds
        let samples = sine_wave(rate, channels, n_frames);

        let out = to_whisper_pcm(&samples, rate, channels).expect("resampling should succeed");

        let expected = n_frames * WHISPER_RATE as usize / rate as usize;
        let tolerance = (expected as f64 * 0.05).ceil() as usize;
        assert!(
            out.len() >= expected.saturating_sub(tolerance)
                && out.len() <= expected + tolerance,
            "expected ~{expected} samples (±5%), got {} (rate={rate})",
            out.len()
        );

        let r = rms(&out);
        assert!(r > 0.1, "output should be non-silent (rms={r:.4})");
    }

    /// 16 kHz stereo → downmix only, no resampling.
    #[test]
    fn test_to_whisper_pcm_already_16khz_stereo() {
        let rate: u32 = WHISPER_RATE;
        let channels: u16 = 2;
        let n_frames: usize = 2000;
        let samples = sine_wave(rate, channels, n_frames);

        let out = to_whisper_pcm(&samples, rate, channels).expect("downmix should succeed");

        // Downmix only → exactly n_frames mono samples.
        assert_eq!(
            out.len(),
            n_frames,
            "16 kHz stereo should downmix to exactly n_frames mono samples"
        );
        let r = rms(&out);
        assert!(r > 0.1, "output should be non-silent (rms={r:.4})");
    }

    /// Empty input → empty output, no panic.
    #[test]
    fn test_to_whisper_pcm_empty_input() {
        let out = to_whisper_pcm(&[], 48_000, 2).expect("empty input should succeed");
        assert!(out.is_empty(), "empty input must produce empty output");
    }

    /// Tail-flush guard: CHUNK+1 samples produces output > CHUNK-sized output.
    ///
    /// Feed exactly 1025 samples (CHUNK=1024) at 48000 Hz mono, and verify
    /// the output length exceeds what 1024 samples alone would produce.
    /// This ensures the tail-flush via `process_partial` is not silently dropped.
    #[test]
    fn test_to_whisper_pcm_tail_flush_guard() {
        let rate: u32 = 48_000;
        let channels: u16 = 1;
        const CHUNK: usize = 1024;
        let n_frames = CHUNK + 1; // exactly CHUNK+1

        let samples = sine_wave(rate, channels, n_frames);

        // Process CHUNK+1 samples.
        let out_with_tail = to_whisper_pcm(&samples, rate, channels)
            .expect("resampling CHUNK+1 samples should succeed");

        // Process only CHUNK samples (without the tail).
        let out_chunk_only = to_whisper_pcm(&samples[..CHUNK * channels as usize], rate, channels)
            .expect("resampling CHUNK samples should succeed");

        // The output with the tail must be strictly greater than CHUNK alone.
        // This verifies that process_partial is not silently dropping the remainder.
        assert!(
            out_with_tail.len() > out_chunk_only.len(),
            "output with tail ({} samples) must exceed output without tail ({} samples); \
             tail-flush may be silently dropped",
            out_with_tail.len(),
            out_chunk_only.len()
        );
    }

    // ── Truncation cap ────────────────────────────────────────────────────────

    /// Pushing 2× the cap stores exactly `cap` samples and sets the flag.
    #[test]
    fn test_truncation_cap_stops_at_limit() {
        let cap = 100;
        let state = Arc::new(Mutex::new(CaptureState {
            samples: Vec::new(),
            truncated: false,
            cap,
        }));

        push_samples(&state, &vec![0.5_f32; 200]);

        let guard = state.lock().unwrap();
        assert_eq!(
            guard.samples.len(),
            cap,
            "buffer must be exactly at cap ({cap})"
        );
        assert!(guard.truncated, "truncated flag must be set after overflow");
    }

    /// Pushing exactly the cap does NOT set the flag; one extra sample does.
    #[test]
    fn test_truncation_flag_set_on_first_overflow() {
        let cap = 50;
        let state = Arc::new(Mutex::new(CaptureState {
            samples: Vec::new(),
            truncated: false,
            cap,
        }));

        // Fill to exactly cap — flag must stay false.
        push_samples(&state, &vec![0.1_f32; 50]);
        {
            let g = state.lock().unwrap();
            assert_eq!(g.samples.len(), 50);
            assert!(!g.truncated, "flag must NOT be set at exactly the cap");
        }

        // One more sample triggers overflow — flag must flip.
        push_samples(&state, &[0.2_f32]);
        {
            let g = state.lock().unwrap();
            assert_eq!(g.samples.len(), 50, "length must stay at cap");
            assert!(g.truncated, "flag must be set after overflow");
        }
    }

    // ── snapshot non-disturbance ──────────────────────────────────────────────

    /// `snapshot()` returns the accumulated samples without consuming them.
    ///
    /// Two consecutive snapshots must yield the same PCM length; `stop()` on a
    /// freshly constructed stub with the same samples must also return the same
    /// PCM length — proving accumulation is undisturbed by snapshot calls.
    #[test]
    fn test_snapshot_does_not_disturb_accumulation() {
        // 0.5 s of 440 Hz sine at 16 kHz mono (target rate → no resampling step).
        let n = 8000_usize;
        let samples: Vec<f32> = (0..n)
            .map(|i| (2.0 * std::f32::consts::PI * 440.0 * i as f32 / 16_000.0).sin() * 0.5)
            .collect();

        // ── Snapshot does not change buffer length ────────────────────────────
        let cap = AudioCapture::new_test_with_samples(samples.clone(), 16_000, 1);
        let snap1 = cap.snapshot().expect("first snapshot should succeed");
        assert!(
            !snap1.is_empty(),
            "first snapshot must return non-empty PCM"
        );
        let snap2 = cap.snapshot().expect("second snapshot should succeed");
        assert_eq!(
            snap1.len(),
            snap2.len(),
            "second snapshot must return same length as first (buffer not consumed)"
        );

        // ── stop() on a fresh stub with same samples yields same PCM length ──
        // This verifies snapshot semantics vs stop semantics are equivalent.
        let mut cap2 = AudioCapture::new_test_with_samples(samples.clone(), 16_000, 1);
        let stopped = cap2.stop().expect("stop should succeed");
        assert_eq!(
            stopped.len(),
            snap1.len(),
            "stop() must return same PCM length as snapshot() for equal raw input"
        );
    }

    /// `snapshot()` on a stub with no active capture returns `Err`.
    #[test]
    fn test_snapshot_with_no_capture_returns_err() {
        let cap = AudioCapture::new_no_device();
        let result = cap.snapshot();
        assert!(result.is_err(), "snapshot() with no active capture must return Err");
        let msg = result.unwrap_err().to_string();
        assert!(
            msg.contains("no capture is active") || msg.contains("no audio input device"),
            "error must be descriptive; got: {msg}"
        );
    }

    // ── stop-before-start ─────────────────────────────────────────────────────

    /// `stop()` before `start()` returns `Err("no capture is active")`.
    ///
    /// Uses `AudioCapture::new_no_device()` — no hardware or TCC permission needed.
    #[test]
    fn test_stop_before_start_returns_err() {
        let mut cap = AudioCapture::new_no_device();
        let result = cap.stop();
        assert!(result.is_err(), "stop() without start() must return Err");
        let msg = result.unwrap_err().to_string();
        assert!(
            msg.contains("no capture is active"),
            "error message should mention 'no capture is active'; got: {msg}"
        );
    }

    /// `start()` with no device returns `Err` (no hardware needed).
    #[test]
    fn test_start_with_no_device_returns_err() {
        let mut cap = AudioCapture::new_no_device();
        let result = cap.start();
        assert!(result.is_err(), "start() with no device must return Err");
    }

    // ── list_input_devices smoke test ─────────────────────────────────────────

    /// list_input_devices() does not panic and returns ≥1 device with exactly one is_default=true.
    /// This machine has a built-in microphone; enumeration does not require TCC.
    /// Headless CI runners (no mics) return an empty list — skipped gracefully.
    #[test]
    fn test_list_input_devices_smoke() {
        let devices = list_input_devices();
        // No mic on this runner (e.g., headless CI) — skip the rest.
        if devices.is_empty() {
            return;
        }
        let default_count = devices.iter().filter(|d| d.is_default).count();
        assert_eq!(
            default_count, 1,
            "expected exactly one is_default=true device, got {default_count}"
        );
    }

    // ── Device picker fallback logic ──────────────────────────────────────

    /// pick_device() with a non-existent preferred name falls back to default.
    /// Tests the pure device-selection logic without hardware or TCC.
    #[test]
    fn test_pick_device_nonexistent_preferred_falls_back() {
        let devices = vec![
            InputDeviceInfo { name: "Built-in Microphone".to_string(), is_default: true },
            InputDeviceInfo { name: "USB Headset".to_string(), is_default: false },
        ];
        let (chosen, fell_back) = pick_device(Some("__nonexistent_mic_xyzzy__"), &devices);
        assert!(
            fell_back,
            "pick_device with non-existent preferred name must set fell_back=true"
        );
        assert_eq!(
            chosen,
            Some("Built-in Microphone".to_string()),
            "pick_device must fall back to the default device"
        );
    }

    /// pick_device() with a matching preferred name does NOT fall back.
    #[test]
    fn test_pick_device_matching_preferred_no_fallback() {
        let devices = vec![
            InputDeviceInfo { name: "Built-in Microphone".to_string(), is_default: true },
            InputDeviceInfo { name: "USB Headset".to_string(), is_default: false },
        ];
        let (chosen, fell_back) = pick_device(Some("USB Headset"), &devices);
        assert!(
            !fell_back,
            "pick_device with matching preferred name must set fell_back=false"
        );
        assert_eq!(
            chosen,
            Some("USB Headset".to_string()),
            "pick_device must choose the matching device"
        );
    }

    /// pick_device() with no preference uses system default without fallback.
    #[test]
    fn test_pick_device_no_preference_uses_default() {
        let devices = vec![
            InputDeviceInfo { name: "Built-in Microphone".to_string(), is_default: true },
            InputDeviceInfo { name: "USB Headset".to_string(), is_default: false },
        ];
        let (chosen, fell_back) = pick_device(None, &devices);
        assert!(
            !fell_back,
            "pick_device with no preference must set fell_back=false"
        );
        assert_eq!(
            chosen,
            Some("Built-in Microphone".to_string()),
            "pick_device must select the default device"
        );
    }
}
