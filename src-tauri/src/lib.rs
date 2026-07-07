pub mod audio;
pub mod hotkey;
#[cfg(target_os = "macos")]
pub mod inject;
pub mod settings;
pub mod stt;

use std::sync::{Arc, Mutex};

use audio::AudioCapture;
use hotkey::{HotkeyEvent, HotkeyManager};
use tauri::{
    menu::{Menu, MenuItem, PredefinedMenuItem},
    tray::TrayIconBuilder,
    AppHandle, Manager, WebviewUrl, WebviewWindowBuilder,
};

// ---- Tray state API ----

/// Visual state of the tray icon. Later tasks call `set_tray_state` to reflect
/// the dictation pipeline state machine.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrayState {
    /// App is idle, waiting for the push-to-talk hotkey.
    Idle,
    /// Microphone is open; audio is being captured.
    Recording,
    /// Audio processing / STT / LLM cleanup in progress.
    Processing,
}

/// Swap the tray icon to reflect the current pipeline state.
///
/// The three variants map to pre-compiled template PNGs (hollow circle for
/// idle, filled for recording, ring+dot for processing).  macOS renders
/// template images in black or white to match the menu bar.
pub fn set_tray_state(app: &AppHandle, state: TrayState) -> tauri::Result<()> {
    let tray = match app.tray_by_id("main") {
        Some(t) => t,
        None => return Ok(()), // tray not yet built (e.g., in tests)
    };

    let icon_bytes: &[u8] = match state {
        TrayState::Idle => include_bytes!("../icons/tray-idle.png"),
        TrayState::Recording => include_bytes!("../icons/tray-recording.png"),
        TrayState::Processing => include_bytes!("../icons/tray-processing.png"),
    };
    let icon = tauri::image::Image::from_bytes(icon_bytes)?;
    tray.set_icon(Some(icon))?;
    Ok(())
}

// ---- Settings window ----

/// Open (or focus) the settings window.  Creates it on first call; subsequent
/// calls just show and focus the existing window.
fn open_settings_window(app: &AppHandle) {
    if let Some(window) = app.get_webview_window("settings") {
        let _ = window.show();
        let _ = window.set_focus();
        return;
    }

    match WebviewWindowBuilder::new(app, "settings", WebviewUrl::App("index.html".into()))
        .title("FlowLocal Settings")
        .inner_size(480.0, 520.0)
        .resizable(true)
        .build()
    {
        Ok(window) => {
            let _ = window.show();
        }
        Err(e) => {
            eprintln!("[FlowLocal] Failed to open settings window: {e}");
        }
    }
}

// ---- App entry point ----

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    tauri::Builder::default()
        .setup(|app| {
            // ---- Menubar-only: remove Dock icon on macOS ----
            #[cfg(target_os = "macos")]
            app.set_activation_policy(tauri::ActivationPolicy::Accessory);

            // ---- Build tray menu ----
            let settings_item =
                MenuItem::with_id(app, "settings", "Settings\u{2026}", true, None::<&str>)?;
            let separator = PredefinedMenuItem::separator(app)?;
            let quit_item = MenuItem::with_id(app, "quit", "Quit", true, None::<&str>)?;

            let menu = Menu::with_items(app, &[&settings_item, &separator, &quit_item])?;

            // ---- Build tray icon ----
            let idle_icon =
                tauri::image::Image::from_bytes(include_bytes!("../icons/tray-idle.png"))?;

            TrayIconBuilder::with_id("main")
                .icon(idle_icon)
                .icon_as_template(true)
                .tooltip("FlowLocal")
                .menu(&menu)
                .show_menu_on_left_click(true)
                .on_menu_event(|app, event| match event.id.as_ref() {
                    "settings" => open_settings_window(app),
                    "quit" => app.exit(0),
                    _ => {}
                })
                .build(app)?;

            // ---- Initialise STT managed state ----
            // The SttEngine is loaded lazily on the first transcription call
            // (hotkey handler thread) to avoid blocking app launch.
            app.manage(stt::SttState::new());

            // ---- Initialise audio capture ----
            // AudioCapture::new() enumerates the default input device.  If it
            // fails (no device or Microphone TCC not yet granted), we proceed
            // without a capture; the hotkey callback will retry on every press.
            let initial_capture: Option<AudioCapture> = match AudioCapture::new() {
                Ok(cap) => Some(cap),
                Err(e) => {
                    log::warn!(
                        "[audio] init failed: {e}; \
                         mic capture unavailable until permission is granted"
                    );
                    None
                }
            };
            let capture: Arc<Mutex<Option<AudioCapture>>> =
                Arc::new(Mutex::new(initial_capture));

            // ---- Start global push-to-talk hotkey ----
            let hotkey_str = {
                let path = settings::app_settings_path(app.handle())
                    .unwrap_or_else(|_| std::path::PathBuf::from("settings.json"));
                settings::load_from(&path).hotkey
            };

            let app_handle = app.handle().clone();
            let capture_ref = Arc::clone(&capture);

            // Track the instant PressStart fires so we can report record_ms.
            let record_start: Arc<Mutex<Option<std::time::Instant>>> =
                Arc::new(Mutex::new(None));

            match HotkeyManager::start(&hotkey_str, move |event| {
                match &event {
                    HotkeyEvent::PressStart => {
                        log::info!("[hotkey] press start → Recording");

                        // Timestamp the start of recording for per-stage latency.
                        *record_start.lock().unwrap_or_else(|e| e.into_inner()) =
                            Some(std::time::Instant::now());

                        let _ = set_tray_state(&app_handle, TrayState::Recording);

                        let mut guard =
                            capture_ref.lock().unwrap_or_else(|e| e.into_inner());

                        // Re-enumerate if no capture is available (e.g., TCC
                        // granted after app start, or device hot-plugged).
                        if guard.is_none() {
                            match AudioCapture::new() {
                                Ok(cap) => {
                                    log::info!("[audio] re-enumerated input device");
                                    *guard = Some(cap);
                                }
                                Err(e) => {
                                    log::warn!("[audio] re-enumerate failed: {e}");
                                }
                            }
                        }

                        if let Some(cap) = guard.as_mut() {
                            if let Err(e) = cap.start() {
                                log::error!("[audio] start failed: {e}");
                            }
                        }
                    }

                    HotkeyEvent::PressEnd { mode } => {
                        log::info!("[hotkey] press end (mode={:?})", mode);

                        // Measure record_ms = wall-clock from PressStart to PressEnd.
                        let record_ms = record_start
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .take()
                            .map(|t| t.elapsed().as_millis())
                            .unwrap_or(0);

                        let mut guard =
                            capture_ref.lock().unwrap_or_else(|e| e.into_inner());

                        if let Some(cap) = guard.as_mut() {
                            match cap.stop() {
                                Ok(pcm) => {
                                    let count = pcm.len();
                                    let dur_secs = count as f64 / 16_000.0;
                                    log::info!(
                                        "[audio] captured {} samples ({:.2}s @ 16 kHz) \
                                         [mode={:?}]",
                                        count,
                                        dur_secs,
                                        mode
                                    );

                                    // ── STT pipeline ─────────────────────────────────────────
                                    let _ = set_tray_state(&app_handle, TrayState::Processing);

                                    // Read settings once per pipeline run so changes
                                    // (model path, paste-averse list) take effect immediately.
                                    let current_settings = {
                                        let p = settings::app_settings_path(&app_handle)
                                            .unwrap_or_else(|_| {
                                                std::path::PathBuf::from("settings.json")
                                            });
                                        settings::load_from(&p)
                                    };

                                    let stt = app_handle.state::<stt::SttState>();
                                    let stt_start = std::time::Instant::now();
                                    match stt.transcribe(&pcm, &current_settings.stt_model_path) {
                                        Ok(text) if !text.is_empty() => {
                                            let stt_ms = stt_start.elapsed().as_millis();
                                            log::info!(
                                                "[pipeline] transcript: {text:?}"
                                            );

                                            // ── Inject ───────────────────────────────────────
                                            #[cfg(target_os = "macos")]
                                            {
                                                let inject_start = std::time::Instant::now();
                                                match inject::insert_text(
                                                    &app_handle,
                                                    &text,
                                                ) {
                                                    Ok(method) => {
                                                        let inject_ms =
                                                            inject_start.elapsed().as_millis();
                                                        // Phase 1 acceptance measurement:
                                                        // structured per-stage latency line.
                                                        log::info!(
                                                            "[pipeline] \
                                                             record_ms={record_ms} \
                                                             stt_ms={stt_ms} \
                                                             inject_ms={inject_ms} \
                                                             method={method:?}"
                                                        );
                                                    }
                                                    Err(e) => {
                                                        let inject_ms =
                                                            inject_start.elapsed().as_millis();
                                                        log::error!(
                                                            "[inject] all legs failed: {e}"
                                                        );
                                                        log::info!(
                                                            "[pipeline] \
                                                             record_ms={record_ms} \
                                                             stt_ms={stt_ms} \
                                                             inject_ms={inject_ms} \
                                                             method=failed"
                                                        );
                                                    }
                                                }
                                            }
                                        }
                                        Ok(_) => {
                                            let stt_ms = stt_start.elapsed().as_millis();
                                            log::info!(
                                                "[pipeline] empty transcript \
                                                 (silent or very short recording)"
                                            );
                                            log::info!(
                                                "[pipeline] \
                                                 record_ms={record_ms} \
                                                 stt_ms={stt_ms} \
                                                 method=Skipped"
                                            );
                                        }
                                        Err(e) => {
                                            let stt_ms = stt_start.elapsed().as_millis();
                                            log::error!("[pipeline] STT failed: {e}");
                                            log::info!(
                                                "[pipeline] \
                                                 record_ms={record_ms} \
                                                 stt_ms={stt_ms} \
                                                 method=failed"
                                            );
                                            // Surface the error in the tray tooltip so
                                            // the user knows the model is misconfigured.
                                            if let Some(tray) = app_handle.tray_by_id("main") {
                                                let _ = tray.set_tooltip(Some(
                                                    "FlowLocal — STT model error \
                                                     (check Settings → Model Path)",
                                                ));
                                            }
                                        }
                                    }

                                    let _ = set_tray_state(&app_handle, TrayState::Idle);
                                }
                                Err(e) => {
                                    log::error!("[audio] stop failed: {e}");
                                    let _ = set_tray_state(&app_handle, TrayState::Idle);
                                }
                            }
                        } else {
                            log::warn!("[audio] press end: no audio capture was active");
                            let _ = set_tray_state(&app_handle, TrayState::Idle);
                        }
                    }
                }
            }) {
                Ok(manager) => {
                    log::info!("[hotkey] push-to-talk hotkey '{}' registered", hotkey_str);
                    app.manage(manager);
                    // Keep the capture Arc alive for the app's lifetime by
                    // managing it as Tauri state.
                    app.manage(capture);
                }
                Err(e) => {
                    // Non-fatal: Accessibility / Input Monitoring not yet granted.
                    log::warn!(
                        "[hotkey] could not start hotkey listener ({}); \
                         grant Accessibility permission and restart",
                        e
                    );
                    // Still manage capture so it isn't dropped.
                    app.manage(capture);
                }
            }

            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            settings::get_settings,
            settings::set_settings,
        ])
        // Use build() + run(event_handler) instead of run(context) so we can
        // hook RunEvent::Exit for ggml-metal teardown safety.
        .build(tauri::generate_context!())
        .expect("error while building FlowLocal")
        .run(|app, event| {
            if let tauri::RunEvent::Exit = event {
                // Drop the whisper.cpp Metal context before the C++ runtime's
                // static destructor frees the global Metal device.  Without this
                // explicit unload, ggml-metal asserts and SIGABRTs on exit.
                // (Handy reference §A.5 and §A.11.)
                if let Some(stt) = app.try_state::<stt::SttState>() {
                    stt.unload();
                }
            }
        });
}
