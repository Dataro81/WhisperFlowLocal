//! Global push-to-talk hotkey management.
//!
//! ## Hotkey string format (settings)
//!
//! FlowLocal uses a simple, human-readable format for hotkey strings stored in
//! `settings.json`. The canonical supported values are:
//!
//! | Settings value | Physical key              | Notes                     |
//! |----------------|---------------------------|---------------------------|
//! | `right_cmd`    | Right ⌘                   | Default; leaves left ⌘ free |
//! | `right_opt`    | Right ⌥ (Option / Alt)   | Leaves left ⌥ free       |
//! | `fn`           | fn (Globe key)            | Intercepts system fn menu |
//! | `f13`–`f20`    | Extended function keys    | e.g. `f13`                |
//! | handy-keys fmt | Any handy-keys string     | e.g. `option+space`       |
//!
//! The first column values are FlowLocal aliases that map to handy-keys modifier
//! names (`right_cmd` → `CmdRight`, `right_opt` → `OptRight`, `fn` → `Fn`).
//! All other values are forwarded verbatim to handy-keys for parsing (case-
//! insensitive; see handy-keys docs for the full key/modifier name table).
//!
//! ## Architecture
//!
//! ```text
//! ┌──────────────┐  cmd channel  ┌─────────────────────────────┐
//! │ HotkeyManager│ ────────────▶ │   manager thread            │
//! │ (caller side)│               │  - owns handy_keys::Manager │
//! │              │               │  - owns PttStateMachine     │
//! │ start()      │               │  - calls on_event callback  │
//! │ rebind()     │               └─────────────────────────────┘
//! └──────────────┘
//! ```
//!
//! The CGEventTap lives inside the handy-keys background thread.  Re-enable on
//! `TapDisabledByTimeout/UserInput` is handled by handy-keys internally (it
//! polls `CGEvent::tap_is_enabled` every 100 ms and re-enables as needed).
//!
//! ## Graceful degradation
//!
//! If Accessibility / Input Monitoring TCC permission is absent, `start` returns
//! `Err` with a descriptive message.  The app continues to run (tray, settings
//! window) — the hotkey is simply non-functional until the permission is granted
//! and the app restarted (or `rebind` is called to retry).
//!
//! ## Unit testing
//!
//! `PttStateMachine` is decoupled from handy-keys types: it consumes
//! `PttRawEvent { id: u32, pressed: bool }` and is fully unit-testable without
//! CGEventTap or any TCC permission.  `HotkeyManager::start` requires Input
//! Monitoring and cannot be tested headlessly — manual integration testing is
//! the documented verification path for the live event tap.

use std::sync::mpsc::{self, Receiver, SyncSender};
use std::sync::Mutex;
use std::thread::{self, JoinHandle};

use handy_keys::{Hotkey, HotkeyState, Modifiers};

// ── Public types ─────────────────────────────────────────────────────────────

/// Whether the hotkey was used for normal dictation or in command mode.
///
/// Command mode is triggered when SHIFT is held at press time.
/// Phase 4 (`command_mode.rs`) will act on it; for now the value is emitted
/// but the pipeline treats both the same.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HotkeyMode {
    /// Normal push-to-talk dictation.
    Dictation,
    /// SHIFT was held at press time — command / post-processing mode.
    Command,
}

/// Events emitted by [`HotkeyManager`] to the pipeline.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HotkeyEvent {
    /// The push-to-talk key was pressed; recording should start.
    PressStart {
        /// The mode determined at press time (Dictation vs Command/SHIFT).
        mode: HotkeyMode,
    },
    /// The push-to-talk key was released; recording should stop.
    PressEnd {
        /// The mode that was active when the key was first pressed.
        mode: HotkeyMode,
    },
}

// ── Settings string parsing ───────────────────────────────────────────────────

/// Translate a FlowLocal settings hotkey string into a [`handy_keys::Hotkey`].
///
/// The following FlowLocal-specific aliases are handled:
/// - `right_cmd`  → `CmdRight`
/// - `right_opt`  → `OptRight`
/// - `fn`         → `Fn`
///
/// All other strings are forwarded verbatim to `handy_keys::Hotkey::from_str`
/// (case-insensitive; supports modifier names, key names, and `+`-separated
/// combinations — see handy-keys documentation).
pub fn parse_settings_hotkey(s: &str) -> Result<Hotkey, String> {
    // Translate FlowLocal aliases to handy-keys modifier names.
    let translated: &str = match s.trim().to_lowercase().as_str() {
        "right_cmd" => "CmdRight",
        "right_opt" => "OptRight",
        "fn" => "Fn",
        _ => s.trim(), // pass through verbatim (handy-keys is case-insensitive)
    };

    translated
        .parse::<Hotkey>()
        .map_err(|e| format!("invalid hotkey string '{}': {}", s, e))
}

// ── Push-to-talk state machine ────────────────────────────────────────────────

/// Internal PTT state.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PttState {
    Idle,
    Pressed { mode: HotkeyMode },
}

/// Minimal input to [`PttStateMachine::process`].
///
/// Uses a plain `u32` so the state machine is decoupled from `handy_keys::HotkeyId`
/// (whose inner field is crate-private and cannot be constructed in tests).
/// In production code, convert via `handy_keys::HotkeyId::as_u32()`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct PttRawEvent {
    pub id: u32,
    pub pressed: bool,
}

/// Pure state machine: maps raw press/release events to [`HotkeyEvent`].
///
/// Two registration IDs are tracked:
/// - `dictation_id`: the base hotkey (no SHIFT).
/// - `command_id`:   the Shift+hotkey variant (`None` if it could not be registered).
///
/// `pub(crate)` so the unit-test module can exercise it directly without any
/// CGEventTap or TCC permission.
#[derive(Debug)]
pub(crate) struct PttStateMachine {
    pub(crate) state: PttState,
    pub(crate) dictation_id: u32,
    pub(crate) command_id: Option<u32>,
}

impl PttStateMachine {
    /// Construct from raw `u32` IDs obtained via `HotkeyId::as_u32()`.
    pub(crate) fn new(dictation_id: u32, command_id: Option<u32>) -> Self {
        PttStateMachine {
            state: PttState::Idle,
            dictation_id,
            command_id,
        }
    }

    /// Reset the state machine to `Idle` (called on `rebind`).
    pub(crate) fn reset(&mut self) {
        self.state = PttState::Idle;
    }

    /// Process one raw event and return a high-level event if the state changed.
    pub(crate) fn process(&mut self, raw: &PttRawEvent) -> Option<HotkeyEvent> {
        // Determine mode from which registration fired.
        let mode = if Some(raw.id) == self.command_id {
            HotkeyMode::Command
        } else if raw.id == self.dictation_id {
            HotkeyMode::Dictation
        } else {
            return None; // unknown id — not our hotkey
        };

        match (raw.pressed, self.state) {
            // Key pressed while idle → start recording
            (true, PttState::Idle) => {
                self.state = PttState::Pressed { mode };
                Some(HotkeyEvent::PressStart { mode })
            }

            // Key pressed while already pressed → ignore (key repeat / modifier bounce)
            (true, PttState::Pressed { .. }) => None,

            // Key released while pressed → stop recording, carry the mode
            (false, PttState::Pressed { mode: m }) => {
                self.state = PttState::Idle;
                Some(HotkeyEvent::PressEnd { mode: m })
            }

            // Key released while idle → spurious, ignore
            (false, PttState::Idle) => None,
        }
    }
}

// ── Manager thread commands ───────────────────────────────────────────────────

enum ManagerCmd {
    /// Unregister old hotkeys and register new ones from the given settings string.
    Rebind {
        hotkey_str: String,
        /// One-shot reply channel: Ok(()) or Err(message).
        reply: SyncSender<Result<(), String>>,
    },
    Shutdown,
}

// ── HotkeyManager ────────────────────────────────────────────────────────────

/// Manages the global push-to-talk hotkey.
///
/// Created via [`HotkeyManager::start`].  Drop to stop the background thread
/// and unregister hotkeys.
pub struct HotkeyManager {
    cmd_tx: Mutex<mpsc::Sender<ManagerCmd>>,
    _thread: Mutex<Option<JoinHandle<()>>>,
}

impl HotkeyManager {
    /// Start listening for the given hotkey.
    ///
    /// `settings_hotkey` follows the FlowLocal hotkey string format (see module docs).
    /// `on_event` is called from the background manager thread on every press/release.
    ///
    /// Returns `Err` if:
    /// - the hotkey string cannot be parsed,
    /// - Accessibility / Input Monitoring TCC permission is absent, or
    /// - the CGEventTap cannot be created for any other reason.
    ///
    /// On `Err` the app continues to run normally; the hotkey is simply inactive.
    pub fn start(
        settings_hotkey: &str,
        on_event: impl Fn(HotkeyEvent) + Send + 'static,
    ) -> Result<Self, anyhow::Error> {
        // Parse and validate hotkey string up-front so we fail fast.
        let hotkey = parse_settings_hotkey(settings_hotkey)
            .map_err(|e| anyhow::anyhow!("hotkey parse error: {}", e))?;

        let (cmd_tx, cmd_rx) = mpsc::channel::<ManagerCmd>();

        // The on_event callback is moved into (and owned by) the manager thread —
        // it is only ever called from that single thread.
        let (init_tx, init_rx) = mpsc::sync_channel::<Result<(), String>>(0);

        let thread_handle = thread::Builder::new()
            .name("flowlocal-hotkey".into())
            .spawn(move || {
                Self::manager_thread(hotkey, cmd_rx, on_event, init_tx);
            })
            .map_err(|e| anyhow::anyhow!("failed to spawn hotkey thread: {}", e))?;

        // Wait for the manager thread to confirm TCC / tap creation.
        match init_rx.recv() {
            Ok(Ok(())) => {}
            Ok(Err(msg)) => return Err(anyhow::anyhow!("hotkey init failed: {}", msg)),
            Err(_) => return Err(anyhow::anyhow!("hotkey thread terminated during init")),
        }

        Ok(HotkeyManager {
            cmd_tx: Mutex::new(cmd_tx),
            _thread: Mutex::new(Some(thread_handle)),
        })
    }

    /// Rebind to a new hotkey string.
    ///
    /// Uses a save-then-swap strategy: the new hotkey is parsed and registered
    /// first; only on success are the old hotkeys unregistered and the state
    /// machine reset.  On failure the old binding remains fully live — the
    /// caller should surface the error to the user in settings.
    ///
    /// Rebinding to the same hotkey string is a no-op `Ok(())`.
    pub fn rebind(&self, new_hotkey: &str) -> Result<(), anyhow::Error> {
        let (reply_tx, reply_rx) = mpsc::sync_channel::<Result<(), String>>(0);

        self.cmd_tx
            .lock()
            .map_err(|_| anyhow::anyhow!("hotkey manager mutex poisoned"))?
            .send(ManagerCmd::Rebind {
                hotkey_str: new_hotkey.to_string(),
                reply: reply_tx,
            })
            .map_err(|_| anyhow::anyhow!("hotkey manager thread is gone"))?;

        reply_rx
            .recv()
            .map_err(|_| anyhow::anyhow!("no reply from hotkey manager thread"))?
            .map_err(|e| anyhow::anyhow!("rebind failed: {}", e))
    }

    // ── Manager thread ────────────────────────────────────────────────────────

    fn manager_thread(
        initial_hotkey: Hotkey,
        cmd_rx: Receiver<ManagerCmd>,
        on_event: impl Fn(HotkeyEvent) + Send + 'static,
        init_tx: mpsc::SyncSender<Result<(), String>>,
    ) {
        // Create the handy-keys manager (this checks Accessibility TCC).
        let hk_manager = match handy_keys::HotkeyManager::new_with_blocking() {
            Ok(m) => m,
            Err(e) => {
                let _ = init_tx.send(Err(format!(
                    "failed to create hotkey manager (Accessibility permission missing?): {}",
                    e
                )));
                return;
            }
        };

        // Register the initial hotkeys.
        // `hids` = the handy-keys HotkeyId handles (needed for unregistration).
        // `sm`   = state machine using plain u32 IDs (no handy-keys type dependency).
        // `current_hotkey` = the base Hotkey currently registered; used by
        //   `do_rebind` to detect same-binding no-ops before attempting
        //   registration (which handy-keys would reject as a duplicate).
        let mut current_hotkey = initial_hotkey;
        let (mut d_hid, mut c_hid) =
            match Self::register_hotkeys(&hk_manager, initial_hotkey) {
                Ok(ids) => ids,
                Err(e) => {
                    let _ = init_tx.send(Err(e));
                    return;
                }
            };

        let mut sm = PttStateMachine::new(d_hid.as_u32(), c_hid.map(|id| id.as_u32()));

        // Signal successful initialisation.
        let _ = init_tx.send(Ok(()));

        log::info!(
            "[hotkey] started (dictation_id={}, command_id={:?})",
            d_hid.as_u32(),
            c_hid.map(|id| id.as_u32())
        );

        // Main poll loop: drain hotkey events, process commands.
        loop {
            // Drain all pending hotkey events (non-blocking).
            while let Some(raw) = hk_manager.try_recv() {
                let ptt_raw = PttRawEvent {
                    id: raw.id.as_u32(),
                    pressed: raw.state == HotkeyState::Pressed,
                };
                if let Some(evt) = sm.process(&ptt_raw) {
                    log::debug!("[hotkey] event: {:?}", evt);
                    on_event(evt);
                }
            }

            // Wait up to 10 ms for a command, then loop back to poll events.
            match cmd_rx.recv_timeout(std::time::Duration::from_millis(10)) {
                Ok(ManagerCmd::Rebind { hotkey_str, reply }) => {
                    let result = Self::do_rebind(
                        &hk_manager,
                        &mut sm,
                        &mut d_hid,
                        &mut c_hid,
                        &mut current_hotkey,
                        &hotkey_str,
                    );
                    let _ = reply.send(result);
                }
                Ok(ManagerCmd::Shutdown) => {
                    log::info!("[hotkey] shutting down");
                    break;
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    // Normal — go back to polling events.
                }
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    log::info!("[hotkey] command channel closed, shutting down");
                    break;
                }
            }
        }
    }

    /// Register a base hotkey (Dictation) and, if possible, a Shift variant (Command).
    ///
    /// Returns the `HotkeyId` handles directly so the caller can unregister later.
    /// `command_id` is `None` if the Shift variant could not be registered (e.g.
    /// the hotkey already includes Shift, or another app holds the combo).
    fn register_hotkeys(
        mgr: &handy_keys::HotkeyManager,
        base: Hotkey,
    ) -> Result<(handy_keys::HotkeyId, Option<handy_keys::HotkeyId>), String> {
        // Register the base hotkey for Dictation mode.
        let d_hid = mgr
            .register(base)
            .map_err(|e| format!("failed to register hotkey '{}': {}", base, e))?;

        // Attempt to register a Shift variant for Command mode, but never fail
        // the whole init if it can't be registered (e.g. Shift already in base,
        // or another app holds the combo).
        let c_hid = if base.modifiers.intersects(Modifiers::SHIFT) {
            // Base already includes Shift — no separate Command variant.
            None
        } else {
            let shift_mods = base.modifiers | Modifiers::SHIFT;
            match Hotkey::new(shift_mods, base.key) {
                Ok(shift_hotkey) => match mgr.register(shift_hotkey) {
                    Ok(id) => {
                        log::debug!(
                            "[hotkey] registered Shift variant for Command mode (id={})",
                            id.as_u32()
                        );
                        Some(id)
                    }
                    Err(e) => {
                        log::warn!(
                            "[hotkey] could not register Shift+hotkey for Command mode: {}",
                            e
                        );
                        None
                    }
                },
                Err(e) => {
                    log::warn!("[hotkey] could not build Shift hotkey variant: {}", e);
                    None
                }
            }
        };

        Ok((d_hid, c_hid))
    }

    /// Unregister current hotkeys, register new ones, and reset the state machine.
    ///
    /// **Save-then-swap**: the new hotkeys are registered *before* the old ones
    /// are unregistered.  If new registration fails (parse error or system
    /// reject) the old binding is never touched and `Err` is returned — the
    /// hotkey remains fully live.
    ///
    /// **Same-binding no-op**: if the parsed new hotkey is identical to
    /// `current_hotkey`, the function returns `Ok(())` immediately without
    /// touching registrations or the state machine.  This avoids a duplicate-
    /// registration error from handy-keys when the user "rebinds" to the key
    /// that is already active.
    ///
    /// `d_hid` / `c_hid` / `current_hotkey` are updated in place on success so
    /// the caller can unregister / compare again on the next rebind.
    fn do_rebind(
        mgr: &handy_keys::HotkeyManager,
        sm: &mut PttStateMachine,
        d_hid: &mut handy_keys::HotkeyId,
        c_hid: &mut Option<handy_keys::HotkeyId>,
        current_hotkey: &mut Hotkey,
        hotkey_str: &str,
    ) -> Result<(), String> {
        // Parse the new hotkey string first — fail early before touching anything.
        let new_hotkey = parse_settings_hotkey(hotkey_str)?;

        // Same-binding no-op: avoid a duplicate-registration rejection from
        // handy-keys when the new key is identical to the currently registered one.
        if new_hotkey.modifiers == current_hotkey.modifiers && new_hotkey.key == current_hotkey.key
        {
            log::debug!("[hotkey] rebind to '{}' is a no-op (same binding)", hotkey_str);
            return Ok(());
        }

        // Save-then-swap: register NEW hotkeys first.
        // If this fails the old bindings remain live — we propagate the error.
        let (new_d_hid, new_c_hid) = Self::register_hotkeys(mgr, new_hotkey)?;

        // New registration succeeded — safe to tear down the old binding.
        let _ = mgr.unregister(*d_hid);
        if let Some(id) = c_hid.take() {
            let _ = mgr.unregister(id);
        }

        // Reset state so any in-flight press doesn't strand us.
        sm.reset();

        // Commit the new state.
        *d_hid = new_d_hid;
        *c_hid = new_c_hid;
        *current_hotkey = new_hotkey;

        sm.dictation_id = new_d_hid.as_u32();
        sm.command_id = new_c_hid.map(|id| id.as_u32());

        log::info!(
            "[hotkey] rebound to '{}' (dictation_id={}, command_id={:?})",
            hotkey_str,
            new_d_hid.as_u32(),
            new_c_hid.map(|id| id.as_u32())
        );

        Ok(())
    }
}

impl Drop for HotkeyManager {
    fn drop(&mut self) {
        // Best-effort: tell the manager thread to stop.
        if let Ok(tx) = self.cmd_tx.lock() {
            let _ = tx.send(ManagerCmd::Shutdown);
        }
        // Join the thread so we don't leak it.
        if let Ok(mut guard) = self._thread.lock() {
            if let Some(handle) = guard.take() {
                let _ = handle.join();
            }
        }
    }
}

// ── Unit tests ────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use handy_keys::Modifiers;

    // Helper: build a synthetic PttRawEvent — no handy_keys::HotkeyId required.
    fn raw(id: u32, pressed: bool) -> PttRawEvent {
        PttRawEvent { id, pressed }
    }

    // ── parse_settings_hotkey ─────────────────────────────────────────────────

    #[test]
    fn parse_right_cmd_alias() {
        let h = parse_settings_hotkey("right_cmd").expect("right_cmd should parse");
        assert_eq!(h.modifiers, Modifiers::CMD_RIGHT);
        assert_eq!(h.key, None, "modifier-only hotkey has no key");
    }

    #[test]
    fn parse_right_opt_alias() {
        let h = parse_settings_hotkey("right_opt").expect("right_opt should parse");
        assert_eq!(h.modifiers, Modifiers::OPT_RIGHT);
        assert_eq!(h.key, None);
    }

    #[test]
    fn parse_fn_alias() {
        let h = parse_settings_hotkey("fn").expect("fn should parse");
        assert_eq!(h.modifiers, Modifiers::FN);
        assert_eq!(h.key, None);
    }

    #[test]
    fn parse_f13_passthrough() {
        let h = parse_settings_hotkey("f13").expect("f13 should parse");
        assert_eq!(h.key, Some(handy_keys::Key::F13));
        assert!(h.modifiers.is_empty());
    }

    #[test]
    fn parse_handy_keys_format_passthrough() {
        // Direct handy-keys format should still work.
        let h = parse_settings_hotkey("option+space").expect("option+space should parse");
        assert_eq!(h.modifiers, Modifiers::OPT);
        assert_eq!(h.key, Some(handy_keys::Key::Space));
    }

    #[test]
    fn parse_case_insensitive() {
        parse_settings_hotkey("RIGHT_CMD").expect("case-insensitive alias");
        parse_settings_hotkey("Right_Opt").expect("case-insensitive alias");
        parse_settings_hotkey("FN").expect("case-insensitive alias");
    }

    #[test]
    fn parse_empty_string_fails() {
        assert!(parse_settings_hotkey("").is_err());
    }

    #[test]
    fn parse_invalid_string_fails() {
        assert!(parse_settings_hotkey("not_a_real_key_xyz123").is_err());
    }

    // ── PttStateMachine ──────────────────────────────────────────────────────
    // All tests use plain u32 IDs and PttRawEvent — no TCC or CGEventTap needed.

    const DICTATION_ID: u32 = 0;
    const COMMAND_ID: u32 = 1;
    const OTHER_ID: u32 = 99;

    fn make_sm() -> PttStateMachine {
        PttStateMachine::new(DICTATION_ID, Some(COMMAND_ID))
    }

    #[test]
    fn press_start_dictation_mode() {
        let mut sm = make_sm();
        let evt = sm.process(&raw(DICTATION_ID, true));
        assert_eq!(evt, Some(HotkeyEvent::PressStart { mode: HotkeyMode::Dictation }));
        assert_eq!(sm.state, PttState::Pressed { mode: HotkeyMode::Dictation });
    }

    #[test]
    fn press_start_command_mode() {
        let mut sm = make_sm();
        let evt = sm.process(&raw(COMMAND_ID, true));
        assert_eq!(evt, Some(HotkeyEvent::PressStart { mode: HotkeyMode::Command }));
        assert_eq!(sm.state, PttState::Pressed { mode: HotkeyMode::Command });
    }

    #[test]
    fn press_end_carries_dictation_mode() {
        let mut sm = make_sm();
        sm.process(&raw(DICTATION_ID, true)); // press
        let evt = sm.process(&raw(DICTATION_ID, false)); // release
        assert_eq!(evt, Some(HotkeyEvent::PressEnd { mode: HotkeyMode::Dictation }));
        assert_eq!(sm.state, PttState::Idle);
    }

    #[test]
    fn press_end_carries_command_mode() {
        let mut sm = make_sm();
        sm.process(&raw(COMMAND_ID, true)); // press command
        let evt = sm.process(&raw(COMMAND_ID, false)); // release
        assert_eq!(evt, Some(HotkeyEvent::PressEnd { mode: HotkeyMode::Command }));
        assert_eq!(sm.state, PttState::Idle);
    }

    #[test]
    fn double_press_is_ignored() {
        let mut sm = make_sm();
        sm.process(&raw(DICTATION_ID, true));
        let evt = sm.process(&raw(DICTATION_ID, true)); // repeat / bounce
        assert_eq!(evt, None, "duplicate press must be silently dropped");
    }

    #[test]
    fn spurious_release_is_ignored() {
        let mut sm = make_sm();
        let evt = sm.process(&raw(DICTATION_ID, false)); // release without prior press
        assert_eq!(evt, None);
        assert_eq!(sm.state, PttState::Idle);
    }

    #[test]
    fn unknown_id_is_ignored() {
        let mut sm = make_sm();
        let evt = sm.process(&raw(OTHER_ID, true));
        assert_eq!(evt, None);
        assert_eq!(sm.state, PttState::Idle);
    }

    #[test]
    fn reset_clears_state_and_resumes() {
        let mut sm = make_sm();
        sm.process(&raw(DICTATION_ID, true)); // press
        sm.reset();
        assert_eq!(sm.state, PttState::Idle, "reset must clear pressed state");
        // After reset, the next press should start fresh.
        let evt = sm.process(&raw(DICTATION_ID, true));
        assert_eq!(evt, Some(HotkeyEvent::PressStart { mode: HotkeyMode::Dictation }));
    }

    #[test]
    fn no_command_id_always_dictation() {
        // When Command variant is disabled, all presses are Dictation.
        let mut sm = PttStateMachine::new(DICTATION_ID, None);
        let evt = sm.process(&raw(DICTATION_ID, true));
        assert_eq!(evt, Some(HotkeyEvent::PressStart { mode: HotkeyMode::Dictation }));
        assert_eq!(sm.state, PttState::Pressed { mode: HotkeyMode::Dictation });
        // Release
        let evt = sm.process(&raw(DICTATION_ID, false));
        assert_eq!(evt, Some(HotkeyEvent::PressEnd { mode: HotkeyMode::Dictation }));
    }

    #[test]
    fn full_dictation_cycle() {
        // Verify a complete press → release cycle for the happy path.
        let mut sm = make_sm();
        assert_eq!(sm.process(&raw(DICTATION_ID, true)), Some(HotkeyEvent::PressStart { mode: HotkeyMode::Dictation }));
        assert_eq!(
            sm.process(&raw(DICTATION_ID, false)),
            Some(HotkeyEvent::PressEnd { mode: HotkeyMode::Dictation })
        );
        // State is idle again.
        assert_eq!(sm.state, PttState::Idle);
    }

    #[test]
    fn full_command_cycle() {
        let mut sm = make_sm();
        assert_eq!(sm.process(&raw(COMMAND_ID, true)), Some(HotkeyEvent::PressStart { mode: HotkeyMode::Command }));
        assert_eq!(
            sm.process(&raw(COMMAND_ID, false)),
            Some(HotkeyEvent::PressEnd { mode: HotkeyMode::Command })
        );
        assert_eq!(sm.state, PttState::Idle);
    }

    /// Cross-id release invariant: mode is fixed at press time, not release time.
    ///
    /// Scenario: user presses the hotkey bare (DICTATION_ID fires), then holds
    /// Shift before releasing (so the release event arrives tagged as COMMAND_ID).
    /// The emitted `PressEnd` must carry `mode: Dictation` — the mode recorded
    /// when the key was first pressed — not the mode implied by the release event.
    #[test]
    fn cross_id_release_carries_press_time_mode() {
        let mut sm = make_sm();

        // Press bare hotkey → Dictation mode, PressStart.
        let start = sm.process(&raw(DICTATION_ID, true));
        assert_eq!(start, Some(HotkeyEvent::PressStart { mode: HotkeyMode::Dictation }));
        assert_eq!(sm.state, PttState::Pressed { mode: HotkeyMode::Dictation });

        // Release arrives tagged as COMMAND_ID (user held Shift before lifting).
        // Mode must be Dictation — fixed at press time, not release time.
        let end = sm.process(&raw(COMMAND_ID, false));
        assert_eq!(
            end,
            Some(HotkeyEvent::PressEnd { mode: HotkeyMode::Dictation }),
            "PressEnd mode must reflect press time, not the id of the release event"
        );
        assert_eq!(sm.state, PttState::Idle);
    }
}
