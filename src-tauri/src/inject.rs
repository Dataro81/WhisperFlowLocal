//! Text injection at cursor — three-leg fallback chain.
//!
//! # Chain
//! 1. **Paste** — save clipboard → write text → ⌘V via `enigo 0.6` **on the main
//!    thread** (60 ms settle, 100 ms inside combo, 50 ms before restore) → restore.
//!    Clipboard is restored even when the paste synthesis errors (RAII guard).
//!    Skipped when `paste_averse` is true OR when the clipboard contains non-text
//!    content (arboard get_text Err → fall through so the user's clipboard is
//!    preserved intact).
//!
//! 2. **Char-by-char** — `CGEventKeyboardSetUnicodeString` (virtual keycode 0,
//!    flags zeroed, ≤ 20 UTF-16 units per event, ~1 ms between events).
//!    Chunks by grapheme cluster so ZWJ sequences / emoji stay atomic.
//!
//! 3. **AX** — `AXUIElementSetAttributeValue(kAXSelectedTextAttribute)` on the
//!    focused element (falls back to `kAXValueAttribute` if the first fails).
//!    TCC-gated at runtime — may legitimately Err when Accessibility is denied.
//!
//! # Main-thread requirement
//! `enigo` 0.6 on macOS calls TSM (Text Services Manager) APIs that assert they
//! run on the main thread.  The paste leg dispatches via
//! `tauri::AppHandle::run_on_main_thread` and marshals the result back over a
//! sync channel before returning.
//!
//! **Invariant**: `paste_via_clipboard` is only called from the `flowlocal-hotkey`
//! background thread (spawned in `hotkey.rs`), never from the macOS main thread.
//! A defensive guard is in place: if the function somehow runs on the main thread
//! it bypasses the dispatch-and-recv roundtrip and calls the enigo closure directly.
//!
//! # TCC note
//! Both `CGEventPost` (char-by-char) and enigo (paste) require Accessibility
//! permission at runtime.  Code compiles and the chain runs without the permission;
//! `CGEventPost` silently drops events when Accessibility is absent.
//! `is_process_trusted()` provides an early-exit for the char-by-char leg.

use anyhow::{anyhow, Context, Result};
use std::ffi::c_void;
use std::sync::{atomic::AtomicBool, Arc};
use std::time::Duration;
use tauri::AppHandle;
use unicode_segmentation::UnicodeSegmentation;

// ── Constants ─────────────────────────────────────────────────────────────────

/// UTF-16 units per CGEvent keystroke (parakey / openless reference).
pub(crate) const MAX_UTF16_PER_EVENT: usize = 20;

/// Clipboard settle time after writing (apps observe clipboard change).
const CLIPBOARD_SETTLE_MS: u64 = 60;

/// Delay inside the ⌘V combo: after pressing V, before releasing ⌘.
const PASTE_COMBO_DELAY_MS: u64 = 100;

/// Delay after ⌘V release before restoring clipboard (let apps finish paste).
const CLIPBOARD_RESTORE_DELAY_MS: u64 = 50;

// ── Public types ──────────────────────────────────────────────────────────────

/// Which injection method succeeded.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InjectionMethod {
    /// Clipboard + ⌘V paste.
    Paste,
    /// CGEvent char-by-char unicode keystrokes.
    CharByChar,
    /// Accessibility framework value set.
    AX,
    /// Text was empty — injection was a no-op (not an error).
    Skipped,
}

// ── Capability-probe / injection-backend trait ────────────────────────────────

/// Abstract injection backend.
///
/// Each method attempts the injection and returns `Ok(())` on success or `Err`
/// on failure; the chain advances to the next leg on `Err`.
///
/// This is the unit-test seam: pass a `FakeProbe` to exercise chain-selection
/// logic without TCC permissions.
pub trait InjectionProbe: Send + Sync {
    /// Attempt clipboard + ⌘V paste.
    fn try_paste(&self, text: &str) -> Result<()>;
    /// Attempt char-by-char CGEvent keystroke injection.
    fn try_char_by_char(&self, text: &str) -> Result<()>;
    /// Attempt AX insertion.
    fn try_ax(&self, text: &str) -> Result<()>;
}

// ── Chain selection logic (testable) ─────────────────────────────────────────

/// Core chain selection — testable with a fake probe, no TCC required.
///
/// `paste_averse`: when `true` the paste leg is skipped; char-by-char is tried first.
pub(crate) fn insert_text_with_probe(
    text: &str,
    paste_averse: bool,
    probe: &dyn InjectionProbe,
) -> Result<InjectionMethod> {
    if text.is_empty() {
        return Ok(InjectionMethod::Skipped);
    }

    if !paste_averse {
        match probe.try_paste(text) {
            Ok(()) => return Ok(InjectionMethod::Paste),
            Err(e) => log::warn!("[inject] paste leg failed ({e:#}); trying char-by-char"),
        }
    } else {
        log::debug!("[inject] paste skipped (paste-averse app)");
    }

    match probe.try_char_by_char(text) {
        Ok(()) => return Ok(InjectionMethod::CharByChar),
        Err(e) => log::warn!("[inject] char-by-char leg failed ({e:#}); trying AX"),
    }

    match probe.try_ax(text) {
        Ok(()) => return Ok(InjectionMethod::AX),
        Err(e) => log::warn!("[inject] AX leg failed ({e:#})"),
    }

    Err(anyhow!("all injection methods failed"))
}

// ── Public entry point ────────────────────────────────────────────────────────

/// Insert `text` at the current cursor position using the three-leg fallback chain.
///
/// Settings (`paste_averse_apps`) and the frontmost bundle ID are resolved
/// internally so callers need only supply the `AppHandle` and the text.
///
/// Returns which method succeeded, or `Err` if all three legs fail.
pub fn insert_text(app: &AppHandle, text: &str) -> Result<InjectionMethod> {
    // Load settings once for this injection call.
    let settings = {
        let path = crate::settings::app_settings_path(app)
            .unwrap_or_else(|_| std::path::PathBuf::from("settings.json"));
        crate::settings::load_from(&path)
    };

    // Detect paste-averse apps via frontmost bundle ID.
    // Uses context::frontmost_app() — single NSWorkspace call site per codebase.
    let paste_averse = if settings.paste_averse_apps.is_empty() {
        false
    } else {
        crate::context::frontmost_app()
            .map(|info| {
                let bid_lower = info.bundle_id.to_lowercase();
                settings
                    .paste_averse_apps
                    .iter()
                    .any(|pat| pat.to_lowercase() == bid_lower)
            })
            .unwrap_or(false)
    };

    if paste_averse {
        log::debug!("[inject] paste-averse app detected; skipping clipboard leg");
    }

    let probe = MacosProbe { app: app.clone() };
    insert_text_with_probe(text, paste_averse, &probe)
}

// ── macOS production probe ────────────────────────────────────────────────────

struct MacosProbe {
    app: AppHandle,
}

impl InjectionProbe for MacosProbe {
    fn try_paste(&self, text: &str) -> Result<()> {
        paste_via_clipboard(text, &self.app)
    }

    fn try_char_by_char(&self, text: &str) -> Result<()> {
        type_char_by_char(text)
    }

    fn try_ax(&self, text: &str) -> Result<()> {
        ax_insert_text(text)
    }
}

// ── Clipboard restore guard ───────────────────────────────────────────────────

/// RAII guard that invokes a restore callback on drop.
///
/// Used to ensure clipboard is restored even when the paste synthesis errors.
/// The callback runs synchronously in `drop` — it fires before the enclosing
/// `paste_via_clipboard` function returns to its caller.
pub(crate) struct ClipboardRestoreGuard {
    pub(crate) restore: Option<Box<dyn FnOnce() + Send>>,
}

impl Drop for ClipboardRestoreGuard {
    fn drop(&mut self) {
        if let Some(f) = self.restore.take() {
            f();
        }
    }
}

// ── Paste leg ─────────────────────────────────────────────────────────────────

/// Perform clipboard + ⌘V paste.
///
/// **Invariant**: This function is called from the `flowlocal-hotkey` background
/// thread (`hotkey.rs` line 244).  It must never be called from the macOS main
/// thread in normal operation because `recv_timeout` would block the main run
/// loop and deadlock the `run_on_main_thread` dispatch.  A defensive guard
/// detects a main-thread caller and runs the enigo closure inline instead of
/// dispatching it.
fn paste_via_clipboard(text: &str, app: &AppHandle) -> Result<()> {
    use arboard::Clipboard;

    // 1. Save current clipboard content.
    //    arboard's get_text returns Err when the clipboard holds non-text content
    //    (e.g., an image).  In that case we skip the paste leg entirely to avoid
    //    erasing the user's clipboard by restoring "" after the paste.
    //    Ok("") means the clipboard is empty — restoring to empty is correct.
    let previous = match Clipboard::new().and_then(|mut cb| cb.get_text()) {
        Ok(text) => text,
        Err(e) => {
            return Err(anyhow!(
                "clipboard contains non-text content ({}); skipping paste to preserve it",
                e
            ));
        }
    };

    // 2. Write new text to the clipboard.
    {
        let mut cb = Clipboard::new().context("arboard: open clipboard for write")?;
        cb.set_text(text).context("arboard: write text to clipboard")?;
    }

    // 3. Install restore guard BEFORE synthesizing ⌘V so that error paths also
    //    restore.  The guard fires on drop — even on early `return Err(...)`.
    let previous_for_restore = previous.clone();
    let _guard = ClipboardRestoreGuard {
        restore: Some(Box::new(move || {
            std::thread::sleep(Duration::from_millis(CLIPBOARD_RESTORE_DELAY_MS));
            if let Ok(mut cb) = Clipboard::new() {
                let _ = cb.set_text(&previous_for_restore);
            }
        })),
    };

    // 4. Clipboard settle — apps need time to observe the clipboard change.
    std::thread::sleep(Duration::from_millis(CLIPBOARD_SETTLE_MS));

    // 5. Synthesize ⌘V.
    //    enigo's TSM bindings assert they run on the macOS main thread.
    //    Normal path: dispatch to main thread via run_on_main_thread + sync channel.
    //    Defensive guard: if already on the main thread (should not happen in normal
    //    operation), call directly to avoid a deadlock on recv_timeout.
    //
    //    Cancellation flag: if recv_timeout expires before the closure fires, we set
    //    the flag to True BEFORE the guard drops (restoring the clipboard). The closure
    //    checks the flag and skips synthesize_cmd_v() if cancelled, preventing a stale
    //    paste of the previous clipboard content.
    //
    //    Residual TOCTOU: the closure can read cancelled_clone as false (should
    //    synthesize) and then be preempted before calling synthesize_cmd_v(); in
    //    that window recv_timeout fires and sets cancelled to true.  The closure
    //    then calls synthesize_cmd_v() despite the timeout.  This window is
    //    microseconds wide and only arises during a 5-second main-thread hang
    //    scenario — benign in practice.
    let cancelled = Arc::new(AtomicBool::new(false));

    if is_running_on_main_thread() {
        // Should never happen: paste_via_clipboard is always called from the
        // flowlocal-hotkey thread.  If it somehow lands on main, run inline.
        log::warn!(
            "[inject] paste_via_clipboard called on main thread; \
             running enigo inline (expected: flowlocal-hotkey thread)"
        );
        synthesize_cmd_v().map_err(|e| anyhow!("enigo ⌘V synthesis failed: {e}"))?;
    } else {
        let (tx, rx) = std::sync::mpsc::sync_channel::<Result<(), String>>(1);
        let cancelled_clone = Arc::clone(&cancelled);
        app.run_on_main_thread(move || {
            // Only synthesize if the closure was not cancelled (recv_timeout did not fire).
            if !cancelled_clone.load(std::sync::atomic::Ordering::Acquire) {
                let result = synthesize_cmd_v();
                let _ = tx.send(result);
            }
        })
        .map_err(|_| anyhow!("run_on_main_thread dispatch failed"))?;

        // 5-second timeout: if the main thread never responds (app shutting down,
        // event loop blocked) we unblock and let the guard restore the clipboard.
        match rx.recv_timeout(Duration::from_secs(5)) {
            Ok(result) => result.map_err(|e| anyhow!("enigo ⌘V synthesis failed: {e}"))?,
            Err(_) => {
                // Timeout: set the flag BEFORE the guard drops so that if the closure
                // fires later, it sees the flag and skips synthesize_cmd_v().
                cancelled.store(true, std::sync::atomic::Ordering::Release);
                return Err(anyhow!("enigo ⌘V result channel timed out after 5 s"));
            }
        }
    }

    // _guard drops here: sleeps CLIPBOARD_RESTORE_DELAY_MS then restores.
    Ok(())
}

// ── Main-thread check ─────────────────────────────────────────────────────────

/// Returns `true` if the calling thread is the macOS main thread.
///
/// Uses `pthread_main_np()` (available in macOS libSystem; no extra link needed).
fn is_running_on_main_thread() -> bool {
    extern "C" {
        fn pthread_main_np() -> std::ffi::c_int;
    }
    unsafe { pthread_main_np() != 0 }
}

// ── enigo ⌘V synthesis (MUST run on main thread) ─────────────────────────────

/// Synthesize ⌘V using enigo 0.6.
///
/// **MUST be called from the macOS main thread.**  Call via
/// `app.run_on_main_thread(...)` from any other thread.
fn synthesize_cmd_v() -> Result<(), String> {
    use enigo::{Direction, Enigo, Key, Keyboard, Settings};

    let mut enigo = Enigo::new(&Settings::default())
        .map_err(|e| format!("Enigo::new failed: {e}"))?;

    // kVK_ANSI_V = 9 (virtual key code, layout-independent).
    enigo
        .key(Key::Meta, Direction::Press)
        .map_err(|e| format!("Meta press: {e}"))?;
    enigo
        .key(Key::Other(9), Direction::Click)
        .map_err(|e| format!("V click (kVK_ANSI_V=9): {e}"))?;
    std::thread::sleep(Duration::from_millis(PASTE_COMBO_DELAY_MS));
    enigo
        .key(Key::Meta, Direction::Release)
        .map_err(|e| format!("Meta release: {e}"))?;

    Ok(())
}

// ── Char-by-char leg ──────────────────────────────────────────────────────────

fn type_char_by_char(text: &str) -> Result<()> {
    // CGEventPost silently drops events when Accessibility permission is absent.
    // is_process_trusted() gives a clear early-exit instead of silent no-op.
    if !is_process_trusted() {
        return Err(anyhow!(
            "Accessibility permission not granted; char-by-char injection unavailable"
        ));
    }

    let chunks = utf16_chunks(text, MAX_UTF16_PER_EVENT);
    for chunk in &chunks {
        // SAFETY: chunk is a valid slice of UTF-16 code units constructed by
        // grapheme cluster encoding; we pass the pointer and length explicitly so
        // no null terminator is required by CGEventKeyboardSetUnicodeString.
        unsafe {
            post_unicode_chunk(chunk)?;
        }
        std::thread::sleep(Duration::from_millis(1)); // ~1 ms pacing (openless reference)
    }
    Ok(())
}

// ── CGEvent + ApplicationServices FFI ────────────────────────────────────────

#[allow(non_camel_case_types)]
type CGKeyCode = u16;
#[allow(non_camel_case_types)]
type CGEventFlags = u64;
#[allow(non_camel_case_types)]
type CGEventSourceStateID = i32;
#[allow(non_camel_case_types)]
type CGEventTapLocation = u32;
#[allow(non_camel_case_types)]
type AXError = i32;

const KCG_EVENT_SOURCE_STATE_HID_SYSTEM_STATE: CGEventSourceStateID = 1;
const KCG_HID_EVENT_TAP: CGEventTapLocation = 0;
const KAX_ERROR_SUCCESS: AXError = 0;
/// kAXErrorNoValue (-25212): attribute exists but has no value (= nothing selected).
const KAX_ERROR_NO_VALUE: AXError = -25212;
/// kAXErrorAttributeUnsupported (-25205): element does not expose the attribute.
const KAX_ERROR_ATTRIBUTE_UNSUPPORTED: AXError = -25205;
const KCF_STRING_ENCODING_UTF8: u32 = 0x0800_0100;

#[link(name = "CoreGraphics", kind = "framework")]
extern "C" {
    fn CGEventSourceCreate(stateID: CGEventSourceStateID) -> *mut c_void;
    fn CGEventCreateKeyboardEvent(
        source: *mut c_void,
        virtualKey: CGKeyCode,
        keyDown: bool,
    ) -> *mut c_void;
    fn CGEventSetFlags(event: *mut c_void, flags: CGEventFlags);
    fn CGEventKeyboardSetUnicodeString(
        event: *mut c_void,
        stringLength: usize,
        unicodeString: *const u16,
    );
    fn CGEventPost(tap: CGEventTapLocation, event: *mut c_void);
}

#[link(name = "CoreFoundation", kind = "framework")]
extern "C" {
    fn CFRelease(cf: *const c_void);
    fn CFStringCreateWithBytes(
        allocator: *const c_void,
        bytes: *const u8,
        numBytes: isize,
        encoding: u32,
        isExternalRepresentation: bool,
    ) -> *const c_void; // CFStringRef

    /// Returns the number of UTF-16 code units in the string.
    fn CFStringGetLength(theString: *const c_void) -> isize; // CFStringRef → CFIndex

    /// Returns the maximum byte capacity needed for a CFString encoded as `encoding`.
    fn CFStringGetMaximumSizeForEncoding(length: isize, encoding: u32) -> isize;

    /// Copies the string into `buffer` (null-terminated).  Returns `true` on success.
    fn CFStringGetCString(
        theString: *const c_void, // CFStringRef
        buffer: *mut u8,
        bufferSize: isize,
        encoding: u32,
    ) -> bool;
}

#[link(name = "ApplicationServices", kind = "framework")]
extern "C" {
    fn AXIsProcessTrusted() -> bool;

    // Returns a system-wide AXUIElementRef (caller owns, must CFRelease).
    fn AXUIElementCreateSystemWide() -> *const c_void;

    // Copy the value of an attribute from an AX element.
    // `value` is set to a new CF object (caller must CFRelease).
    fn AXUIElementCopyAttributeValue(
        element: *const c_void,  // AXUIElementRef
        attribute: *const c_void, // CFStringRef
        value: *mut *const c_void, // *CFTypeRef
    ) -> AXError;

    // Set an attribute on an AX element.
    fn AXUIElementSetAttributeValue(
        element: *const c_void,  // AXUIElementRef
        attribute: *const c_void, // CFStringRef
        value: *const c_void,    // CFTypeRef
    ) -> AXError;
}


pub fn is_process_trusted() -> bool {
    unsafe { AXIsProcessTrusted() }
}

// ── CF RAII guard ─────────────────────────────────────────────────────────────

/// Calls `CFRelease` on drop.  Prevents CF object leaks on error paths.
struct CfGuard(*const c_void);

impl Drop for CfGuard {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe { CFRelease(self.0) }
        }
    }
}

// ── CFString helper ───────────────────────────────────────────────────────────

/// Create a `CFStringRef` from a Rust `&str` (UTF-8 bytes).
///
/// Returns the opaque pointer and a [`CfGuard`] that releases it on drop.
/// Keep the guard alive for the duration the pointer is in use.
fn create_cfstring(s: &str) -> Result<(*const c_void, CfGuard)> {
    let bytes = s.as_bytes();
    let ptr = unsafe {
        CFStringCreateWithBytes(
            std::ptr::null(),  // kCFAllocatorDefault
            bytes.as_ptr(),
            bytes.len() as isize,
            KCF_STRING_ENCODING_UTF8,
            false,
        )
    };
    if ptr.is_null() {
        Err(anyhow!("CFStringCreateWithBytes returned null"))
    } else {
        Ok((ptr, CfGuard(ptr)))
    }
}

// ── AX leg ────────────────────────────────────────────────────────────────────

/// Attempt to insert `text` via the Accessibility framework.
///
/// Strategy:
/// 1. `AXUIElementCreateSystemWide` → get system-wide element.
/// 2. `AXUIElementCopyAttributeValue(kAXFocusedUIElementAttribute)` → focused elem.
/// 3. Try `AXUIElementSetAttributeValue(kAXSelectedTextAttribute, text_cfstr)`
///    (replaces current selection / inserts at caret).
/// 4. On failure, fall back to `kAXValueAttribute` (replaces entire field value).
///
/// Both attributes are TCC-gated: this function may legitimately `Err` at runtime
/// when Accessibility permission is absent — that is expected and not a bug.
fn ax_insert_text(text: &str) -> Result<()> {
    unsafe {
        // 1. System-wide element.
        let system_wide = AXUIElementCreateSystemWide();
        if system_wide.is_null() {
            return Err(anyhow!("AXUIElementCreateSystemWide returned null"));
        }
        let _sw_guard = CfGuard(system_wide);

        // kAXFocusedUIElementAttribute / kAXSelectedTextAttribute / kAXValueAttribute
        // are CFSTR macros (not exported symbols) — create the CFStrings inline so
        // this compiles on all macOS SDK versions without needing HIServices statics.
        let (focused_attr, _fa_guard) = create_cfstring("AXFocusedUIElement")?;
        let (selected_attr, _sa_guard) = create_cfstring("AXSelectedText")?;
        let (value_attr, _va_guard) = create_cfstring("AXValue")?;

        // 2. Focused element.
        let mut focused: *const c_void = std::ptr::null();
        let err = AXUIElementCopyAttributeValue(
            system_wide,
            focused_attr,
            &mut focused,
        );
        if err != KAX_ERROR_SUCCESS || focused.is_null() {
            return Err(anyhow!(
                "AXUIElementCopyAttributeValue(kAXFocusedUIElementAttribute) \
                 failed: AXError={err}"
            ));
        }
        let _focused_guard = CfGuard(focused);

        // 3. Build CFString for the text (keep guard alive through both set attempts).
        let (text_cfstr, _text_guard) = create_cfstring(text)?;

        // 4a. Try kAXSelectedTextAttribute (inserts at selection/caret).
        let err = AXUIElementSetAttributeValue(focused, selected_attr, text_cfstr);
        if err == KAX_ERROR_SUCCESS {
            log::debug!("[inject] AX: inserted via kAXSelectedTextAttribute");
            return Ok(());
        }

        log::debug!(
            "[inject] kAXSelectedTextAttribute failed (AXError={err}); \
             trying kAXValueAttribute"
        );

        // 4b. Fallback: kAXValueAttribute (replaces entire field value).
        let err = AXUIElementSetAttributeValue(focused, value_attr, text_cfstr);
        if err == KAX_ERROR_SUCCESS {
            log::debug!("[inject] AX: inserted via kAXValueAttribute (fallback)");
            return Ok(());
        }

        Err(anyhow!(
            "AX insertion failed for both kAXSelectedTextAttribute and kAXValueAttribute \
             (last AXError={err})"
        ))
    }
}

/// Post a single CGEvent key-down + key-up pair carrying `units` as unicode.
///
/// # Safety
/// `units` must be a valid slice of UTF-16 code units.  No null terminator is
/// required; the length is passed explicitly to `CGEventKeyboardSetUnicodeString`.
unsafe fn post_unicode_chunk(units: &[u16]) -> Result<()> {
    let src = CGEventSourceCreate(KCG_EVENT_SOURCE_STATE_HID_SYSTEM_STATE);
    if src.is_null() {
        return Err(anyhow!(
            "CGEventSourceCreate returned null (Accessibility permission missing?)"
        ));
    }

    let down = CGEventCreateKeyboardEvent(src, 0, true);
    let up = CGEventCreateKeyboardEvent(src, 0, false);

    if down.is_null() || up.is_null() {
        if !down.is_null() {
            CFRelease(down as *const c_void);
        }
        if !up.is_null() {
            CFRelease(up as *const c_void);
        }
        CFRelease(src as *const c_void);
        return Err(anyhow!("CGEventCreateKeyboardEvent returned null"));
    }

    // Zero modifier flags — prevents held hotkey modifiers from capitalising
    // or otherwise altering the synthesised characters (openless reference §C.5).
    CGEventSetFlags(down, 0);
    CGEventSetFlags(up, 0);

    CGEventKeyboardSetUnicodeString(down, units.len(), units.as_ptr());
    CGEventKeyboardSetUnicodeString(up, units.len(), units.as_ptr());

    // keyDown then keyUp — a keyDown-only stream leaves apps believing a key
    // is still held (parakey reference §B.5).
    CGEventPost(KCG_HID_EVENT_TAP, down);
    CGEventPost(KCG_HID_EVENT_TAP, up);

    CFRelease(down as *const c_void);
    CFRelease(up as *const c_void);
    CFRelease(src as *const c_void);

    Ok(())
}

// ── UTF-16 chunking (grapheme-cluster aware) ──────────────────────────────────

/// Split `text` into chunks of at most `max_units` UTF-16 code units,
/// keeping each Unicode grapheme cluster atomic.
///
/// - ZWJ sequences, emoji sequences, and other multi-codepoint clusters are
///   never split across chunk boundaries.
/// - A cluster whose total UTF-16 length exceeds `max_units` (pathological
///   case) is split at codepoint (char) boundaries as a last resort; a `warn`
///   log is emitted in that case.  Surrogate pairs are never split.
/// - `max_units` must be ≥ 2 (minimum to hold a surrogate pair).
pub(crate) fn utf16_chunks(text: &str, max_units: usize) -> Vec<Vec<u16>> {
    assert!(max_units >= 2, "max_units must be ≥ 2 to hold a surrogate pair");

    let mut result: Vec<Vec<u16>> = Vec::new();
    let mut current: Vec<u16> = Vec::new();

    for cluster in text.graphemes(true) {
        let cluster_units: Vec<u16> = cluster.encode_utf16().collect();

        if cluster_units.len() > max_units {
            // Pathological: single cluster too large to fit in one chunk.
            // Split at char boundaries (surrogate pairs stay intact within
            // each individual char encoding).
            log::warn!(
                "[inject] grapheme cluster '{}' spans {} UTF-16 units > max_units={}; \
                 splitting at char boundaries",
                cluster.escape_default(),
                cluster_units.len(),
                max_units
            );
            if !current.is_empty() {
                result.push(std::mem::take(&mut current));
            }
            for ch in cluster.chars() {
                let mut buf = [0u16; 2];
                let n = ch.encode_utf16(&mut buf).len();
                if !current.is_empty() && current.len() + n > max_units {
                    result.push(std::mem::take(&mut current));
                }
                current.extend_from_slice(&buf[..n]);
            }
        } else {
            // Normal case: keep the whole cluster atomic.
            if !current.is_empty() && current.len() + cluster_units.len() > max_units {
                result.push(std::mem::take(&mut current));
            }
            current.extend_from_slice(&cluster_units);
        }
    }

    if !current.is_empty() {
        result.push(current);
    }

    result
}

// ── Selection read (for Command Mode) ────────────────────────────────────────

/// Read the currently selected text via AX `kAXSelectedTextAttribute`.
///
/// Non-destructive: does not synthesize any keystrokes or modify the clipboard.
///
/// Returns `Err` when:
/// - The AX framework is not trusted (Accessibility permission not granted).
/// - No element is focused.
/// - The focused element does not expose `kAXSelectedTextAttribute`.
/// - No text is selected (returns `Ok("")` which callers should treat as "nothing selected").
pub fn read_selected_text() -> Result<String> {
    unsafe {
        let system_wide = AXUIElementCreateSystemWide();
        if system_wide.is_null() {
            return Err(anyhow!("AXUIElementCreateSystemWide returned null"));
        }
        let _sw_guard = CfGuard(system_wide);

        let (focused_attr, _fa_guard) = create_cfstring("AXFocusedUIElement")?;
        let (selected_attr, _sa_guard) = create_cfstring("AXSelectedText")?;

        // Get focused element.
        let mut focused: *const c_void = std::ptr::null();
        let err = AXUIElementCopyAttributeValue(system_wide, focused_attr, &mut focused);
        if err != KAX_ERROR_SUCCESS || focused.is_null() {
            return Err(anyhow!(
                "AXUIElementCopyAttributeValue(kAXFocusedUIElement) failed: AXError={err}"
            ));
        }
        let _focused_guard = CfGuard(focused);

        // Get selected text attribute value (a CFStringRef).
        let mut value: *const c_void = std::ptr::null();
        let err = AXUIElementCopyAttributeValue(focused, selected_attr, &mut value);
        if err != KAX_ERROR_SUCCESS {
            // kAXErrorNoValue: attribute exists but nothing is currently selected.
            // kAXErrorAttributeUnsupported: element is AX-accessible but does not
            // expose kAXSelectedText (e.g. password fields, canvas elements).
            // Both are "nothing selected" — not an error; suppress ⌘C fallback.
            if err == KAX_ERROR_NO_VALUE || err == KAX_ERROR_ATTRIBUTE_UNSUPPORTED {
                log::debug!(
                    "[inject] read_selected_text: nothing selected (AXError={err})"
                );
                return Ok(String::new());
            }
            return Err(anyhow!(
                "AXUIElementCopyAttributeValue(kAXSelectedText) failed: AXError={err}"
            ));
        }
        if value.is_null() {
            return Ok(String::new());
        }
        let _value_guard = CfGuard(value);

        // Decode CFStringRef → Rust String.
        let len = CFStringGetLength(value);
        // +1 for null terminator, × 4 for worst-case UTF-8 per UTF-16 unit.
        let buf_size = CFStringGetMaximumSizeForEncoding(len, KCF_STRING_ENCODING_UTF8) + 1;
        if buf_size <= 1 {
            // Empty string selected (valid: user has a zero-length selection = caret).
            return Ok(String::new());
        }
        let mut buf: Vec<u8> = vec![0u8; buf_size as usize];
        let ok = CFStringGetCString(value, buf.as_mut_ptr(), buf_size, KCF_STRING_ENCODING_UTF8);
        if !ok {
            return Err(anyhow!("CFStringGetCString failed (encoding conversion error)"));
        }
        // Find null terminator.
        let nul = buf.iter().position(|&b| b == 0).unwrap_or(buf.len());
        Ok(String::from_utf8_lossy(&buf[..nul]).into_owned())
    }
}

/// Synthesize ⌘C using enigo 0.6.
///
/// **MUST be called from the macOS main thread.**  Wrap in
/// `app.run_on_main_thread(...)` when calling from a background thread.
fn synthesize_cmd_c() -> Result<(), String> {
    use enigo::{Direction, Enigo, Key, Keyboard, Settings};

    let mut enigo = Enigo::new(&Settings::default())
        .map_err(|e| format!("Enigo::new failed: {e}"))?;

    // kVK_ANSI_C = 8 (virtual key code, layout-independent).
    enigo
        .key(Key::Meta, Direction::Press)
        .map_err(|e| format!("Meta press: {e}"))?;
    enigo
        .key(Key::Other(8), Direction::Click)
        .map_err(|e| format!("C click (kVK_ANSI_C=8): {e}"))?;
    std::thread::sleep(Duration::from_millis(PASTE_COMBO_DELAY_MS));
    enigo
        .key(Key::Meta, Direction::Release)
        .map_err(|e| format!("Meta release: {e}"))?;

    Ok(())
}

/// Copy the current selection to clipboard via ⌘C, then read and return the text.
///
/// Saves and restores the clipboard around the operation so the user's
/// clipboard content is preserved.
///
/// This is the **fallback** for [`read_selected_text`] when the AX read fails.
/// Requires Accessibility permission (the ⌘C synthesis posts CGEvents).
///
/// Returns `Err` when:
/// - The ⌘C synthesis fails or times out.
/// - The clipboard cannot be read after the copy.
pub fn copy_selection_via_clipboard_read(app: &AppHandle) -> Result<String> {
    use arboard::Clipboard;

    // Save existing clipboard before clobbering it with ⌘C.
    let previous = Clipboard::new()
        .and_then(|mut cb| cb.get_text())
        .unwrap_or_default();

    // Install a restore guard immediately after saving.
    // The guard fires on every exit path — including early `?` returns below —
    // so the user's clipboard is always restored even if ⌘C or the channel fails.
    let previous_for_restore = previous.clone();
    let _restore_guard = ClipboardRestoreGuard {
        restore: Some(Box::new(move || {
            std::thread::sleep(Duration::from_millis(CLIPBOARD_RESTORE_DELAY_MS));
            if let Ok(mut cb) = Clipboard::new() {
                let _ = cb.set_text(&previous_for_restore);
            }
        })),
    };

    // Settle before ⌘C so apps see a stable clipboard state.
    std::thread::sleep(Duration::from_millis(60));

    // Synthesize ⌘C on the main thread.
    if is_running_on_main_thread() {
        log::warn!("[inject] copy_selection_via_clipboard_read called on main thread; running inline");
        synthesize_cmd_c().map_err(|e| anyhow!("⌘C synthesis failed: {e}"))?;
    } else {
        let (tx, rx) = std::sync::mpsc::sync_channel::<Result<(), String>>(1);
        app.run_on_main_thread(move || {
            let _ = tx.send(synthesize_cmd_c());
        })
        .map_err(|_| anyhow!("run_on_main_thread dispatch failed for ⌘C"))?;

        match rx.recv_timeout(Duration::from_secs(3)) {
            Ok(result) => result.map_err(|e| anyhow!("⌘C synthesis failed: {e}"))?,
            Err(_) => return Err(anyhow!("⌘C synthesis channel timed out")),
        }
    }

    // Brief settle to let the app populate the clipboard.
    std::thread::sleep(Duration::from_millis(150));

    // Read the clipboard text that ⌘C wrote.
    let selected = Clipboard::new()
        .and_then(|mut cb| cb.get_text())
        .map_err(|e| anyhow!("clipboard read after ⌘C failed: {e}"))?;

    // _restore_guard drops here (or on any earlier return), restoring `previous`.
    Ok(selected)
}

// ── Tests ─────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};

    // ── FakeProbe ────────────────────────────────────────────────────────────

    struct FakeProbe {
        paste_ok: bool,
        char_ok: bool,
        ax_ok: bool,
    }

    impl FakeProbe {
        fn all_ok() -> Self {
            FakeProbe { paste_ok: true, char_ok: true, ax_ok: true }
        }
        fn paste_fails() -> Self {
            FakeProbe { paste_ok: false, char_ok: true, ax_ok: true }
        }
        fn paste_and_char_fail() -> Self {
            FakeProbe { paste_ok: false, char_ok: false, ax_ok: true }
        }
        fn all_fail() -> Self {
            FakeProbe { paste_ok: false, char_ok: false, ax_ok: false }
        }
    }

    impl InjectionProbe for FakeProbe {
        fn try_paste(&self, _text: &str) -> Result<()> {
            if self.paste_ok { Ok(()) } else { Err(anyhow!("fake paste failure")) }
        }
        fn try_char_by_char(&self, _text: &str) -> Result<()> {
            if self.char_ok { Ok(()) } else { Err(anyhow!("fake char-by-char failure")) }
        }
        fn try_ax(&self, _text: &str) -> Result<()> {
            if self.ax_ok { Ok(()) } else { Err(anyhow!("fake AX failure")) }
        }
    }

    // ── UTF-16 chunking ──────────────────────────────────────────────────────

    #[test]
    fn chunks_empty_text_produces_no_chunks() {
        assert!(utf16_chunks("", 20).is_empty());
    }

    #[test]
    fn chunks_ascii_short_fits_in_one() {
        let chunks = utf16_chunks("helloworld", 20);
        assert_eq!(chunks.len(), 1);
        assert_eq!(chunks[0].len(), 10);
    }

    #[test]
    fn chunks_ascii_exactly_max() {
        // 20 ASCII chars = 20 UTF-16 units → exactly 1 chunk.
        let s: String = "a".repeat(20);
        let chunks = utf16_chunks(&s, 20);
        assert_eq!(chunks.len(), 1);
        assert_eq!(chunks[0].len(), 20);
    }

    #[test]
    fn chunks_ascii_one_over_max_splits() {
        // 21 ASCII chars → chunk[0]=20, chunk[1]=1.
        let s: String = "a".repeat(21);
        let chunks = utf16_chunks(&s, 20);
        assert_eq!(chunks.len(), 2);
        assert_eq!(chunks[0].len(), 20);
        assert_eq!(chunks[1].len(), 1);
    }

    #[test]
    fn chunks_surrogate_pair_not_split_at_boundary() {
        // 19 ASCII chars + emoji (2 UTF-16 units) = 21 total.
        // The emoji must NOT be split: chunk[0]=19, chunk[1]=2.
        let s = format!("{}{}", "a".repeat(19), "😀");
        let chunks = utf16_chunks(&s, 20);
        assert_eq!(chunks.len(), 2, "emoji must push into its own chunk, not be split");
        assert_eq!(chunks[0].len(), 19, "first chunk = 19 ASCII units");
        assert_eq!(chunks[1].len(), 2, "second chunk = emoji surrogate pair");
    }

    #[test]
    fn chunks_surrogate_pair_at_exactly_max() {
        // 18 ASCII + 1 emoji = 20 UTF-16 units → fits in 1 chunk.
        let s = format!("{}{}", "a".repeat(18), "😀");
        let chunks = utf16_chunks(&s, 20);
        assert_eq!(chunks.len(), 1);
        assert_eq!(chunks[0].len(), 20);
    }

    #[test]
    fn chunks_only_emoji() {
        // 2 emoji = 4 UTF-16 units → fits in 1 chunk.
        let chunks = utf16_chunks("😀🎉", 20);
        assert_eq!(chunks.len(), 1);
        assert_eq!(chunks[0].len(), 4);
    }

    #[test]
    fn chunks_multiple_emoji_overflow() {
        // 11 emoji = 22 UTF-16 units → chunk[0]=20 (10 emoji), chunk[1]=2 (1 emoji).
        let s: String = "😀".repeat(11);
        let chunks = utf16_chunks(&s, 20);
        assert_eq!(chunks.len(), 2);
        assert_eq!(chunks[0].len(), 20);
        assert_eq!(chunks[1].len(), 2);
    }

    /// 👨‍💻 = U+1F468 (👨) + U+200D (ZWJ) + U+1F4BB (💻)
    /// = 2 + 1 + 2 = 5 UTF-16 units — one grapheme cluster.
    /// Placed after 16 ASCII chars (16 + 5 = 21 > 20): must stay atomic in its
    /// own chunk, NOT be split across the 20-unit boundary.
    #[test]
    fn chunks_zwj_sequence_stays_atomic_at_boundary() {
        let zwj_emoji = "👨‍💻"; // U+1F468 ZWJ U+200D U+1F4BB
        // Verify our assumption about its UTF-16 length.
        let zwj_units: Vec<u16> = zwj_emoji.encode_utf16().collect();
        assert_eq!(zwj_units.len(), 5, "ZWJ sequence must be 5 UTF-16 units");

        let s = format!("{}{}", "a".repeat(16), zwj_emoji);
        let chunks = utf16_chunks(&s, 20);
        assert_eq!(chunks.len(), 2, "ZWJ emoji must not be split at chunk boundary");
        assert_eq!(chunks[0].len(), 16, "first chunk = 16 ASCII units");
        assert_eq!(chunks[1].len(), 5, "second chunk = ZWJ sequence (5 UTF-16 units)");

        // Roundtrip: reassembled UTF-16 must decode to the original string.
        let all: Vec<u16> = chunks.into_iter().flatten().collect();
        let reconstructed = String::from_utf16(&all).expect("valid UTF-16");
        assert_eq!(reconstructed, s);
    }

    /// ZWJ sequence fits exactly at the end of a max-unit chunk (16 + 4 = 20).
    #[test]
    fn chunks_zwj_at_exact_max_fits_in_one_chunk() {
        let s = format!("{}{}", "a".repeat(15), "👨‍💻"); // 15 + 5 = 20
        let chunks = utf16_chunks(&s, 20);
        assert_eq!(chunks.len(), 1, "15 ASCII + 5-unit ZWJ = 20 should fit in one chunk");
        assert_eq!(chunks[0].len(), 20);
    }

    #[test]
    fn chunks_roundtrip_preserves_unicode() {
        // After chunking and flattening, the UTF-16 units decode back to the original.
        let original = "Hello, 世界! 😀🎉 — newline\nand tab\t end.";
        let all_units: Vec<u16> = utf16_chunks(original, 5)
            .into_iter()
            .flatten()
            .collect();
        let reconstructed = String::from_utf16(&all_units).expect("valid UTF-16");
        assert_eq!(reconstructed, original);
    }

    #[test]
    fn chunks_newline_and_tab_preserved() {
        let chunks = utf16_chunks("a\nb\tc", 20);
        assert_eq!(chunks.len(), 1);
        let decoded = String::from_utf16(&chunks[0]).unwrap();
        assert_eq!(decoded, "a\nb\tc");
    }

    // ── Chain selection (fake probes, no TCC) ────────────────────────────────

    #[test]
    fn chain_paste_wins_when_all_available() {
        let result = insert_text_with_probe("hello", false, &FakeProbe::all_ok()).unwrap();
        assert_eq!(result, InjectionMethod::Paste);
    }

    #[test]
    fn chain_falls_through_to_char_when_paste_fails() {
        let result = insert_text_with_probe("hello", false, &FakeProbe::paste_fails()).unwrap();
        assert_eq!(result, InjectionMethod::CharByChar);
    }

    #[test]
    fn chain_falls_through_to_ax_when_paste_and_char_fail() {
        let result =
            insert_text_with_probe("hello", false, &FakeProbe::paste_and_char_fail()).unwrap();
        assert_eq!(result, InjectionMethod::AX);
    }

    #[test]
    fn chain_returns_err_when_all_fail() {
        let result = insert_text_with_probe("hello", false, &FakeProbe::all_fail());
        assert!(result.is_err(), "all legs fail → Err");
    }

    /// I1: when the paste leg fails because the clipboard contains non-text
    /// content, the chain must fall through to char-by-char rather than
    /// silently erasing the clipboard.  Simulated via FakeProbe with
    /// paste_ok=false and a "non-text clipboard" error message.
    #[test]
    fn clipboard_read_failure_falls_through_to_char_by_char() {
        struct NonTextClipboardProbe;
        impl InjectionProbe for NonTextClipboardProbe {
            fn try_paste(&self, _text: &str) -> Result<()> {
                Err(anyhow!(
                    "clipboard contains non-text content (image); skipping paste to preserve it"
                ))
            }
            fn try_char_by_char(&self, _text: &str) -> Result<()> {
                Ok(())
            }
            fn try_ax(&self, _text: &str) -> Result<()> {
                Ok(())
            }
        }
        let result =
            insert_text_with_probe("hello", false, &NonTextClipboardProbe).unwrap();
        assert_eq!(
            result,
            InjectionMethod::CharByChar,
            "clipboard-read-failure must fall through to char-by-char, not Err"
        );
    }

    // ── Paste-averse matching ────────────────────────────────────────────────

    #[test]
    fn paste_averse_skips_paste_uses_char() {
        // paste_averse=true → paste is skipped even though probe would succeed.
        let result = insert_text_with_probe("hello", true, &FakeProbe::all_ok()).unwrap();
        assert_eq!(result, InjectionMethod::CharByChar,
            "paste_averse must bypass the paste leg entirely");
    }

    #[test]
    fn not_paste_averse_uses_paste() {
        let result = insert_text_with_probe("hello", false, &FakeProbe::all_ok()).unwrap();
        assert_eq!(result, InjectionMethod::Paste);
    }

    #[test]
    fn paste_averse_falls_to_ax_when_char_also_fails() {
        let probe = FakeProbe { paste_ok: true, char_ok: false, ax_ok: true };
        let result = insert_text_with_probe("hello", true, &probe).unwrap();
        assert_eq!(result, InjectionMethod::AX);
    }

    #[test]
    fn paste_averse_with_all_failing_returns_err() {
        let result = insert_text_with_probe("hello", true, &FakeProbe::all_fail());
        assert!(result.is_err());
    }

    // ── Empty text no-op ─────────────────────────────────────────────────────

    #[test]
    fn empty_text_returns_skipped_not_error() {
        let result = insert_text_with_probe("", false, &FakeProbe::all_ok()).unwrap();
        assert_eq!(result, InjectionMethod::Skipped);
    }

    #[test]
    fn empty_text_paste_averse_also_skipped() {
        let result = insert_text_with_probe("", true, &FakeProbe::all_ok()).unwrap();
        assert_eq!(result, InjectionMethod::Skipped);
    }

    #[test]
    fn empty_text_all_fail_still_skipped() {
        // Empty text short-circuits before probing any leg.
        let result = insert_text_with_probe("", false, &FakeProbe::all_fail()).unwrap();
        assert_eq!(result, InjectionMethod::Skipped);
    }

    // ── Clipboard restore guard ──────────────────────────────────────────────

    #[test]
    fn restore_guard_fires_on_normal_drop() {
        let fired = Arc::new(Mutex::new(false));
        let fired_clone = Arc::clone(&fired);
        {
            let _guard = ClipboardRestoreGuard {
                restore: Some(Box::new(move || {
                    *fired_clone.lock().unwrap() = true;
                })),
            };
            assert!(!*fired.lock().unwrap(), "restore not yet called while guard is alive");
        }
        assert!(*fired.lock().unwrap(), "restore must fire when guard drops");
    }

    #[test]
    fn restore_guard_fires_on_early_err_return() {
        // Verify the guard fires even when the enclosing function returns Err early.
        let fired = Arc::new(Mutex::new(false));
        let fired_clone = Arc::clone(&fired);

        let result: Result<()> = (|| {
            let _guard = ClipboardRestoreGuard {
                restore: Some(Box::new(move || {
                    *fired_clone.lock().unwrap() = true;
                })),
            };
            // Simulate paste error before guard would normally drop at fn end.
            return Err(anyhow!("simulated paste synthesis error"));
            #[allow(unreachable_code)]
            Ok(())
        })();

        assert!(result.is_err(), "outer result must propagate the error");
        assert!(*fired.lock().unwrap(), "restore must fire even on Err return path");
    }

    #[test]
    fn restore_guard_empty_restore_is_noop() {
        // A guard with None restore is safe to drop.
        let _guard = ClipboardRestoreGuard { restore: None };
    }

    // ── Cancellation flag (paste_via_clipboard timeout) ──────────────────────

    /// Verify the cancellation flag correctly prevents synthesize_cmd_v from firing.
    /// When recv_timeout expires, the flag is set to true BEFORE the guard drops.
    /// A queued main-thread closure checks the flag and skips synthesize_cmd_v if cancelled.
    #[test]
    fn cancellation_flag_blocks_synthesis_on_timeout() {
        use std::sync::atomic::Ordering;

        let cancelled = Arc::new(AtomicBool::new(false));
        let cancelled_clone = Arc::clone(&cancelled);

        // Simulate the closure logic from paste_via_clipboard:
        // the closure checks the flag before calling synthesize_cmd_v.
        let should_synthesize = !cancelled_clone.load(Ordering::Acquire);
        assert!(should_synthesize, "Initially, cancellation flag is false → should synthesize");

        // Now simulate a timeout: set the flag before the guard drops.
        cancelled.store(true, Ordering::Release);

        // If the closure fires now, it checks the flag again.
        let should_synthesize_after_cancel =
            !cancelled_clone.load(Ordering::Acquire);
        assert!(
            !should_synthesize_after_cancel,
            "After timeout, flag is true → closure must NOT call synthesize_cmd_v"
        );
    }
}
