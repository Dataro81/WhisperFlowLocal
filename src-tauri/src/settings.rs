use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use tauri::Manager;

// ---- Default value functions ----

fn default_hotkey() -> String {
    "right_cmd".to_string()
}

fn default_stt_model_path() -> String {
    // Use the repo root at compile time so the default points to the models/ dir.
    let manifest_dir = env!("CARGO_MANIFEST_DIR"); // <repo>/src-tauri
    let repo_root = Path::new(manifest_dir)
        .parent()
        .unwrap_or(Path::new("."));
    repo_root
        .join("models")
        .join("ggml-large-v3-turbo.bin")
        .to_string_lossy()
        .into_owned()
}

fn default_cleanup_enabled() -> bool {
    true
}

fn default_ollama_model() -> String {
    "gemma3:4b".to_string()
}

fn default_ollama_url() -> String {
    "http://localhost:11434".to_string()
}

fn default_paste_averse_apps() -> Vec<String> {
    Vec::new()
}

fn default_app_categories() -> HashMap<String, String> {
    HashMap::new()
}

fn default_partials_enabled() -> bool {
    true
}

fn default_auto_learn() -> bool {
    true
}

fn default_partial_model_path() -> String {
    let manifest_dir = env!("CARGO_MANIFEST_DIR"); // <repo>/src-tauri
    let repo_root = Path::new(manifest_dir)
        .parent()
        .unwrap_or(Path::new("."));
    repo_root
        .join("models")
        .join("ggml-base.en.bin")
        .to_string_lossy()
        .into_owned()
}

// ---- Settings struct ----

/// Application settings persisted to
/// `~/Library/Application Support/FlowLocal/settings.json`.
///
/// Unknown JSON fields are captured in `extra` and written back verbatim on
/// save, preserving forward-compatibility with settings written by future
/// versions of the app.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Settings {
    /// Global push-to-talk hotkey identifier.
    #[serde(default = "default_hotkey")]
    pub hotkey: String,

    /// Path to the whisper.cpp GGML model binary.
    #[serde(default = "default_stt_model_path")]
    pub stt_model_path: String,

    /// Whether to run the Ollama LLM cleanup pass after transcription.
    #[serde(default = "default_cleanup_enabled")]
    pub cleanup_enabled: bool,

    /// Ollama model name to use for cleanup.
    #[serde(default = "default_ollama_model")]
    pub ollama_model: String,

    /// Ollama HTTP endpoint URL.
    #[serde(default = "default_ollama_url")]
    pub ollama_url: String,

    /// Bundle IDs of apps for which clipboard paste is skipped;
    /// char-by-char CGEvent injection is used instead.
    /// Default: empty (paste attempted for all apps).
    #[serde(default = "default_paste_averse_apps")]
    pub paste_averse_apps: Vec<String>,

    /// User-defined bundle ID → category overrides for per-app context awareness.
    ///
    /// Keys are bundle IDs (e.g., `"com.myapp.bundle"`), values are category
    /// strings: `"Email"`, `"WorkChat"`, `"PersonalChat"`, `"Code"`, `"Other"`.
    /// These override the built-in default map in [`crate::context::categorize`].
    ///
    /// Full editor UI deferred to Phase 5 polish; edit `settings.json` directly
    /// or see the README for the file location.
    #[serde(default = "default_app_categories")]
    pub app_categories: HashMap<String, String>,

    /// Custom system prompt for the Ollama cleanup pass.
    /// `None` → use the built-in default prompt from `cleanup::DEFAULT_SYSTEM_PROMPT`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cleanup_prompt: Option<String>,

    /// Whether to run the partial (tier-1) STT tick during recording.
    /// Emits `flowlocal://partial` events for the overlay while the user is speaking.
    #[serde(default = "default_partials_enabled")]
    pub partials_enabled: bool,

    /// Path to the whisper.cpp GGML model used for partial (tier-1) STT ticks.
    /// Defaults to `models/ggml-base.en.bin` — a fast, small model that keeps
    /// the tick latency under ~300 ms for short clips.
    #[serde(default = "default_partial_model_path")]
    pub partial_model_path: String,

    /// Whether to enable auto-learn: after each injection the pipeline watches
    /// the clipboard for ~30 s and creates an `enabled=0` suggestion row when
    /// the user makes a single-word correction (copying a close edit of the
    /// injected text).  Disabling this stops all clipboard-watching.
    #[serde(default = "default_auto_learn")]
    pub auto_learn: bool,

    /// The audio input device name to use for recording.
    /// `None` → use the system default microphone.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input_device: Option<String>,

    /// Unknown/future fields, preserved verbatim on rewrite.
    #[serde(flatten)]
    pub extra: HashMap<String, Value>,
}

impl Default for Settings {
    fn default() -> Self {
        Settings {
            hotkey: default_hotkey(),
            stt_model_path: default_stt_model_path(),
            cleanup_enabled: default_cleanup_enabled(),
            ollama_model: default_ollama_model(),
            ollama_url: default_ollama_url(),
            paste_averse_apps: default_paste_averse_apps(),
            cleanup_prompt: None,
            partials_enabled: default_partials_enabled(),
            partial_model_path: default_partial_model_path(),
            app_categories: default_app_categories(),
            auto_learn: default_auto_learn(),
            input_device: None,
            extra: HashMap::new(),
        }
    }
}

// ---- I/O helpers (testable without AppHandle) ----

/// Deserialize settings from `path`.
///
/// If the file is missing or cannot be read, defaults are returned.
/// Unknown fields are preserved in `Settings::extra`.
pub fn load_from(path: &Path) -> Settings {
    let bytes = match std::fs::read(path) {
        Ok(b) => b,
        Err(_) => return Settings::default(),
    };
    match serde_json::from_slice(&bytes) {
        Ok(s) => s,
        Err(e) => {
            log::warn!(
                "[settings] corrupt or unreadable settings.json ({e}); using defaults"
            );
            Settings::default()
        }
    }
}

/// Serialize `settings` to `path`, creating parent directories as needed.
pub fn save_to(path: &Path, settings: &Settings) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let json = serde_json::to_vec_pretty(settings)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
    std::fs::write(path, json)
}

// ---- Tauri path helper ----

/// Returns the canonical settings.json path for the running app.
///
/// Resolves to `~/Library/Application Support/FlowLocal/settings.json` on macOS,
/// `~/.local/share/FlowLocal/settings.json` on Linux, etc.
pub fn app_settings_path(_app: &tauri::AppHandle) -> Result<PathBuf, String> {
    dirs::data_dir()
        .ok_or_else(|| "Unable to determine data directory".to_string())
        .map(|d| d.join("FlowLocal").join("settings.json"))
}

// ---- Tauri commands ----

/// Read current settings (file-backed, with defaults for missing fields).
#[tauri::command]
pub fn get_settings(app: tauri::AppHandle) -> Result<Settings, String> {
    let path = app_settings_path(&app)?;
    Ok(load_from(&path))
}

/// Persist updated settings.
///
/// Validates `ollama_url` (must be a localhost URL) and, when the hotkey string
/// changes, immediately rebinds the CGEventTap via [`crate::HotkeyState`].
#[tauri::command]
pub fn set_settings(app: tauri::AppHandle, settings: Settings) -> Result<(), String> {
    // ── Localhost validation ──────────────────────────────────────────────────
    // Reject non-localhost Ollama URLs — the webview must not call arbitrary
    // remote servers.  This is the primary enforcement point; CleanupEngine and
    // CommandEngine add defence-in-depth guards at call time.
    if !crate::cleanup::is_localhost_url(&settings.ollama_url) {
        return Err(format!(
            "Only localhost Ollama URLs are supported (got '{}').  \
             Use http://localhost:11434 or http://127.0.0.1:11434.",
            settings.ollama_url
        ));
    }

    let path = app_settings_path(&app)?;

    // ── Hotkey rebind ─────────────────────────────────────────────────────────
    // If the hotkey string changed, rebind the CGEventTap immediately so the
    // user doesn't have to restart the app.  The not-yet-initialized case
    // (permissions not yet granted) is handled gracefully: the new hotkey will
    // be used when try_start_hotkey fires.
    let old_hotkey = load_from(&path).hotkey;
    let new_hotkey = settings.hotkey.clone();

    save_to(&path, &settings).map_err(|e| e.to_string())?;

    if old_hotkey != new_hotkey {
        let hm_state = app.state::<crate::HotkeyState>();
        let guard = hm_state.0.lock().unwrap_or_else(|e| e.into_inner());
        match guard.as_ref() {
            Some(manager) => {
                if let Err(e) = manager.rebind(&new_hotkey) {
                    log::warn!(
                        "[settings] hotkey rebind failed ({e}); \
                         new hotkey '{}' will apply on restart",
                        new_hotkey
                    );
                    // Don't fail the save — the setting is persisted and applies on restart.
                } else {
                    log::info!("[settings] hotkey rebound to '{}' immediately", new_hotkey);
                }
            }
            None => {
                // Hotkey manager not yet started (Input Monitoring not yet granted).
                // New hotkey will be used when try_start_hotkey succeeds.
                log::debug!(
                    "[settings] hotkey manager not yet running; \
                     '{}' will apply when Input Monitoring is granted",
                    new_hotkey
                );
            }
        }
    }

    Ok(())
}

// ---- Unit tests ----

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    fn tmp_path(subdir: &str, filename: &str) -> PathBuf {
        let base = std::env::temp_dir().join("flowlocal_tests").join(subdir);
        std::fs::create_dir_all(&base).unwrap();
        base.join(filename)
    }

    // Round-trip: write then read back and confirm all fields survive.
    #[test]
    fn test_settings_round_trip() {
        let path = tmp_path("round_trip", "settings.json");

        let original = Settings {
            hotkey: "left_option".to_string(),
            stt_model_path: "/tmp/model.bin".to_string(),
            cleanup_enabled: false,
            ollama_model: "llama3:8b".to_string(),
            ollama_url: "http://localhost:11435".to_string(),
            paste_averse_apps: vec![],
            cleanup_prompt: Some("custom prompt".to_string()),
            partials_enabled: false,
            partial_model_path: "/tmp/base.en.bin".to_string(),
            app_categories: HashMap::new(),
            auto_learn: false,
            input_device: Some("Test Mic".to_string()),
            extra: HashMap::new(),
        };

        save_to(&path, &original).expect("save_to failed");
        let loaded = load_from(&path);

        assert_eq!(loaded.hotkey, "left_option");
        assert_eq!(loaded.stt_model_path, "/tmp/model.bin");
        assert!(!loaded.cleanup_enabled);
        assert_eq!(loaded.ollama_model, "llama3:8b");
        assert_eq!(loaded.ollama_url, "http://localhost:11435");
        assert_eq!(loaded.cleanup_prompt.as_deref(), Some("custom prompt"));
        assert_eq!(loaded.input_device.as_deref(), Some("Test Mic"));
    }

    // Defaults: missing file returns sane defaults.
    #[test]
    fn test_settings_defaults_on_missing_file() {
        let path = tmp_path("defaults", "nonexistent_settings.json");
        // Make sure it doesn't exist
        let _ = std::fs::remove_file(&path);

        let settings = load_from(&path);

        assert_eq!(settings.hotkey, "right_cmd");
        assert!(settings.cleanup_enabled);
        assert_eq!(settings.ollama_model, "gemma3:4b");
        assert_eq!(settings.ollama_url, "http://localhost:11434");
        assert!(settings.stt_model_path.ends_with("models/ggml-large-v3-turbo.bin"));
        assert!(settings.cleanup_prompt.is_none());
    }

    // Unknown-field preservation: extra keys written by a future version survive a
    // load-then-save cycle without being dropped.
    #[test]
    fn test_unknown_fields_preserved() {
        let path = tmp_path("unknown_fields", "settings.json");

        // Write JSON with an unknown field "future_feature".
        let raw = serde_json::json!({
            "hotkey": "right_cmd",
            "stt_model_path": "/tmp/model.bin",
            "cleanup_enabled": true,
            "ollama_model": "gemma3:4b",
            "ollama_url": "http://localhost:11434",
            "future_feature": "some_value",
            "future_nested": { "key": 42 }
        });
        std::fs::write(&path, serde_json::to_vec_pretty(&raw).unwrap()).unwrap();

        // Load and immediately save back.
        let settings = load_from(&path);
        assert!(
            settings.extra.contains_key("future_feature"),
            "future_feature should be captured in extra"
        );
        assert!(
            settings.extra.contains_key("future_nested"),
            "future_nested should be captured in extra"
        );

        save_to(&path, &settings).unwrap();

        // Re-read the raw JSON and verify the unknown fields survived.
        let bytes = std::fs::read(&path).unwrap();
        let reloaded: serde_json::Value = serde_json::from_slice(&bytes).unwrap();

        assert_eq!(reloaded["future_feature"], "some_value");
        assert_eq!(reloaded["future_nested"]["key"], 42);
    }

    // input_device = None must not appear in serialized JSON (skip_serializing_if).
    #[test]
    fn test_input_device_none_omitted_from_json() {
        let path = tmp_path("input_device_none", "settings.json");

        let settings = Settings {
            input_device: None,
            ..Settings::default()
        };

        save_to(&path, &settings).expect("save_to failed");
        let bytes = std::fs::read(&path).unwrap();
        let json_str = std::str::from_utf8(&bytes).unwrap();
        assert!(
            !json_str.contains("input_device"),
            "input_device key should be absent from JSON when None, got: {}",
            json_str
        );
    }

    // input_device = Some(...) must survive a save → load round-trip.
    #[test]
    fn test_input_device_some_round_trips() {
        let path = tmp_path("input_device_some", "settings.json");

        let settings = Settings {
            input_device: Some("MacBook Pro Microphone".to_string()),
            ..Settings::default()
        };

        save_to(&path, &settings).expect("save_to failed");
        let loaded = load_from(&path);
        assert_eq!(
            loaded.input_device,
            Some("MacBook Pro Microphone".to_string())
        );
    }
}
