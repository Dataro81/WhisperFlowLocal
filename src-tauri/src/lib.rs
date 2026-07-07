pub mod hotkey;
pub mod settings;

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

            // ---- Start global push-to-talk hotkey ----
            // Load settings to get the configured hotkey string.
            let hotkey_str = {
                let path = settings::app_settings_path(app.handle())
                    .unwrap_or_else(|_| std::path::PathBuf::from("settings.json"));
                settings::load_from(&path).hotkey
            };

            let app_handle = app.handle().clone();
            match HotkeyManager::start(&hotkey_str, move |event| {
                match &event {
                    HotkeyEvent::PressStart => {
                        log::info!("[hotkey] press start → Recording");
                        let _ = set_tray_state(&app_handle, TrayState::Recording);
                    }
                    HotkeyEvent::PressEnd { mode } => {
                        log::info!("[hotkey] press end (mode={:?}) → Idle", mode);
                        let _ = set_tray_state(&app_handle, TrayState::Idle);
                    }
                }
            }) {
                Ok(manager) => {
                    log::info!("[hotkey] push-to-talk hotkey '{}' registered", hotkey_str);
                    app.manage(manager);
                }
                Err(e) => {
                    // Non-fatal: Accessibility / Input Monitoring not yet granted.
                    // The app still runs; the user must grant the permission and restart.
                    log::warn!(
                        "[hotkey] could not start hotkey listener ({}); \
                         grant Accessibility permission and restart",
                        e
                    );
                }
            }

            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            settings::get_settings,
            settings::set_settings,
        ])
        .run(tauri::generate_context!())
        .expect("error while running FlowLocal");
}
