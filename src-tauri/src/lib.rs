pub mod audio;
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
            HotkeyEvent::PressStart => pl.on_press_start(),
            HotkeyEvent::PressEnd { .. } => pl.on_press_end(),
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

            // ---- Initialise STT managed state ----
            app.manage(stt::SttState::new());

            // ---- Initialise audio capture ----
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

            // ---- Build pipeline ----
            let pipeline = Arc::new(Mutex::new(pipeline::Pipeline::new(
                app.handle().clone(),
                Arc::clone(&capture),
            )));

            // Keep capture Arc alive for the app lifetime.
            app.manage(capture);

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
            // Runs every 1 s while the onboarding window is open.
            // When Accessibility + Input Monitoring are granted, tries to start
            // the hotkey manager and then exits.
            {
                let app_poll = app.handle().clone();
                let hotkey_str_poll = hotkey_str.clone();
                let pipeline_poll = Arc::clone(&pipeline);

                std::thread::Builder::new()
                    .name("flowlocal-perm-poll".into())
                    .spawn(move || {
                        loop {
                            std::thread::sleep(std::time::Duration::from_secs(1));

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

                            // Stop when both needed permissions are granted
                            // (hotkey is running) AND onboarding is closed.
                            let hotkey_running = hm_state
                                .0
                                .lock()
                                .unwrap_or_else(|e| e.into_inner())
                                .is_some();
                            let onboarding_open =
                                app_poll.get_webview_window("onboarding").is_some();

                            if hotkey_running && !onboarding_open {
                                log::info!("[perm-poll] hotkey started and onboarding closed; exiting poll loop");
                                break;
                            }

                            // Also stop if onboarding never existed (app was fully permissioned at startup).
                            // In that case this thread just quietly exits after confirming.
                            if hotkey_running && app_poll.get_webview_window("onboarding").is_none() {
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
        ])
        .build(tauri::generate_context!())
        .expect("error while building FlowLocal")
        .run(|app, event| {
            if let tauri::RunEvent::Exit = event {
                if let Some(stt) = app.try_state::<stt::SttState>() {
                    stt.unload();
                }
            }
        });
}
