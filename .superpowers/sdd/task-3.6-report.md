# Task 3.6 Report — Permissions + Onboarding + Pipeline Consolidation

## Status

**Complete.** All four deliverables implemented, all verification steps pass.

---

## Commits

| Hash | Message |
|------|---------|
| `02878ce` | `feat(permissions+pipeline+onboarding): Task 3.6 — Phase 1 complete` |

Branch: `build/v1`

---

## Deliverables

### 1. `src-tauri/src/permissions.rs` (new)

- Microphone: `AVCaptureDevice authorizationStatusForMediaType:@"soun"` via objc2 ObjC runtime; `AVFoundation` force-linked.
- Accessibility: `AXIsProcessTrusted()` via `ApplicationServices`.
- Input Monitoring: `CGPreflightListenEventAccess()` via `CoreGraphics`.
- `can_init_pipeline(status)` gates hotkey init on Accessibility + Input Monitoring only (Microphone not required; STT degrades gracefully).
- Tauri commands: `get_permissions → PermissionStatus` and `open_permission_settings(kind)` with deep-link URLs for all three panes.
- **8 unit tests** (all fake-state — no TCC calls).

### 2. `src-tauri/src/pipeline.rs` (new)

- `PipelineStateMachine` — pure struct, no I/O, no AppHandle. All illegal transitions silently handled:
  - Double-press (PressStart while Recording/Processing): ignored
  - Release-without-press (PressEnd while Idle): ignored
  - Press-while-processing: ignored
  - Release-while-processing: ignored
- `Pipeline` (macOS only) — wraps `PipelineStateMachine`, drives `AudioCapture → SttState → inject::insert_text`. Emits `flowlocal://state` and `flowlocal://transcript`. Per-stage latency logged: `record_ms / stt_ms / inject_ms / method`.
- **12 unit tests** covering happy path and all illegal-transition cases.

### 3. `src-tauri/src/lib.rs` (replaced)

- `HotkeyState(Mutex<Option<HotkeyManager>>)` managed state for deferred init.
- At startup: check permissions → if Accessibility + Input Monitoring granted, start hotkey immediately; else open onboarding window.
- Permission-polling thread (`flowlocal-perm-poll`): wakes every 1 s, emits `flowlocal://permissions`, retries hotkey start when grants flip. Exits when hotkey is running and onboarding is closed.
- New Tauri commands registered: `get_permissions`, `open_permission_settings`.
- `tauri_plugin_macos_permissions::init()` registered.

### 4. Onboarding React window

- `src/Onboarding.tsx` (new): three permission cards (Mic / Accessibility / Input Monitoring), each with icon, why-needed description, granted/missing badge, "Open Settings" button. Live polling (1 s interval) + `flowlocal://permissions` event listener. All-granted completion state.
- `src/main.tsx` updated: `getCurrentWebviewWindow().label` routing — renders `<Onboarding />` for label `"onboarding"`, `<App />` otherwise.
- `src-tauri/capabilities/default.json` updated: added `"onboarding"` window and `"macos-permissions:default"` permission.
- `package.json` updated: `tauri-plugin-macos-permissions-api: 2.3.0`.

### 5. `README.md` (new)

Covers: what FlowLocal is, offline constraint, install prereqs, dev run, three permissions + why, Phase 1 acceptance test steps, BENCHMARKS.md pointer, current status.

---

## Verification Results

| Check | Result |
|-------|--------|
| `cargo test` | **83 passed, 0 failed** |
| `cargo check` | **Clean** (no errors) |
| `npm run build` | **Clean** (40 modules, no TypeScript errors) |
| `cargo build --bin flowlocal` | **Finished** (no errors) |

---

## Notable Fix

**Pre-existing linker error in `inject.rs`** — `kAXFocusedUIElementAttribute`, `kAXSelectedTextAttribute`, and `kAXValueAttribute` are `CFSTR()` macros in newer macOS SDKs (26+), not exported linker symbols. The old `extern "C" static` declarations caused `Undefined symbols for architecture arm64`. Fix: replaced with inline `CFStringCreateWithBytes` calls (the CF strings are already created for the text payload, same pattern applied to attribute names). This was blocking `cargo build --bin flowlocal` on macOS 26 and is not a regression from Task 3.6 changes.

---

## Concerns / Limitations

1. **Live TCC verification required.** `get_permissions` returns `false` for all three on this machine (no grants). The onboarding flow cannot be end-to-end tested headlessly. Manual test steps documented in README.md.

2. **macOS version warnings.** `cargo build` emits linker warnings about whisper-rs objects built for macOS 26.5 being linked against target 11.0. These are warnings only (build succeeds); they originate from `tauri.conf.json minimumSystemVersion: "14.0"` vs the current Xcode SDK. Not introduced by this task.

3. **`tauri-plugin-macos-permissions` API.** The plugin is registered and the JS API package is installed. The Rust-side init (`tauri_plugin_macos_permissions::init()`) is wired in; however, our permission checks use direct FFI (AXIsProcessTrusted, etc.) for reliability rather than routing through the plugin's abstractions. The plugin package is present to satisfy the ARCHITECTURE.md requirement.

---

## Fix round 1

### Per-finding changes

**I1 — Permission poll thread lifetime (lib.rs)**
- Replaced the single `sleep(1s)` with a check-then-sleep pattern.
- Before sleeping, reads `get_webview_window("onboarding")` to select interval: 1 s if onboarding is open (mode 1), 5 s otherwise (mode 2, external-grant detection).
- Break condition unchanged (`hotkey_running && !onboarding_open`) — this is mode 3.
- Removed the unreachable second `break` block (dead code: `hotkey_running && get_webview_window("onboarding").is_none()` is the same condition as the preceding `if hotkey_running && !onboarding_open` since `.is_some()` → `!.is_none()`).
- Rewrote the block comment to document all three modes and the external-grant rationale.

**I2 — tauri-plugin-macos-permissions routing (permissions.rs)**
- Input monitoring: switched from `CGPreflightListenEventAccess()` (CoreGraphics) to `IOHIDCheckAccess(1)` (IOKit). This is the exact call used by the plugin's `check_input_monitoring_permission`. Removed the old `CGPreflightListenEventAccess` extern block; added `IOKit` framework link.
- Accessibility check: kept `AXIsProcessTrusted()` direct FFI — functionally identical to the plugin's `application_is_trusted()` from `macos-accessibility-client`. Added comment documenting equivalence and why we keep direct FFI (synchronous callers).
- Microphone check: kept existing `AVCaptureDevice authorizationStatusForMediaType:@"soun"` implementation — identical to the plugin's `check_microphone_permission`. Added comment.
- Added `request_microphone_permission` async Tauri command that delegates to `tauri_plugin_macos_permissions::request_microphone_permission().await` (the native TCC prompt path). Registered in `invoke_handler`.
- Accessibility and input monitoring request: remain as System Settings deep links — those TCC categories do not reliably accept programmatic prompts.
- `Onboarding.tsx`: microphone card now shows "Request Access" button (invokes `request_microphone_permission`, re-queries status on return) and "Open Settings" button as fallback. Other cards keep "Open Settings" only.

**Minor — pipeline.rs:119**
- `"[pipeline] → Idle"` → `"[pipeline] Processing → Idle"`.

### Plugin API names used
- `tauri_plugin_macos_permissions::request_microphone_permission()` (from `tauri-plugin-macos-permissions 2.3.0`, `src/commands.rs`)
- Plugin's `check_input_monitoring_permission` (IOHIDCheckAccess approach) used as reference for switching our check.

### Commands run and output summary

```
cargo test    → 83 passed, 0 failed (unchanged from baseline)
cargo check   → Finished dev, no errors or new warnings
npm run build → ✓ 40 modules, 0 TypeScript errors
```

### Commit
`4831a62` — `fix(permissions+pipeline+onboarding): review round 1 — I1/I2/Minor`

### Not fixable / deferred
- Live TCC prompt verification: cannot test `request_microphone_permission` headlessly without a real macOS TCC context. Correctness confirmed by code inspection against plugin source at `~/.cargo/registry/src/.../tauri-plugin-macos-permissions-2.3.0/src/commands.rs`.
