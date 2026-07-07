pub mod audio;
pub mod cleanup;
#[cfg(target_os = "macos")]
pub mod command_mode;
pub mod context;
pub mod dictionary;
pub mod hotkey;
#[cfg(target_os = "macos")]
pub mod inject;
pub mod permissions;
pub mod pipeline;
pub mod settings;
pub mod stt;

use std::sync::{Arc, Mutex};

use audio::AudioCapture;
use hotkey::{HotkeyEvent, HotkeyManager};
use tauri::{
    menu::{Menu, MenuItem, PredefinedMenuItem},
    tray::TrayIconBuilder,
    AppHandle, Emitter, Manager, WebviewUrl, WebviewWindowBuilder,
};

// ── Tray state API ────────────────────────────────────────────────────────────

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrayState {
    Idle,
    Recording,
    Processing,
}

pub fn set_tray_state(app: &AppHandle, state: TrayState) -> tauri::Result<()> {
    let tray = match app.tray_by_id("main") {
        Some(t) => t,
        None => return Ok(()),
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

// ── Managed state newtype for HotkeyManager ───────────────────────────────────

/// Wraps `Option<HotkeyManager>` for deferred initialization.
/// Managed once at startup as `None`; filled in when permissions are granted.
pub struct HotkeyState(pub Mutex<Option<HotkeyManager>>);

// ── Window helpers ────────────────────────────────────────────────────────────

/// Create the always-on-top partial-text overlay window.
///
/// Frameless, non-focusable, transparent, positioned at bottom-centre of the
/// primary monitor.  Hidden on creation — shown by the pipeline on Recording,
/// hidden again on Idle.
fn create_overlay_window(app: &AppHandle) {
    if app.get_webview_window("overlay").is_some() {
        return; // already created
    }

    // Position: bottom-centre, 80 logical px from the screen edge.
    let (pos_x, pos_y) = if let Ok(Some(monitor)) = app.primary_monitor() {
        let scale = monitor.scale_factor();
        let phys = monitor.size();
        let logical_w = phys.width as f64 / scale;
        let logical_h = phys.height as f64 / scale;
        let win_w = 480.0_f64;
        let win_h = 60.0_f64;
        ((logical_w - win_w) / 2.0, logical_h - win_h - 80.0)
    } else {
        (100.0, 800.0) // safe fallback
    };

    match WebviewWindowBuilder::new(app, "overlay", WebviewUrl::App("index.html".into()))
        .decorations(false)
        .transparent(true)
        .always_on_top(true)
        .focused(false)
        .skip_taskbar(true)
        .visible(false)
        .inner_size(480.0, 60.0)
        .position(pos_x, pos_y)
        .build()
    {
        Ok(_) => log::info!("[overlay] window created"),
        Err(e) => log::warn!("[overlay] window creation failed: {e}"),
    }
}

fn open_settings_window(app: &AppHandle) {
    if let Some(w) = app.get_webview_window("settings") {
        let _ = w.show();
        let _ = w.set_focus();
        return;
    }
    match WebviewWindowBuilder::new(app, "settings", WebviewUrl::App("index.html".into()))
        .title("FlowLocal Settings")
        .inner_size(480.0, 520.0)
        .resizable(true)
        .build()
    {
        Ok(w) => {
            let _ = w.show();
        }
        Err(e) => eprintln!("[FlowLocal] Failed to open settings window: {e}"),
    }
}

fn open_onboarding_window(app: &AppHandle) {
    if let Some(w) = app.get_webview_window("onboarding") {
        let _ = w.show();
        let _ = w.set_focus();
        return;
    }
    match WebviewWindowBuilder::new(
        app,
        "onboarding",
        WebviewUrl::App("index.html".into()),
    )
    .title("FlowLocal — Grant Permissions")
    .inner_size(520.0, 460.0)
    .resizable(false)
    .center()
    .build()
    {
        Ok(w) => {
            let _ = w.show();
        }
        Err(e) => eprintln!("[FlowLocal] Failed to open onboarding window: {e}"),
    }
}

// ── Hotkey start helper ───────────────────────────────────────────────────────

/// Try to start the hotkey manager.
/// Idempotent: if `HotkeyState` already contains a manager, returns immediately.
fn try_start_hotkey(
    hotkey_str: &str,
    app: &AppHandle,
    pipeline: Arc<Mutex<pipeline::Pipeline>>,
) {
    let hm_state = app.state::<HotkeyState>();
    let mut guard = hm_state.0.lock().unwrap_or_else(|e| e.into_inner());
    if guard.is_some() {
        return; // already started
    }

    let pipeline_cb = Arc::clone(&pipeline);
    let cb = move |event: HotkeyEvent| {
        let mut pl = pipeline_cb.lock().unwrap_or_else(|e| e.into_inner());
        match event {
            HotkeyEvent::PressStart { mode } => pl.on_press_start(mode),
            HotkeyEvent::PressEnd { mode } => pl.on_press_end(mode),
        }
    };

    match HotkeyManager::start(hotkey_str, cb) {
        Ok(manager) => {
            log::info!("[hotkey] push-to-talk hotkey '{}' registered", hotkey_str);
            *guard = Some(manager);
        }
        Err(e) => {
            log::warn!(
                "[hotkey] could not start hotkey listener ({}); \
                 grant Accessibility + Input Monitoring and the app will retry",
                e
            );
        }
    }
}

// ── App entry point ───────────────────────────────────────────────────────────

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    tauri::Builder::default()
        .plugin(tauri_plugin_macos_permissions::init())
        .setup(|app| {
            // ---- Menubar-only: remove Dock icon ----
            #[cfg(target_os = "macos")]
            app.set_activation_policy(tauri::ActivationPolicy::Accessory);

            // ---- Build tray menu ----
            let settings_item =
                MenuItem::with_id(app, "settings", "Settings\u{2026}", true, None::<&str>)?;
            let separator = PredefinedMenuItem::separator(app)?;
            let quit_item = MenuItem::with_id(app, "quit", "Quit", true, None::<&str>)?;
            let menu =
                Menu::with_items(app, &[&settings_item, &separator, &quit_item])?;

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

            // ---- Initialise personal dictionary DB ----
            {
                let db_path = dirs::data_dir()
                    .unwrap_or_else(|| std::path::PathBuf::from("."))
                    .join("FlowLocal")
                    .join("dictionary.sqlite3");
                match dictionary::DictionaryState::open(&db_path) {
                    Ok(state) => {
                        log::info!("[dictionary] DB opened at {}", db_path.display());
                        app.manage(state);
                    }
                    Err(e) => {
                        log::error!("[dictionary] failed to open DB ({e}); using in-memory fallback");
                        // In-memory fallback so the rest of the app still works.
                        let conn = rusqlite::Connection::open_in_memory()
                            .expect("in-memory SQLite must always work");
                        conn.execute_batch(
                            "CREATE TABLE IF NOT EXISTS entries (
                                id         INTEGER PRIMARY KEY AUTOINCREMENT,
                                wrong      TEXT    NOT NULL,
                                right      TEXT    NOT NULL,
                                enabled    INTEGER NOT NULL DEFAULT 1,
                                created_at TEXT    NOT NULL DEFAULT (datetime('now')),
                                source     TEXT    NOT NULL DEFAULT 'manual'
                            );",
                        )
                        .ok();
                        app.manage(dictionary::DictionaryState(std::sync::Mutex::new(conn)));
                    }
                }
            }

            // ---- Initialise STT managed states ----
            // Final transcription engine (large-v3-turbo or user-configured model).
            app.manage(stt::SttState::new());
            // Partial (tier-1) transcription engine (base.en) — separate context
            // so it never shares Metal state with the final engine.
            app.manage(stt::PartialSttState::new());

            // ---- Initialise audio capture ----
            let initial_capture: Option<AudioCapture> = match AudioCapture::new(None) {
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

            // ---- Build pipeline ----
            let pipeline = Arc::new(Mutex::new(pipeline::Pipeline::new(
                app.handle().clone(),
                Arc::clone(&capture),
            )));

            // Keep capture Arc alive for the app lifetime.
            app.manage(capture);

            // ---- Warm up Ollama model in background (non-blocking) ----
            // Avoids the ~2.3 s cold-load penalty on the first dictation.
            {
                let settings_path = settings::app_settings_path(app.handle())
                    .unwrap_or_else(|_| std::path::PathBuf::from("settings.json"));
                let s = settings::load_from(&settings_path);
                if s.cleanup_enabled {
                    let url = s.ollama_url.clone();
                    let model = s.ollama_model.clone();
                    let prompt = s.cleanup_prompt.clone();
                    std::thread::Builder::new()
                        .name("flowlocal-ollama-warmup".into())
                        .spawn(move || {
                            let engine = cleanup::CleanupEngine::new(
                                &url,
                                &model,
                                prompt.as_deref(),
                            );
                            engine.warmup();
                        })
                        .ok();
                }
            }

            // ---- Create overlay window (hidden; shown during Recording) ----
            create_overlay_window(app.handle());

            // ---- Manage HotkeyState (deferred init wrapper) ----
            app.manage(HotkeyState(Mutex::new(None)));

            // ---- Read hotkey string from settings ----
            let hotkey_str = {
                let path = settings::app_settings_path(app.handle())
                    .unwrap_or_else(|_| std::path::PathBuf::from("settings.json"));
                settings::load_from(&path).hotkey
            };

            // ---- Check permissions and decide startup path ----
            let perms = permissions::current_permissions();
            log::info!(
                "[permissions] startup: mic={} ax={} im={}",
                perms.microphone,
                perms.accessibility,
                perms.input_monitoring
            );

            if permissions::can_init_pipeline(&perms) {
                // All required permissions present → start hotkey immediately.
                try_start_hotkey(&hotkey_str, app.handle(), Arc::clone(&pipeline));
            } else {
                // Missing Accessibility and/or Input Monitoring → open onboarding.
                log::info!(
                    "[permissions] required permissions missing; \
                     deferring hotkey init, opening onboarding"
                );
                open_onboarding_window(app.handle());
            }

            // ---- Emit initial permissions event to any open UI ----
            let _ = app.handle().emit("flowlocal://permissions", &perms);

            // ---- Permission-polling thread ----
            // Three-mode lifecycle:
            //
            //   Mode 1 — onboarding open: poll every 1 s.
            //     Keeps the onboarding UI status badges live as the user works
            //     through each permission card.
            //
            //   Mode 2 — onboarding closed, hotkey not yet running: poll every 5 s.
            //     Detects grants made directly in System Settings (i.e. the user
            //     dismissed onboarding without granting, then granted later).
            //     The slower interval avoids burning CPU while invisible, while
            //     still ensuring the deferred tap-init fires without an app restart.
            //
            //   Mode 3 — hotkey running AND onboarding closed: break.
            //     All required permissions granted; this thread's work is done.
            {
                let app_poll = app.handle().clone();
                let hotkey_str_poll = hotkey_str.clone();
                let pipeline_poll = Arc::clone(&pipeline);

                std::thread::Builder::new()
                    .name("flowlocal-perm-poll".into())
                    .spawn(move || {
                        loop {
                            // Determine interval before sleeping (Mode 1 vs 2).
                            let onboarding_open =
                                app_poll.get_webview_window("onboarding").is_some();
                            let interval = if onboarding_open {
                                std::time::Duration::from_secs(1)
                            } else {
                                std::time::Duration::from_secs(5)
                            };
                            std::thread::sleep(interval);

                            let p = permissions::current_permissions();
                            let _ = app_poll.emit("flowlocal://permissions", &p);

                            // Try to start the hotkey if conditions are now met.
                            let hm_state = app_poll.state::<HotkeyState>();
                            if hm_state.0.lock().unwrap_or_else(|e| e.into_inner()).is_none()
                                && permissions::can_init_pipeline(&p)
                            {
                                try_start_hotkey(
                                    &hotkey_str_poll,
                                    &app_poll,
                                    Arc::clone(&pipeline_poll),
                                );
                            }

                            // Mode 3: exit once hotkey is running and onboarding is gone.
                            let hotkey_running = hm_state
                                .0
                                .lock()
                                .unwrap_or_else(|e| e.into_inner())
                                .is_some();
                            let onboarding_open =
                                app_poll.get_webview_window("onboarding").is_some();

                            if hotkey_running && !onboarding_open {
                                log::info!(
                                    "[perm-poll] hotkey started and onboarding closed; \
                                     exiting poll loop"
                                );
                                break;
                            }
                        }
                    })
                    .ok();
            }

            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            settings::get_settings,
            settings::set_settings,
            permissions::get_permissions,
            permissions::open_permission_settings,
            permissions::request_microphone_permission,
            permissions::request_accessibility_permission,
            permissions::request_input_monitoring_permission,
            permissions::get_app_binary_path,
            cleanup::test_ollama_connection,
            dictionary::dictionary_list,
            dictionary::dictionary_add,
            dictionary::dictionary_update,
            dictionary::dictionary_delete,
            audio::list_input_devices,
        ])
        .build(tauri::generate_context!())
        .expect("error while building FlowLocal")
        .run(|app, event| {
            if let tauri::RunEvent::Exit = event {
                // Unload both whisper engines before process exit to prevent the
                // ggml-metal global-device-free SIGABRT (Handy reference §A.11).
                if let Some(stt) = app.try_state::<stt::SttState>() {
                    stt.unload();
                }
                if let Some(partial_stt) = app.try_state::<stt::PartialSttState>() {
                    partial_stt.unload();
                }
            }
        });
}
