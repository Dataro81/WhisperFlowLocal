//! Per-app context awareness (Phase 3 / Task 5.1).
//!
//! Captures the frontmost application at hotkey PRESS time, categorizes it via
//! a built-in bundle-ID map merged with a user-editable `app_categories` settings
//! override, and returns an LLM tone-guidance string for the dictation cleanup pass.
//!
//! ## Architecture binding (ARCHITECTURE.md)
//! - Bundle ID only — no window titles, no screenshots (constraint R1).
//! - [`frontmost_app()`] is captured at PRESS time (the paste target app is in
//!   focus then); the result is stored in the pipeline for the whole dictation.
//! - The tone string is appended to the Ollama system prompt as a
//!   `"Tone for this app:"` section, guiding register without altering facts.
//!
//! ## Phase 5 note (settings UI)
//! The settings-window category-override editor (bundle ID → category dropdown)
//! is deferred to Phase 5 polish.  The `app_categories` field in `Settings` is
//! fully wired; only the editor UI is missing (noted in README).

use std::collections::HashMap;

// ── Public types ──────────────────────────────────────────────────────────────

/// Information about the frontmost application captured at hotkey press time.
#[derive(Debug, Clone)]
pub struct AppInfo {
    /// macOS bundle identifier (e.g., `"com.tinyspeck.slackmacgap"`).
    pub bundle_id: String,
    /// Localized display name (e.g., `"Slack"`). May be empty if unavailable.
    pub name: String,
}

/// LLM tone category derived from the frontmost application.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AppCategory {
    /// Email clients — complete sentences, greeting/sign-off preserved, professional punctuation.
    Email,
    /// Work chat (Slack, Teams) — concise, sentence case, light punctuation, no salutations.
    WorkChat,
    /// Personal chat (Messages, WhatsApp, Telegram, Discord) — casual, contractions OK, minimal punctuation.
    PersonalChat,
    /// Code editors / terminals — verbatim-leaning, no identifier reformatting, no smart quotes.
    Code,
    /// Everything else — neutral, current default cleanup behaviour (no tone section appended).
    Other,
}

impl AppCategory {
    /// Stable string representation used in `TranscriptEvent.category` and settings overrides.
    pub fn as_str(self) -> &'static str {
        match self {
            AppCategory::Email => "Email",
            AppCategory::WorkChat => "WorkChat",
            AppCategory::PersonalChat => "PersonalChat",
            AppCategory::Code => "Code",
            AppCategory::Other => "Other",
        }
    }
}

// ── frontmost_app (macOS only) ────────────────────────────────────────────────

/// Return the bundle identifier and display name of the frontmost (key) application.
///
/// Uses `NSWorkspace.sharedWorkspace.frontmostApplication` via `objc2-app-kit`.
/// Returns `None` if the workspace query fails (no focused app, etc.).
///
/// **Must be called at hotkey PRESS time**, before the user's target app loses focus.
/// After press, FlowLocal itself may become frontmost — the window that was in
/// focus at the moment of press is the intended paste target.
#[cfg(target_os = "macos")]
pub fn frontmost_app() -> Option<AppInfo> {
    use objc2_app_kit::NSWorkspace;
    // SAFETY: Calling NSWorkspace on any thread is documented safe; only UI
    // mutations must be main-thread.  We read-only here.
    let ws = NSWorkspace::sharedWorkspace();
    let app = ws.frontmostApplication()?;
    let bundle_id = app.bundleIdentifier()?.to_string();
    let name = app
        .localizedName()
        .map(|n| n.to_string())
        .unwrap_or_default();
    Some(AppInfo { bundle_id, name })
}

// ── Default category map ──────────────────────────────────────────────────────

/// Apply the built-in default category map to a lower-cased bundle ID.
///
/// Handles exact matches for all named apps from the task brief, plus a
/// `com.jetbrains.` prefix match for all JetBrains IDEs.
fn default_category(bundle_id_lower: &str) -> AppCategory {
    // ── Email ─────────────────────────────────────────────────────────────────
    if matches!(
        bundle_id_lower,
        "com.apple.mail"
            | "com.microsoft.outlook"
            | "com.readdle.smartemail"   // Spark 2
            | "com.sparkmailapp.spark"   // Spark 3 / Desktop
    ) {
        return AppCategory::Email;
    }

    // ── WorkChat ──────────────────────────────────────────────────────────────
    if matches!(
        bundle_id_lower,
        "com.tinyspeck.slackmacgap"
            | "com.microsoft.teams"
            | "com.microsoft.teams2"
    ) {
        return AppCategory::WorkChat;
    }

    // ── PersonalChat ──────────────────────────────────────────────────────────
    if matches!(
        bundle_id_lower,
        "com.apple.ichat"                         // Messages (legacy name)
            | "com.apple.mobilesms"              // Messages (macOS 13+)
            | "com.whatsapp.whatsapp"
            | "org.whispersystems.signal-desktop"
            | "com.telegram.desktop"
            | "ru.keepcoder.telegram"
            | "com.hnc.discord"
    ) {
        return AppCategory::PersonalChat;
    }

    // ── Code ──────────────────────────────────────────────────────────────────
    if matches!(
        bundle_id_lower,
        "com.apple.dt.xcode"
            | "com.microsoft.vscode"
            | "com.todesktop.230313mzl4w4u92" // Cursor
            | "com.apple.terminal"
            | "com.googlecode.iterm2"
            | "com.mitchellh.ghostty"
            | "dev.warp.warp-stable"
    ) {
        return AppCategory::Code;
    }
    // JetBrains IDEs share a common bundle-ID prefix (IDEA, PyCharm, WebStorm, …).
    if bundle_id_lower.starts_with("com.jetbrains.") {
        return AppCategory::Code;
    }

    AppCategory::Other
}

// ── Public categorize API ─────────────────────────────────────────────────────

/// Return the [`AppCategory`] for `bundle_id`.
///
/// Merges the built-in default map with `overrides` (from `Settings::app_categories`).
/// User overrides take precedence: an exact, case-insensitive key match in `overrides`
/// wins over the built-in map.
pub fn categorize(bundle_id: &str, overrides: &HashMap<String, String>) -> AppCategory {
    let bid_lower = bundle_id.to_lowercase();

    // User overrides win (exact match, case-insensitive key comparison).
    for (key, val) in overrides {
        if key.to_lowercase() == bid_lower {
            return parse_category(val);
        }
    }

    default_category(&bid_lower)
}

/// Parse a category string (case-insensitive). Unknown strings → [`AppCategory::Other`].
fn parse_category(s: &str) -> AppCategory {
    match s.to_lowercase().as_str() {
        "email" => AppCategory::Email,
        "workchat" => AppCategory::WorkChat,
        "personalchat" => AppCategory::PersonalChat,
        "code" => AppCategory::Code,
        _ => AppCategory::Other,
    }
}

// ── Tone prompts ──────────────────────────────────────────────────────────────

/// Return the LLM tone-guidance string for `category`, or `None` for [`AppCategory::Other`].
///
/// The returned string is appended to the Ollama system prompt as a
/// "Tone for this app:" section.  Returning `None` for `Other` preserves the
/// existing default cleanup behaviour without any tone guidance.
pub fn tone_prompt(category: AppCategory) -> Option<&'static str> {
    match category {
        AppCategory::Other => None,

        AppCategory::Email => Some(
            "Tone for this app: Email. Use complete sentences. \
             If the speaker dictated a greeting or sign-off, preserve it verbatim. \
             Apply professional punctuation. Avoid fragments.",
        ),

        AppCategory::WorkChat => Some(
            "Tone for this app: Work chat (e.g., Slack, Teams). \
             Be concise. Use sentence case. Light punctuation is fine. \
             No salutations needed. Trim filler words but keep the full meaning.",
        ),

        AppCategory::PersonalChat => Some(
            "Tone for this app: Personal chat (e.g., Messages, WhatsApp, Telegram). \
             Casual tone is fine. Contractions are OK. Minimal punctuation. \
             Match the informal register of the speaker.",
        ),

        AppCategory::Code => Some(
            "Tone for this app: Code editor or terminal. \
             Lean verbatim: do not reformat identifiers or technical terms. \
             Use straight ASCII quotes only — no smart or curly quotes. \
             Do not convert spoken sequences into formatted lists. \
             Preserve all technical vocabulary exactly as spoken.",
        ),
    }
}

// ── Unit tests ────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    fn no_overrides() -> HashMap<String, String> {
        HashMap::new()
    }

    // ── Default map — Email ───────────────────────────────────────────────────

    #[test]
    fn categorize_mail_is_email() {
        assert_eq!(categorize("com.apple.mail", &no_overrides()), AppCategory::Email);
    }

    #[test]
    fn categorize_outlook_is_email() {
        // Case-insensitive bundle-ID comparison.
        assert_eq!(categorize("com.microsoft.Outlook", &no_overrides()), AppCategory::Email);
    }

    #[test]
    fn categorize_spark2_is_email() {
        assert_eq!(categorize("com.readdle.smartemail", &no_overrides()), AppCategory::Email);
    }

    #[test]
    fn categorize_spark3_is_email() {
        assert_eq!(categorize("com.sparkmailapp.spark", &no_overrides()), AppCategory::Email);
    }

    // ── Default map — WorkChat ────────────────────────────────────────────────

    #[test]
    fn categorize_slack_is_workchat() {
        assert_eq!(
            categorize("com.tinyspeck.slackmacgap", &no_overrides()),
            AppCategory::WorkChat
        );
    }

    #[test]
    fn categorize_teams_classic_is_workchat() {
        assert_eq!(categorize("com.microsoft.teams", &no_overrides()), AppCategory::WorkChat);
    }

    #[test]
    fn categorize_teams_new_is_workchat() {
        assert_eq!(categorize("com.microsoft.teams2", &no_overrides()), AppCategory::WorkChat);
    }

    // ── Default map — PersonalChat ────────────────────────────────────────────

    #[test]
    fn categorize_messages_ichat_is_personal_chat() {
        assert_eq!(categorize("com.apple.iChat", &no_overrides()), AppCategory::PersonalChat);
    }

    #[test]
    fn categorize_messages_mobilesms_is_personal_chat() {
        assert_eq!(categorize("com.apple.MobileSMS", &no_overrides()), AppCategory::PersonalChat);
    }

    #[test]
    fn categorize_whatsapp_is_personal_chat() {
        assert_eq!(categorize("com.whatsapp.WhatsApp", &no_overrides()), AppCategory::PersonalChat);
    }

    #[test]
    fn categorize_telegram_desktop_is_personal_chat() {
        assert_eq!(
            categorize("com.telegram.desktop", &no_overrides()),
            AppCategory::PersonalChat
        );
    }

    #[test]
    fn categorize_telegram_native_is_personal_chat() {
        assert_eq!(
            categorize("ru.keepcoder.Telegram", &no_overrides()),
            AppCategory::PersonalChat
        );
    }

    #[test]
    fn categorize_discord_is_personal_chat() {
        assert_eq!(categorize("com.hnc.Discord", &no_overrides()), AppCategory::PersonalChat);
    }

    // ── Default map — Code ────────────────────────────────────────────────────

    #[test]
    fn categorize_xcode_is_code() {
        assert_eq!(categorize("com.apple.dt.Xcode", &no_overrides()), AppCategory::Code);
    }

    #[test]
    fn categorize_vscode_is_code() {
        assert_eq!(categorize("com.microsoft.VSCode", &no_overrides()), AppCategory::Code);
    }

    #[test]
    fn categorize_cursor_is_code() {
        assert_eq!(
            categorize("com.todesktop.230313mzl4w4u92", &no_overrides()),
            AppCategory::Code
        );
    }

    #[test]
    fn categorize_jetbrains_intellij_is_code() {
        assert_eq!(
            categorize("com.jetbrains.intellij.ce", &no_overrides()),
            AppCategory::Code
        );
    }

    #[test]
    fn categorize_jetbrains_pycharm_is_code() {
        assert_eq!(categorize("com.jetbrains.pycharm", &no_overrides()), AppCategory::Code);
    }

    #[test]
    fn categorize_jetbrains_webstorm_is_code() {
        assert_eq!(categorize("com.jetbrains.webstorm", &no_overrides()), AppCategory::Code);
    }

    #[test]
    fn categorize_terminal_is_code() {
        assert_eq!(categorize("com.apple.Terminal", &no_overrides()), AppCategory::Code);
    }

    #[test]
    fn categorize_iterm2_is_code() {
        assert_eq!(categorize("com.googlecode.iterm2", &no_overrides()), AppCategory::Code);
    }

    #[test]
    fn categorize_ghostty_is_code() {
        assert_eq!(categorize("com.mitchellh.ghostty", &no_overrides()), AppCategory::Code);
    }

    #[test]
    fn categorize_warp_is_code() {
        assert_eq!(categorize("dev.warp.Warp-Stable", &no_overrides()), AppCategory::Code);
    }

    // ── Default map — Other ───────────────────────────────────────────────────

    #[test]
    fn categorize_unknown_app_is_other() {
        assert_eq!(categorize("com.example.unknownapp", &no_overrides()), AppCategory::Other);
    }

    #[test]
    fn categorize_empty_bundle_id_is_other() {
        assert_eq!(categorize("", &no_overrides()), AppCategory::Other);
    }

    // ── Override precedence ───────────────────────────────────────────────────

    #[test]
    fn override_wins_over_default_map() {
        // Reclassify Slack as Email — silly, but verifies override precedence.
        let mut overrides = HashMap::new();
        overrides.insert("com.tinyspeck.slackmacgap".to_string(), "Email".to_string());
        assert_eq!(
            categorize("com.tinyspeck.slackmacgap", &overrides),
            AppCategory::Email,
            "user override must take precedence over built-in default map"
        );
    }

    #[test]
    fn override_key_comparison_is_case_insensitive() {
        let mut overrides = HashMap::new();
        overrides.insert("COM.EXAMPLE.MYAPP".to_string(), "WorkChat".to_string());
        assert_eq!(
            categorize("com.example.myapp", &overrides),
            AppCategory::WorkChat,
            "override key lookup must be case-insensitive"
        );
    }

    #[test]
    fn override_unknown_category_falls_back_to_other() {
        let mut overrides = HashMap::new();
        overrides.insert("com.example.app".to_string(), "RandomCategory".to_string());
        assert_eq!(
            categorize("com.example.app", &overrides),
            AppCategory::Other,
            "unknown category string in override must fall back to Other"
        );
    }

    #[test]
    fn non_matching_override_does_not_pollute_result() {
        let mut overrides = HashMap::new();
        overrides.insert("com.other.app".to_string(), "Email".to_string());
        // com.unknown.app matches neither override nor default → Other.
        assert_eq!(categorize("com.unknown.app", &overrides), AppCategory::Other);
    }

    // ── Tone prompt selection ─────────────────────────────────────────────────

    #[test]
    fn tone_prompt_other_returns_none() {
        assert_eq!(
            tone_prompt(AppCategory::Other),
            None,
            "Other category must return None (no tone section appended)"
        );
    }

    #[test]
    fn tone_prompt_email_contains_header() {
        let t = tone_prompt(AppCategory::Email).expect("Email must have a tone prompt");
        assert!(
            t.contains("Tone for this app:"),
            "tone prompt must contain the 'Tone for this app:' header"
        );
    }

    #[test]
    fn tone_prompt_workchat_is_concise_flavoured() {
        let t = tone_prompt(AppCategory::WorkChat).expect("WorkChat must have a tone prompt");
        assert!(t.contains("Tone for this app:"));
        // Brief: "concise, sentence case, light punctuation, no salutations"
        assert!(
            t.to_lowercase().contains("concis"),
            "WorkChat tone must mention 'concise': {t}"
        );
    }

    #[test]
    fn tone_prompt_personal_chat_is_casual_flavoured() {
        let t = tone_prompt(AppCategory::PersonalChat).expect("PersonalChat must have a tone prompt");
        assert!(t.contains("Tone for this app:"));
        // Brief: "casual, contractions ok, minimal punctuation"
        assert!(
            t.to_lowercase().contains("casual"),
            "PersonalChat tone must mention 'casual': {t}"
        );
    }

    #[test]
    fn tone_prompt_code_is_verbatim_flavoured() {
        let t = tone_prompt(AppCategory::Code).expect("Code must have a tone prompt");
        assert!(t.contains("Tone for this app:"));
        // Brief: "verbatim-leaning: no reformatting of identifiers, no smart quotes"
        assert!(
            t.to_lowercase().contains("verbatim")
                || t.to_lowercase().contains("identif"),
            "Code tone must mention verbatim/identifiers: {t}"
        );
    }

    // ── All non-Other categories produce a Some tone ──────────────────────────

    #[test]
    fn all_non_other_categories_have_tone_prompts() {
        for cat in [
            AppCategory::Email,
            AppCategory::WorkChat,
            AppCategory::PersonalChat,
            AppCategory::Code,
        ] {
            assert!(
                tone_prompt(cat).is_some(),
                "{:?} must have a tone prompt",
                cat
            );
        }
    }

    // ── Live macOS test (gated with #[ignore]) ────────────────────────────────

    /// Run with: `cargo test -- --ignored`
    ///
    /// Requires a GUI session (the calling process will be the terminal / IDE).
    /// Asserts `frontmost_app()` returns Some with a non-empty bundle_id.
    #[cfg(target_os = "macos")]
    #[test]
    #[ignore]
    fn live_frontmost_app_returns_some_with_nonempty_bundle_id() {
        let info = frontmost_app();
        assert!(
            info.is_some(),
            "frontmost_app() must return Some when run in a GUI session"
        );
        let info = info.unwrap();
        assert!(
            !info.bundle_id.is_empty(),
            "bundle_id must not be empty; got: {:?}",
            info.bundle_id
        );
        println!(
            "[live_frontmost_app] bundle_id={:?}  name={:?}",
            info.bundle_id, info.name
        );
    }
}
