# Onboarding UX Fix — Request Access Buttons + Dev-Build Path Hint

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Close the onboarding UX gap where Accessibility and Input Monitoring show only an "Open Settings" button with no guidance, causing confusion on dev builds where the binary is not listed in macOS TCC panes.

**Architecture:** Add three Tauri commands to `permissions.rs` (`request_accessibility_permission`, `request_input_monitoring_permission`, `get_app_binary_path`); update `Onboarding.tsx` to invoke them and show a one-sentence hint with the binary path; update README acceptance checklist item 8 with dev-build guidance.

**Tech Stack:** Rust/Tauri 2 (macOS FFI via ApplicationServices + IOKit + CoreFoundation), React/TypeScript (Tauri frontend).

## Global Constraints

- Branch: `build/v1` in `/Users/chao.gan/Code/HealthCatalyst/central_ai_workspace/Repos/FlowLocal`
- `cargo test` must pass clean; `cargo check` must pass clean; `npm run build` must pass clean
- Do NOT trigger real TCC prompts (headless env) — commands compile and register but are not integration-tested
- Conventional commits on `build/v1`
- Write findings to `.superpowers/sdd/onboarding-ux-fix-report.md`
- Follow existing FFI style: `*const c_void` for opaque CF types, `CfGuard`-style RAII drop for CFRelease, `#[cfg(target_os = "macos")]` guards on all platform-specific code

---

## File Map

| File | Change |
|------|--------|
| `src-tauri/src/permissions.rs` | Add 3 new commands + CoreFoundation extern block + local CfGuard |
| `src-tauri/src/lib.rs` | Register 3 new commands in `invoke_handler!` |
| `src/Onboarding.tsx` | Add Request Access buttons + hint line for Accessibility & Input Monitoring |
| `README.md` | Update checklist item 8 with dev-build note |

---

## Task 1: Add three new Tauri commands to permissions.rs

**Files:**
- Modify: `src-tauri/src/permissions.rs`

**Interfaces:**
- Produces: `request_accessibility_permission() -> Result<(), String>` (async Tauri command)
- Produces: `request_input_monitoring_permission() -> Result<(), String>` (async Tauri command)
- Produces: `get_app_binary_path() -> Result<String, String>` (Tauri command)

---

- [ ] **Step 1: Add CoreFoundation extern block + local CfGuard to permissions.rs**

In `src-tauri/src/permissions.rs`, add after the existing `IOKit` extern block (after `fn check_input_monitoring` ends, around line 75) and before the microphone check section:

```rust
// ── CoreFoundation (for AXIsProcessTrustedWithOptions dict) ──────────────────

#[cfg(target_os = "macos")]
#[link(name = "CoreFoundation", kind = "framework")]
extern "C" {
    fn CFRelease(cf: *const std::ffi::c_void);
    fn CFDictionaryCreate(
        allocator: *const std::ffi::c_void,
        keys: *const *const std::ffi::c_void,
        values: *const *const std::ffi::c_void,
        num_values: isize,
        key_callbacks: *const std::ffi::c_void,
        value_callbacks: *const std::ffi::c_void,
    ) -> *const std::ffi::c_void;
    static kCFBooleanTrue: *const std::ffi::c_void;
}

/// RAII guard that calls CFRelease on drop — prevents CF object leaks.
#[cfg(target_os = "macos")]
struct CfGuard(*const std::ffi::c_void);

#[cfg(target_os = "macos")]
impl Drop for CfGuard {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe { CFRelease(self.0) }
        }
    }
}
```

- [ ] **Step 2: Extend ApplicationServices extern block with AXIsProcessTrustedWithOptions + kAXTrustedCheckOptionPrompt**

Find the existing `extern "C"` block under `#[link(name = "ApplicationServices", kind = "framework")]` in permissions.rs (currently contains only `fn AXIsProcessTrusted() -> bool`). Add two declarations to that block:

```rust
#[cfg(target_os = "macos")]
#[link(name = "ApplicationServices", kind = "framework")]
extern "C" {
    fn AXIsProcessTrusted() -> bool;
    fn AXIsProcessTrustedWithOptions(options: *const std::ffi::c_void) -> bool;
    static kAXTrustedCheckOptionPrompt: *const std::ffi::c_void; // CFStringRef
}
```

- [ ] **Step 3: Extend IOKit extern block with IOHIDRequestAccess**

Find the existing `extern "C"` block under `#[link(name = "IOKit", kind = "framework")]` (currently contains only `fn IOHIDCheckAccess(request: u32) -> u32`). Add one declaration:

```rust
#[cfg(target_os = "macos")]
#[link(name = "IOKit", kind = "framework")]
extern "C" {
    fn IOHIDCheckAccess(request: u32) -> u32;
    fn IOHIDRequestAccess(request: u32) -> bool;
}
```

- [ ] **Step 4: Add the three new Tauri commands**

At the bottom of `src-tauri/src/permissions.rs`, before the `#[cfg(test)]` block, add:

```rust
/// Trigger the macOS Accessibility TCC prompt and add the app to the
/// Accessibility list.
///
/// Calls `AXIsProcessTrustedWithOptions({ kAXTrustedCheckOptionPrompt: true })`.
/// macOS shows a grant dialog (or focuses the System Settings pane if already shown).
/// The return value mirrors the post-call trust state; callers should re-query
/// `get_permissions` to read the updated status.
///
/// On non-macOS or if the dict allocation fails, returns Ok(()) silently.
#[tauri::command]
pub async fn request_accessibility_permission() -> Result<(), String> {
    #[cfg(target_os = "macos")]
    {
        use std::ffi::c_void;
        unsafe {
            // Build { kAXTrustedCheckOptionPrompt: kCFBooleanTrue }
            let keys: [*const c_void; 1] = [kAXTrustedCheckOptionPrompt];
            let values: [*const c_void; 1] = [kCFBooleanTrue];
            let dict = CFDictionaryCreate(
                std::ptr::null(), // kCFAllocatorDefault
                keys.as_ptr(),
                values.as_ptr(),
                1,
                std::ptr::null(), // no retain/release callbacks needed for static constants
                std::ptr::null(),
            );
            if !dict.is_null() {
                let _guard = CfGuard(dict);
                AXIsProcessTrustedWithOptions(dict);
            }
        }
    }
    Ok(())
}

/// Trigger the macOS Input Monitoring TCC prompt and add the app to the
/// Input Monitoring list.
///
/// Calls `IOHIDRequestAccess(kIOHIDRequestTypeListenEvent = 1)`.
/// macOS shows a grant dialog (or focuses the System Settings pane if already shown).
/// Callers should re-query `get_permissions` to read the updated status.
#[tauri::command]
pub async fn request_input_monitoring_permission() -> Result<(), String> {
    #[cfg(target_os = "macos")]
    {
        unsafe {
            // kIOHIDRequestTypeListenEvent = 1
            IOHIDRequestAccess(1);
        }
    }
    Ok(())
}

/// Return the path of the running binary.
///
/// On a `tauri dev` (unbundled) build this is the debug binary path, e.g.
/// `…/src-tauri/target/debug/flowlocal`. The frontend uses this to display the
/// manual-add hint when the binary is not yet listed in System Settings.
#[tauri::command]
pub fn get_app_binary_path() -> Result<String, String> {
    std::env::current_exe()
        .map(|p| p.display().to_string())
        .map_err(|e| format!("current_exe failed: {e}"))
}
```

- [ ] **Step 5: Run cargo check**

```bash
cd /Users/chao.gan/Code/HealthCatalyst/central_ai_workspace/Repos/FlowLocal/src-tauri && cargo check 2>&1
```

Expected: `Finished` with no errors. Fix any type or linkage errors before proceeding.

- [ ] **Step 6: Run cargo test**

```bash
cd /Users/chao.gan/Code/HealthCatalyst/central_ai_workspace/Repos/FlowLocal/src-tauri && cargo test 2>&1
```

Expected: all existing tests pass (8 tests in permissions, no regressions elsewhere).

- [ ] **Step 7: Commit permissions.rs changes**

```bash
cd /Users/chao.gan/Code/HealthCatalyst/central_ai_workspace/Repos/FlowLocal
git add src-tauri/src/permissions.rs
git commit -m "$(cat <<'EOF'
feat(permissions): add request_accessibility/input_monitoring/get_app_binary_path commands

AXIsProcessTrustedWithOptions prompts and auto-lists the binary in the
Accessibility TCC pane. IOHIDRequestAccess(1) does the same for Input
Monitoring. get_app_binary_path exposes the running binary path so the
onboarding UI can render the manual ⌘⇧G hint for dev builds.

Co-Authored-By: Claude Fable 5 <noreply@anthropic.com>
EOF
)"
```

---

## Task 2: Register new commands in lib.rs

**Files:**
- Modify: `src-tauri/src/lib.rs`

**Interfaces:**
- Consumes: `permissions::request_accessibility_permission`, `permissions::request_input_monitoring_permission`, `permissions::get_app_binary_path` from Task 1

---

- [ ] **Step 1: Add three commands to invoke_handler**

Find the `invoke_handler!(tauri::generate_handler![...])` block in `src-tauri/src/lib.rs`. Add the three new commands alongside the existing permission commands:

```rust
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
        ])
```

- [ ] **Step 2: Run cargo check again**

```bash
cd /Users/chao.gan/Code/HealthCatalyst/central_ai_workspace/Repos/FlowLocal/src-tauri && cargo check 2>&1
```

Expected: `Finished` with no errors.

- [ ] **Step 3: Commit lib.rs change**

```bash
cd /Users/chao.gan/Code/HealthCatalyst/central_ai_workspace/Repos/FlowLocal
git add src-tauri/src/lib.rs
git commit -m "$(cat <<'EOF'
feat(lib): register request_accessibility, request_input_monitoring, get_app_binary_path commands

Co-Authored-By: Claude Fable 5 <noreply@anthropic.com>
EOF
)"
```

---

## Task 3: Update Onboarding.tsx with Request Access buttons and path hint

**Files:**
- Modify: `src/Onboarding.tsx`

**Interfaces:**
- Consumes: `request_accessibility_permission()` — `invoke<void>` call
- Consumes: `request_input_monitoring_permission()` — `invoke<void>` call
- Consumes: `get_app_binary_path()` — `invoke<string>` call, returns binary path string

---

- [ ] **Step 1: Add appBinaryPath state and fetch in useEffect**

In `src/Onboarding.tsx`, add `appBinaryPath` state and populate it once on mount. Find the `useState` declarations near the top of the component and add:

```tsx
const [appBinaryPath, setAppBinaryPath] = useState<string>("");
```

Find the `useEffect` that polls permissions. Add a one-time fetch of the binary path **before** the polling interval setup (right after the first `fetchPerms()` call and before `const interval = setInterval(...)`):

```tsx
    // Fetch binary path once (used in the dev-build path hint).
    invoke<string>("get_app_binary_path")
      .then((p) => { if (!cancelled) setAppBinaryPath(p); })
      .catch(() => {}); // non-fatal
```

- [ ] **Step 2: Add requestAccessibility and requestInputMonitoring functions**

Add these two functions after the existing `requestMicrophone` function (before the `if (allGranted)` return):

```tsx
  async function requestAccessibility() {
    try {
      await invoke("request_accessibility_permission");
    } catch (e) {
      console.error("request_accessibility_permission failed:", e);
    }
    try {
      const p = await invoke<PermissionStatus>("get_permissions");
      setPerms(p);
    } catch (e) {
      console.error("get_permissions failed:", e);
    }
  }

  async function requestInputMonitoring() {
    try {
      await invoke("request_input_monitoring_permission");
    } catch (e) {
      console.error("request_input_monitoring_permission failed:", e);
    }
    try {
      const p = await invoke<PermissionStatus>("get_permissions");
      setPerms(p);
    } catch (e) {
      console.error("get_permissions failed:", e);
    }
  }
```

- [ ] **Step 3: Refactor the card render to support a hint row**

The hint needs to appear below the left/right row. Change the card's root `<div>` render from a horizontal flex to a column flex that contains an inner row div plus an optional hint div. Replace the existing CARDS.map render block with:

```tsx
        {CARDS.map((card) => {
          const granted = perms[card.key];
          const needsHint =
            !granted &&
            (card.kind === "accessibility" || card.kind === "input_monitoring");
          return (
            <div
              key={card.kind}
              style={{
                ...styles.card,
                ...(needsHint ? styles.cardWithHint : {}),
              }}
            >
              <div style={styles.cardRow}>
                <div style={styles.cardLeft}>
                  <span style={styles.cardIcon}>{card.icon}</span>
                  <div style={styles.cardText}>
                    <div style={styles.cardName}>{card.name}</div>
                    <div style={styles.cardWhy}>{card.why}</div>
                  </div>
                </div>
                <div style={styles.cardRight}>
                  <span
                    style={{
                      ...styles.badge,
                      ...(granted ? styles.badgeGranted : styles.badgeMissing),
                    }}
                  >
                    {granted ? "Granted" : "Missing"}
                  </span>
                  {!granted && card.kind === "microphone" && (
                    <>
                      <button style={styles.primaryBtn} onClick={requestMicrophone}>
                        Request Access
                      </button>
                      <button
                        style={styles.openBtn}
                        onClick={() => openSettings(card.kind)}
                      >
                        Open Settings
                      </button>
                    </>
                  )}
                  {!granted && card.kind === "accessibility" && (
                    <>
                      <button
                        style={styles.primaryBtn}
                        onClick={requestAccessibility}
                      >
                        Request Access
                      </button>
                      <button
                        style={styles.openBtn}
                        onClick={() => openSettings(card.kind)}
                      >
                        Open Settings
                      </button>
                    </>
                  )}
                  {!granted && card.kind === "input_monitoring" && (
                    <>
                      <button
                        style={styles.primaryBtn}
                        onClick={requestInputMonitoring}
                      >
                        Request Access
                      </button>
                      <button
                        style={styles.openBtn}
                        onClick={() => openSettings(card.kind)}
                      >
                        Open Settings
                      </button>
                    </>
                  )}
                </div>
              </div>
              {needsHint && (
                <div style={styles.hint}>
                  Enable "flowlocal" in the list. Not listed? Click +, press{" "}
                  <kbd style={styles.kbd}>⌘⇧G</kbd>, and add:{" "}
                  <code style={styles.hintPath}>
                    {appBinaryPath || "…"}
                  </code>
                </div>
              )}
            </div>
          );
        })}
```

- [ ] **Step 4: Add new style entries**

In the `const styles = { ... } as const` object, add these new entries (append before the closing `} as const`):

```tsx
  cardWithHint: {
    flexDirection: "column" as const,
    alignItems: "stretch",
    gap: 8,
  },
  cardRow: {
    display: "flex" as const,
    alignItems: "center",
    justifyContent: "space-between",
    gap: 12,
  },
  primaryBtn: {
    padding: "5px 10px",
    borderRadius: 7,
    border: "1px solid #0a7aff",
    background: "#0a7aff",
    fontSize: 12,
    fontWeight: 600,
    cursor: "pointer",
    color: "#fff",
  },
  hint: {
    fontSize: 11,
    color: "#888",
    lineHeight: 1.5,
    paddingTop: 2,
  },
  hintPath: {
    fontFamily: "ui-monospace, Menlo, monospace",
    fontSize: 10,
    color: "#555",
    wordBreak: "break-all" as const,
  },
```

- [ ] **Step 5: Run npm build**

```bash
cd /Users/chao.gan/Code/HealthCatalyst/central_ai_workspace/Repos/FlowLocal && npm run build 2>&1
```

Expected: build succeeds with no TypeScript errors.

- [ ] **Step 6: Commit Onboarding.tsx**

```bash
cd /Users/chao.gan/Code/HealthCatalyst/central_ai_workspace/Repos/FlowLocal
git add src/Onboarding.tsx
git commit -m "$(cat <<'EOF'
feat(onboarding): add Request Access buttons and path hint for Accessibility and Input Monitoring

Mirrors the existing Microphone card pattern. Shows a one-line hint while
Missing with the binary path for the manual + / ⌘⇧G workaround on dev builds.

Co-Authored-By: Claude Fable 5 <noreply@anthropic.com>
EOF
)"
```

---

## Task 4: Update README acceptance checklist

**Files:**
- Modify: `README.md`

---

- [ ] **Step 1: Update checklist item 8**

Find the existing item 8 in the `## Human acceptance checklist` section:

```markdown
- [ ] **8. Onboarding/permissions** — Revoke Accessibility permission in System Settings → Privacy & Security → Accessibility. Relaunch app. Onboarding window appears. Grant permission. App starts hotkey without restart.
```

Replace it with:

```markdown
- [ ] **8. Onboarding/permissions** — Revoke Accessibility permission in System Settings → Privacy & Security → Accessibility. Relaunch app. Onboarding window appears. Click **Request Access** — macOS shows the grant dialog and adds the app to the list automatically. Grant permission. Badges update within 1 s; app starts hotkey without restart.
  - **Dev-build note:** A `tauri dev` build (unbundled binary at `src-tauri/target/debug/flowlocal`) may not appear in System Settings automatically. If the app is not listed after clicking Request Access, click **+**, press **⌘⇧G**, paste the binary path shown in the hint, and click Open. The same applies to Input Monitoring.
  - **Tap-dead quirk:** If both badges show Granted but the hotkey doesn't respond, quit and relaunch — the CGEventTap requires a fresh process start after TCC state changes in some macOS versions.
```

- [ ] **Step 2: Commit README**

```bash
cd /Users/chao.gan/Code/HealthCatalyst/central_ai_workspace/Repos/FlowLocal
git add README.md
git commit -m "$(cat <<'EOF'
docs(readme): update onboarding checklist with dev-build path hint and tap-dead restart note

Co-Authored-By: Claude Fable 5 <noreply@anthropic.com>
EOF
)"
```

---

## Task 5: Write SDD report

**Files:**
- Create: `.superpowers/sdd/onboarding-ux-fix-report.md`

---

- [ ] **Step 1: Write the report**

Create `.superpowers/sdd/onboarding-ux-fix-report.md` documenting what changed and why:

```markdown
# Onboarding UX Fix — Report

## Summary

Closed the onboarding UX gap identified during live user testing on macOS 26.5 (dev build).
The app previously showed only "Open Settings" for Accessibility and Input Monitoring with no
guidance on what to do once there, and no workaround for dev builds where the binary is not listed.

## Changes

### permissions.rs
- Added CoreFoundation extern block: `CFRelease`, `CFDictionaryCreate`, `kCFBooleanTrue`
- Added local `CfGuard` RAII struct (same pattern as inject.rs)
- Extended ApplicationServices extern block: `AXIsProcessTrustedWithOptions`, `kAXTrustedCheckOptionPrompt`
- Extended IOKit extern block: `IOHIDRequestAccess`
- New command `request_accessibility_permission`: calls `AXIsProcessTrustedWithOptions({kAXTrustedCheckOptionPrompt: true})` — prompts and auto-lists
- New command `request_input_monitoring_permission`: calls `IOHIDRequestAccess(1)` — prompts and auto-lists
- New command `get_app_binary_path`: returns `std::env::current_exe()` display string

### lib.rs
- Registered all three new commands in `invoke_handler!`

### Onboarding.tsx
- Added `appBinaryPath` state, fetched once on mount via `get_app_binary_path`
- Added `requestAccessibility()` and `requestInputMonitoring()` functions
- Accessibility and Input Monitoring cards now have "Request Access" (primary, blue) + "Open Settings" (secondary) — mirrors the Microphone card pattern
- Added one-line hint under Accessibility and Input Monitoring cards while Missing:
  "Enable 'flowlocal' in the list. Not listed? Click +, press ⌘⇧G, and add: <binary path>"
- Added styles: `cardWithHint`, `cardRow`, `primaryBtn`, `hint`, `hintPath`

### README.md
- Updated checklist item 8 with Request Access flow, dev-build manual-add note, and tap-dead restart quirk

## Verification

- `cargo check`: clean
- `cargo test`: all 8 existing permissions tests pass, no regressions
- `npm run build`: clean, no TypeScript errors
```

- [ ] **Step 2: Commit report**

```bash
cd /Users/chao.gan/Code/HealthCatalyst/central_ai_workspace/Repos/FlowLocal
git add .superpowers/sdd/onboarding-ux-fix-report.md
git commit -m "$(cat <<'EOF'
docs(sdd): add onboarding-ux-fix-report

Co-Authored-By: Claude Fable 5 <noreply@anthropic.com>
EOF
)"
```

---

## Self-Review

**Spec coverage check:**

| Spec requirement | Covered by |
|-----------------|-----------|
| `request_accessibility_permission` via `AXIsProcessTrustedWithOptions` | Task 1 Step 4 |
| `request_input_monitoring_permission` via `IOHIDRequestAccess(1)` | Task 1 Step 4 |
| Register both commands | Task 2 Step 1 |
| `get_app_binary_path` command | Task 1 Step 4 |
| Accessibility card: primary "Request Access" + secondary "Open Settings" | Task 3 Step 3 |
| Input Monitoring card: primary "Request Access" + secondary "Open Settings" | Task 3 Step 3 |
| One-line hint with ⌘⇧G and binary path | Task 3 Steps 3–4 |
| Path rendered monospace, small | Task 3 Step 4 (`hintPath` style) |
| After Request Access click, rely on existing 1s poll | No change needed — poll already exists |
| `cargo test` + `cargo check` clean | Task 1 Steps 5–6, Task 2 Step 2 |
| `npm run build` clean | Task 3 Step 5 |
| Conventional commits | Every task's commit step |
| Write to `.superpowers/sdd/onboarding-ux-fix-report.md` | Task 5 |
| README acceptance checklist update | Task 4 |

**Placeholder scan:** No TBD/TODO/placeholder text found.

**Type consistency:**
- `request_accessibility_permission` declared in permissions.rs (Task 1 Step 4), registered in lib.rs (Task 2 Step 1), invoked as `"request_accessibility_permission"` in Onboarding.tsx (Task 3 Step 2) — consistent.
- `request_input_monitoring_permission` — same check, consistent.
- `get_app_binary_path` — same check, consistent.
- `appBinaryPath` state (Task 3 Step 1) used in hint render (Task 3 Step 3) — consistent.
- `cardWithHint`, `cardRow`, `primaryBtn`, `hint`, `hintPath` defined in styles (Task 3 Step 4) and referenced in render (Task 3 Step 3) — consistent.
