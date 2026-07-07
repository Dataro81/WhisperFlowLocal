//! macOS permission checks and System Settings deep-link helpers.
//!
//! ARCHITECTURE.md contract:
//!   `get_permissions` → `{microphone, accessibility, input_monitoring}: bool`
//!   `open_permission_settings(kind)` → opens System Settings pane.
//!
//! `can_init_pipeline()` is the deferred-init gate: hotkey tap + injection
//! require Accessibility + Input Monitoring. Microphone is checked separately
//! (STT degrades gracefully if missing; it does NOT block the pipeline).
//!
//! ### Plugin integration (tauri-plugin-macos-permissions 2.x)
//! The plugin exposes `check_*` and `request_*` async Tauri commands for
//! accessibility, input_monitoring, and microphone.  `current_permissions()`
//! must remain synchronous (called from a std::thread poll loop and from
//! the synchronous `setup` callback), so we use the same underlying FFI that
//! the plugin wraps rather than calling the plugin's async command functions:
//!
//! | Permission       | Plugin uses          | We use (equivalent)              |
//! |------------------|----------------------|----------------------------------|
//! | Accessibility    | application_is_trusted (macos-accessibility-client) | `AXIsProcessTrusted()` (same API) |
//! | Input Monitoring | `IOHIDCheckAccess(1)` (IOKit)    | `IOHIDCheckAccess(1)` (IOKit) — **switched from CGPreflightListenEventAccess to match plugin** |
//! | Microphone       | AVCaptureDevice authorizationStatusForMediaType:@"soun" | same objc2 call |
//!
//! For **requesting** microphone access, we delegate to the plugin's
//! `request_microphone_permission()` which issues the real TCC prompt.
//! Accessibility and Input Monitoring cannot be prompted programmatically
//! (or prompt only fires once); we deep-link to System Settings instead.

use serde::{Deserialize, Serialize};

// ── Force-link AVFoundation (macOS only) ─────────────────────────────────────

#[cfg(target_os = "macos")]
#[link(name = "AVFoundation", kind = "framework")]
extern "C" {}

// ── Accessibility check (ApplicationServices / AXIsProcessTrusted) ──────────
// Direct FFI equivalent to the plugin's `application_is_trusted()` from the
// macos-accessibility-client crate — both call AXIsProcessTrusted(WithOptions).
// We use direct FFI so current_permissions() stays synchronous.

#[cfg(target_os = "macos")]
#[link(name = "ApplicationServices", kind = "framework")]
extern "C" {
    fn AXIsProcessTrusted() -> bool;
}

fn ax_is_trusted() -> bool {
    #[cfg(target_os = "macos")]
    {
        unsafe { AXIsProcessTrusted() }
    }
    #[cfg(not(target_os = "macos"))]
    {
        true
    }
}

// ── Input Monitoring check (IOKit / IOHIDCheckAccess) ────────────────────────
// Matches tauri-plugin-macos-permissions 2.x `check_input_monitoring_permission`
// which uses `IOHIDCheckAccess(1)` — return value 0 means Allowed.
// (Previous implementation used CGPreflightListenEventAccess from CoreGraphics;
// IOHIDCheckAccess is the authoritative TCC source for this permission.)

#[cfg(target_os = "macos")]
#[link(name = "IOKit", kind = "framework")]
extern "C" {
    fn IOHIDCheckAccess(request: u32) -> u32;
}

fn check_input_monitoring() -> bool {
    #[cfg(target_os = "macos")]
    {
        // IOHIDCheckAccess returns 0 == Allowed, 1 == Denied, 2 == NotDetermined
        unsafe { IOHIDCheckAccess(1) == 0 }
    }
    #[cfg(not(target_os = "macos"))]
    {
        true
    }
}

// ── Microphone check (AVFoundation / ObjC runtime) ───────────────────────────
// Identical implementation to tauri-plugin-macos-permissions
// `check_microphone_permission`: AVCaptureDevice authorizationStatusForMediaType:
// @"soun", status 3 == AVAuthorizationStatusAuthorized.
// Used directly here so current_permissions() stays synchronous;
// the plugin's version is async only because Tauri commands must be async.

fn check_microphone() -> bool {
    #[cfg(target_os = "macos")]
    {
        use objc2::runtime::AnyClass;
        use objc2_foundation::NSString;

        unsafe {
            let cls = match AnyClass::get(c"AVCaptureDevice") {
                Some(c) => c,
                None => {
                    log::warn!("[permissions] AVCaptureDevice class not found");
                    return false;
                }
            };

            // AVMediaTypeAudio = @"soun"
            let media_type = NSString::from_str("soun");

            // [AVCaptureDevice authorizationStatusForMediaType:@"soun"]
            // AVAuthorizationStatus: 0=NotDetermined, 1=Restricted, 2=Denied, 3=Authorized
            let status: isize =
                objc2::msg_send![cls, authorizationStatusForMediaType: &*media_type];
            status == 3
        }
    }
    #[cfg(not(target_os = "macos"))]
    {
        true
    }
}

// ── Public API ────────────────────────────────────────────────────────────────

/// Current status of the three required permissions.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PermissionStatus {
    pub microphone: bool,
    pub accessibility: bool,
    pub input_monitoring: bool,
}

/// Query all three permission statuses without triggering any system dialogs.
pub fn current_permissions() -> PermissionStatus {
    PermissionStatus {
        microphone: check_microphone(),
        accessibility: ax_is_trusted(),
        input_monitoring: check_input_monitoring(),
    }
}

/// Returns `true` if the pipeline can be started.
///
/// Hotkey tap (Input Monitoring) + text injection (Accessibility) are both
/// required. Microphone is NOT in this gate — `AudioCapture::new()` handles
/// the mic gracefully, and STT will surface a clear error if mic is denied.
pub fn can_init_pipeline(status: &PermissionStatus) -> bool {
    status.accessibility && status.input_monitoring
}

// ── Tauri commands ─────────────────────────────────────────────────────────────

/// Return the current status of the three required permissions.
/// Never triggers a system dialog; safe to call frequently.
#[tauri::command]
pub fn get_permissions() -> PermissionStatus {
    current_permissions()
}

/// Which System Settings pane to open.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PermissionKind {
    Microphone,
    Accessibility,
    InputMonitoring,
}

/// Open the System Settings pane for the specified permission.
/// Uses the macOS 13+ deep-link URL scheme.
#[tauri::command]
pub fn open_permission_settings(kind: PermissionKind) -> Result<(), String> {
    let url = match kind {
        PermissionKind::Microphone =>
            "x-apple.systempreferences:com.apple.Privacy-Microphone",
        PermissionKind::Accessibility =>
            "x-apple.systempreferences:com.apple.Privacy-Accessibility",
        PermissionKind::InputMonitoring =>
            "x-apple.systempreferences:com.apple.Privacy-ListenEvent",
    };
    std::process::Command::new("open")
        .arg(url)
        .spawn()
        .map(|_| ())
        .map_err(|e| format!("Failed to open System Settings: {e}"))
}

/// Trigger the macOS TCC prompt for Microphone access.
///
/// Routes through `tauri_plugin_macos_permissions::request_microphone_permission`
/// which calls `[AVCaptureDevice requestAccessForMediaType:@"soun" completionHandler:]`.
/// The TCC dialog is modal; the command returns once it is dismissed.
/// Re-query `get_permissions` after this call to read the updated status.
///
/// Note: Accessibility and Input Monitoring cannot be granted via a programmatic
/// prompt (TCC only allows prompting once; subsequent calls are no-ops).
/// Those permissions use the System Settings deep-link (`open_permission_settings`).
#[tauri::command]
pub async fn request_microphone_permission() -> Result<(), String> {
    tauri_plugin_macos_permissions::request_microphone_permission().await
}

// ── Unit tests ────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    fn perms(mic: bool, ax: bool, im: bool) -> PermissionStatus {
        PermissionStatus {
            microphone: mic,
            accessibility: ax,
            input_monitoring: im,
        }
    }

    #[test]
    fn all_granted_allows_pipeline_init() {
        assert!(can_init_pipeline(&perms(true, true, true)));
    }

    #[test]
    fn missing_accessibility_prevents_pipeline_init() {
        assert!(!can_init_pipeline(&perms(true, false, true)));
    }

    #[test]
    fn missing_input_monitoring_prevents_pipeline_init() {
        assert!(!can_init_pipeline(&perms(true, true, false)));
    }

    #[test]
    fn microphone_alone_not_enough_for_pipeline_init() {
        assert!(!can_init_pipeline(&perms(true, false, false)));
    }

    #[test]
    fn microphone_not_required_for_pipeline_init() {
        // Hotkey tap + injection don't need microphone; STT gracefully degrades.
        assert!(
            can_init_pipeline(&perms(false, true, true)),
            "pipeline init must not require microphone"
        );
    }

    #[test]
    fn all_missing_prevents_pipeline_init() {
        assert!(!can_init_pipeline(&perms(false, false, false)));
    }

    #[test]
    fn only_accessibility_prevents_init() {
        assert!(!can_init_pipeline(&perms(false, true, false)));
    }

    #[test]
    fn only_input_monitoring_prevents_init() {
        assert!(!can_init_pipeline(&perms(false, false, true)));
    }
}
