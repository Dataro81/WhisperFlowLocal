//! Text injection at cursor — three-leg fallback chain.
//!
//! # Chain
//! 1. **Paste** — save clipboard → write text → ⌘V via `enigo 0.6` **on the main
//!    thread** (60 ms settle, 100 ms inside combo, 50 ms before restore) → restore.
//!    Clipboard is restored even when the paste synthesis errors (RAII guard).
//!    Skipped when `paste_averse` is true.
//!
//! 2. **Char-by-char** — `CGEventKeyboardSetUnicodeString` (virtual keycode 0,
//!    flags zeroed, ≤ 20 UTF-16 units per event, ~1 ms between events).
//!
//! 3. **AX** — `AXUIElementSetAttributeValue(kAXValueAttribute)` stub.
//!    Not yet implemented; always returns `Err`.
//!
//! # Main-thread requirement
//! `enigo` 0.6 on macOS calls TSM (Text Services Manager) APIs that assert they
//! run on the main thread.  The paste leg dispatches via
//! `tauri::AppHandle::run_on_main_thread` and marshals the result back over a
//! sync channel before returning.
//!
//! # TCC note
//! Both `CGEventPost` (char-by-char) and enigo (paste) require Accessibility
//! permission at runtime.  Code compiles and the chain runs without the permission;
//! `CGEventPost` silently drops events when Accessibility is absent.
//! `is_process_trusted()` provides an early-exit for the char-by-char leg.

use anyhow::{anyhow, Context, Result};
use std::time::Duration;
use tauri::AppHandle;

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
/// Returns which method succeeded, or `Err` if all three legs fail.
///
/// `paste_averse_apps`: bundle IDs of apps for which clipboard paste is skipped.
/// Frontmost bundle-ID detection is deferred to Phase 3 (objc2-app-kit
/// `NSWorkspace`); until then the list has no effect and paste is always attempted.
pub fn insert_text(
    text: &str,
    app: &AppHandle,
    paste_averse_apps: &[String],
) -> Result<InjectionMethod> {
    // Phase 3 stub: frontmost bundle ID not yet available.
    // Replace with `NSWorkspace.sharedWorkspace.frontmostApplication?.bundleIdentifier`
    // via objc2-app-kit when Phase 3 lands.
    let _ = paste_averse_apps; // list is ready; matching deferred to Phase 3
    let paste_averse = false;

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

    fn try_ax(&self, _text: &str) -> Result<()> {
        // AX insertion not yet implemented.
        // TODO: implement via objc2/accessibility FFI:
        //   let focused = AXUIElementCreateSystemWide();
        //   AXUIElementCopyAttributeValue(focused, kAXFocusedUIElementAttribute, &elem);
        //   AXUIElementSetAttributeValue(elem, kAXSelectedTextAttribute, text_cf_string);
        // NOTE: Also TCC-gated (Accessibility permission required at runtime).
        Err(anyhow!("AX insertion not yet implemented"))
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

fn paste_via_clipboard(text: &str, app: &AppHandle) -> Result<()> {
    use arboard::Clipboard;

    // 1. Save current clipboard content (best-effort; empty string on failure).
    let previous = Clipboard::new()
        .and_then(|mut cb| cb.get_text())
        .unwrap_or_default();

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

    // 5. Synthesize ⌘V on the main thread.
    //    enigo's TSM bindings assert they run on the macOS main thread.
    let (tx, rx) = std::sync::mpsc::sync_channel::<Result<(), String>>(1);
    app.run_on_main_thread(move || {
        let result = synthesize_cmd_v();
        let _ = tx.send(result);
    })
    .map_err(|_| anyhow!("run_on_main_thread dispatch failed"))?;

    rx.recv()
        .map_err(|_| anyhow!("enigo closure dropped result channel without sending"))?
        .map_err(|e| anyhow!("enigo ⌘V synthesis failed: {e}"))?;

    // _guard drops here: sleeps CLIPBOARD_RESTORE_DELAY_MS then restores.
    Ok(())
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
        // char::encode_utf16; we pass the pointer and length explicitly so no
        // null terminator is required by CGEventKeyboardSetUnicodeString.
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

const KCG_EVENT_SOURCE_STATE_HID_SYSTEM_STATE: CGEventSourceStateID = 1;
const KCG_HID_EVENT_TAP: CGEventTapLocation = 0;

#[link(name = "CoreGraphics", kind = "framework")]
extern "C" {
    fn CGEventSourceCreate(stateID: CGEventSourceStateID) -> *mut std::ffi::c_void;
    fn CGEventCreateKeyboardEvent(
        source: *mut std::ffi::c_void,
        virtualKey: CGKeyCode,
        keyDown: bool,
    ) -> *mut std::ffi::c_void;
    fn CGEventSetFlags(event: *mut std::ffi::c_void, flags: CGEventFlags);
    fn CGEventKeyboardSetUnicodeString(
        event: *mut std::ffi::c_void,
        stringLength: usize,
        unicodeString: *const u16,
    );
    fn CGEventPost(tap: CGEventTapLocation, event: *mut std::ffi::c_void);
}

#[link(name = "CoreFoundation", kind = "framework")]
extern "C" {
    fn CFRelease(cf: *const std::ffi::c_void);
}

#[link(name = "ApplicationServices", kind = "framework")]
extern "C" {
    fn AXIsProcessTrusted() -> bool;
}

fn is_process_trusted() -> bool {
    unsafe { AXIsProcessTrusted() }
}

/// Post a single CGEvent key-down + key-up pair carrying `units` as unicode.
///
/// # Safety
/// `units` must be a valid slice of UTF-16 code units.  No null terminator is
/// required; the length is passed explicitly to `CGEventKeyboardSetUnicodeString`.
unsafe fn post_unicode_chunk(units: &[u16]) -> Result<()> {
    use std::ffi::c_void;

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

// ── UTF-16 chunking ───────────────────────────────────────────────────────────

/// Split `text` into chunks of at most `max_units` UTF-16 code units.
///
/// Surrogate pairs (U+10000..U+10FFFF, e.g. emoji) are never split across
/// chunk boundaries — a char encoding to 2 UTF-16 units is always kept whole.
///
/// `max_units` must be ≥ 2 (minimum size to accommodate a surrogate pair).
pub(crate) fn utf16_chunks(text: &str, max_units: usize) -> Vec<Vec<u16>> {
    debug_assert!(max_units >= 2, "max_units must be ≥ 2 to hold a surrogate pair");

    let mut result: Vec<Vec<u16>> = Vec::new();
    let mut current: Vec<u16> = Vec::new();

    for ch in text.chars() {
        let mut buf = [0u16; 2];
        let n = ch.encode_utf16(&mut buf).len(); // 1 for BMP, 2 for astral/emoji

        // Flush when adding this char would overflow the current chunk.
        if !current.is_empty() && current.len() + n > max_units {
            result.push(std::mem::take(&mut current));
        }
        current.extend_from_slice(&buf[..n]);
    }

    if !current.is_empty() {
        result.push(current);
    }

    result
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
}
