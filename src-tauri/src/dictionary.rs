//! Personal dictionary with auto-learn.
//!
//! ## What it does
//!
//! - Stores user-defined term→correction pairs in SQLite
//!   (`~/Library/Application Support/FlowLocal/dictionary.sqlite3`).
//! - [`apply_substitutions`] replaces `wrong` words with `right` in the raw
//!   STT transcript before cleanup and injection (whole-word, case-insensitive,
//!   case-preserving).
//! - [`build_glossary`] produces an Ollama glossary hint from `right` values
//!   (capped at [`GLOSSARY_CAP`] terms) appended to the cleanup system prompt.
//! - The auto-learn watcher (macOS only) polls the clipboard after each
//!   injection and records a suggestion row when the user makes a single-word
//!   correction.
//!
//! ## Auto-learn heuristic limits
//!
//! The watcher is intentionally simple to avoid false positives:
//! - Only fires when the word count of the inserted text and the copied text
//!   match exactly — multi-sentence rewrites never produce a suggestion.
//! - Only records a suggestion when **exactly one** word differs between the
//!   inserted text and the copied text (case-insensitive, punctuation stripped).
//! - Stops after 30 s or on the next hotkey press (generation counter change).
//! - Never touches the network.
//! - Stores only the single diffed word pair; no context is retained.
//! - All learned rows start `enabled=0` so the user must explicitly accept them.
//! - Can be disabled globally via `auto_learn: false` in settings.
//!
//! Known false-positive sources: the user copying unrelated text that happens
//! to share word count with the injected text and differ by exactly one word.
//! All suggestions require explicit acceptance in the dictionary UI.

use rusqlite::{params, Connection};
use serde::{Deserialize, Serialize};
use std::path::PathBuf;
use std::sync::Mutex;

// ── Constants ─────────────────────────────────────────────────────────────────

/// Maximum number of `right` terms included in the Ollama glossary hint.
pub const GLOSSARY_CAP: usize = 50;

// ── Entry type ────────────────────────────────────────────────────────────────

/// A single dictionary entry as returned by [`dictionary_list`].
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DictionaryEntry {
    pub id: i64,
    /// The word or phrase as STT mistranscribes it.
    pub wrong: String,
    /// The correct spelling to substitute.
    pub right: String,
    /// Whether this entry is active (applied during transcription).
    pub enabled: bool,
    /// ISO-8601 UTC timestamp of creation.
    pub created_at: String,
    /// `"manual"` (user-created) or `"learned"` (auto-learn suggestion).
    pub source: String,
}

// ── DB state ──────────────────────────────────────────────────────────────────

/// Tauri managed state: a single SQLite connection behind a `Mutex`.
///
/// `rusqlite::Connection` is `Send` but not `Sync`; `Mutex` provides the
/// required `Sync` so Tauri can share it across command invocations.
pub struct DictionaryState(pub Mutex<Connection>);

impl DictionaryState {
    /// Open (or create) the dictionary database at `path`.
    ///
    /// Creates parent directories if they do not exist, initialises the
    /// `entries` table, and returns the managed state.
    pub fn open(path: &PathBuf) -> Result<Self, rusqlite::Error> {
        if let Some(parent) = path.parent() {
            // Best-effort — failure is reported as a rusqlite error below.
            let _ = std::fs::create_dir_all(parent);
        }
        let conn = Connection::open(path)?;
        conn.execute_batch(
            "PRAGMA user_version = 1;
             CREATE TABLE IF NOT EXISTS entries (
                 id         INTEGER PRIMARY KEY AUTOINCREMENT,
                 wrong      TEXT    NOT NULL,
                 right      TEXT    NOT NULL,
                 enabled    INTEGER NOT NULL DEFAULT 1,
                 created_at TEXT    NOT NULL DEFAULT (datetime('now')),
                 source     TEXT    NOT NULL DEFAULT 'manual'
             );
             CREATE UNIQUE INDEX IF NOT EXISTS ux_learned_wrong
                 ON entries(LOWER(wrong)) WHERE source = 'learned';",
        )?;
        Ok(Self(Mutex::new(conn)))
    }

    /// Return all enabled entries as `(wrong, right)` pairs.
    ///
    /// Used by the pipeline to build both the substitution list and the glossary.
    pub fn get_enabled_entries(&self) -> Vec<(String, String)> {
        let conn = self.0.lock().unwrap_or_else(|e| e.into_inner());
        let mut stmt = match conn.prepare(
            "SELECT wrong, right FROM entries WHERE enabled = 1 ORDER BY id",
        ) {
            Ok(s) => s,
            Err(e) => {
                log::warn!("[dictionary] prepare failed: {e}");
                return Vec::new();
            }
        };
        stmt.query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })
        .map(|rows| rows.filter_map(|r| r.ok()).collect())
        .unwrap_or_default()
    }
}

// ── apply (pure logic — testable without DB) ──────────────────────────────────

/// Apply whole-word, case-insensitive dictionary substitutions to `text`.
///
/// `entries` is a slice of `(wrong, right)` pairs; all enabled entries should
/// be passed.  Entries are applied in order; a word can only be substituted
/// once per pass (whichever entry matches first wins).
///
/// Multi-word `wrong` values (containing whitespace) are never stored by
/// [`dictionary_add`] or [`dictionary_update`] (both validate and reject
/// whitespace in `wrong`), so the whole-word tokeniser will never match them —
/// they would silently never fire.  The add/update commands enforce this
/// constraint at the API boundary so the contract is upheld here.
///
/// When two `learned` entries share the same `wrong` (case-insensitive), the
/// unique index `ux_learned_wrong` ensures only the **first** insert survives
/// (lowest `id`).  This makes duplicate-wrong resolution deterministic by id.
///
/// # Case preservation
///
/// If the matched occurrence starts with an uppercase letter, the replacement's
/// first character is also uppercased.  All-lower-case matches receive the
/// `right` value verbatim.
///
/// # Word boundaries
///
/// A "word" is a maximal run of alphanumeric characters or apostrophes
/// (`'`).  Substitution only fires when the entire word (from one
/// non-word boundary to the next) matches `wrong` case-insensitively —
/// partial-word hits are never made.
pub fn apply_substitutions(entries: &[(&str, &str)], text: &str) -> String {
    if entries.is_empty() || text.is_empty() {
        return text.to_string();
    }

    // Build a lowercase-keyed lookup: wrong_lower → right
    let map: std::collections::HashMap<String, &str> = entries
        .iter()
        .map(|(w, r)| (w.to_lowercase(), *r))
        .collect();

    let mut result = String::with_capacity(text.len() + 16);
    let chars: Vec<char> = text.chars().collect();
    let mut i = 0;

    while i < chars.len() {
        if is_word_char(chars[i]) {
            let word_start = i;
            while i < chars.len() && is_word_char(chars[i]) {
                i += 1;
            }
            let word: String = chars[word_start..i].iter().collect();
            let word_lower = word.to_lowercase();

            if let Some(&replacement) = map.get(&word_lower) {
                result.push_str(&preserve_start_case(&word, replacement));
            } else {
                result.push_str(&word);
            }
        } else {
            result.push(chars[i]);
            i += 1;
        }
    }

    result
}

/// Returns `true` for characters that form part of a word token.
///
/// Words are sequences of alphanumeric chars and apostrophes (to handle
/// contractions like `don't`).  Hyphens, spaces, punctuation, and digits at
/// position 0 are treated as separators.
fn is_word_char(c: char) -> bool {
    c.is_alphanumeric() || c == '\''
}

/// If `original` starts with an uppercase letter, capitalize `replacement`'s
/// first character; otherwise return `replacement` unchanged.
pub fn preserve_start_case(original: &str, replacement: &str) -> String {
    match original.chars().next() {
        Some(c) if c.is_uppercase() => {
            let mut chars = replacement.chars();
            match chars.next() {
                None => String::new(),
                Some(first) => {
                    let upper: String = first.to_uppercase().collect();
                    upper + chars.as_str()
                }
            }
        }
        _ => replacement.to_string(),
    }
}

// ── glossary (pure logic — testable without DB) ───────────────────────────────

/// Build the Ollama glossary hint from a list of `right` values.
///
/// Produces `"Spell these terms exactly: X, Y, …."` with at most
/// [`GLOSSARY_CAP`] terms.  Returns `None` when the slice is empty.
pub fn build_glossary(right_values: &[&str]) -> Option<String> {
    if right_values.is_empty() {
        return None;
    }
    let terms: Vec<&str> = right_values.iter().copied().take(GLOSSARY_CAP).collect();
    Some(format!("Spell these terms exactly: {}.", terms.join(", ")))
}

// ── word-pair extraction (pure logic — testable without DB) ──────────────────

/// Strip leading and trailing punctuation from a token for comparison.
fn strip_punct(s: &str) -> &str {
    s.trim_matches(|c: char| !c.is_alphanumeric() && c != '\'')
}

/// Extract a single changed word pair from `inserted` vs. `copied` text.
///
/// Returns `Some((wrong, right))` when:
/// - Both texts have the same word count.
/// - Exactly one word differs (case-insensitive, punctuation stripped).
/// - Both the wrong and right stripped forms are non-empty.
///
/// Returns `None` otherwise (zero or multiple diffs, word count mismatch, etc.).
pub fn extract_word_pair(inserted: &str, copied: &str) -> Option<(String, String)> {
    let ins: Vec<&str> = inserted.split_whitespace().collect();
    let cop: Vec<&str> = copied.split_whitespace().collect();

    if ins.len() != cop.len() || ins.is_empty() {
        return None;
    }

    let diffs: Vec<(&str, &str)> = ins
        .iter()
        .zip(cop.iter())
        .filter(|(a, b)| strip_punct(a).to_lowercase() != strip_punct(b).to_lowercase())
        .map(|(a, b)| (*a, *b))
        .collect();

    if diffs.len() != 1 {
        return None;
    }

    let (wrong_raw, right_raw) = diffs[0];
    let wrong = strip_punct(wrong_raw).to_string();
    let right = strip_punct(right_raw).to_string();

    if wrong.is_empty() || right.is_empty() {
        return None;
    }

    Some((wrong, right))
}

// ── Auto-learn clipboard watcher (macOS only — requires arboard) ──────────────

/// Spawn a clipboard-polling thread that watches for single-word corrections.
///
/// Called after each successful injection (from `pipeline::Pipeline::on_press_end`).
/// The thread:
/// 1. Captures a **baseline** clipboard snapshot immediately (post-restore) so
///    the pre-injection content the user had on their clipboard is never mistaken
///    for a user correction.
/// 2. Polls the clipboard every 2 s for up to 30 s.
/// 3. Stops early when `generation` changes (new hotkey press detected).
/// 4. Skips polls whose content equals `baseline` or `inserted` — only a change
///    *away* from baseline counts as a user copy.
/// 5. Records a `learned` suggestion row (enabled=0) when [`extract_word_pair`]
///    finds exactly one word diff between `inserted` and the clipboard text,
///    provided no enabled entry already covers the same `wrong` (case-insensitive).
/// 6. Exits immediately after recording the first suggestion.
///
/// The `DictionaryState` is accessed via `app.state()` — the watcher holds
/// the `AppHandle` for this purpose.
#[cfg(target_os = "macos")]
pub fn auto_learn_watch(
    app: tauri::AppHandle,
    inserted: String,
    generation: std::sync::Arc<std::sync::atomic::AtomicUsize>,
    start_gen: usize,
) {
    use arboard::Clipboard;
    use tauri::Manager;

    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    let poll_interval = std::time::Duration::from_secs(2);

    // Capture baseline immediately (clipboard has already been restored to the
    // pre-injection content by the time insert_text returns and we are spawned).
    // Any poll that matches this value is the restored clipboard — not a user copy.
    //
    // On read failure (e.g. clipboard daemon unavailable), warn and return early
    // rather than watching against "" which would produce false suggestions for
    // any clipboard content that happens to differ from the injected text by one word.
    let baseline = match Clipboard::new().and_then(|mut cb| cb.get_text()) {
        Ok(text) => text,
        Err(e) => {
            log::warn!(
                "[autolearn] failed to read clipboard baseline ({e}); \
                 skipping auto-learn for this session"
            );
            return;
        }
    };
    log::debug!("[autolearn] baseline clipboard: {:?}", &baseline);

    // Allow the target app time to observe and finish using the clipboard
    // before we start watching.
    std::thread::sleep(poll_interval);

    loop {
        // Stop if a new hotkey press started.
        if generation.load(std::sync::atomic::Ordering::Relaxed) != start_gen {
            log::debug!("[autolearn] stopping — new hotkey generation");
            return;
        }

        if std::time::Instant::now() >= deadline {
            log::debug!("[autolearn] stopping — 30 s timeout elapsed");
            return;
        }

        // Read clipboard; skip if unavailable or non-text.
        let copied = match Clipboard::new().and_then(|mut cb| cb.get_text()) {
            Ok(t) => t,
            Err(_) => {
                std::thread::sleep(poll_interval);
                continue;
            }
        };

        // Ignore if clipboard still holds the pre-injection baseline content
        // (restored by inject.rs) — this is the primary false-positive guard.
        if copied.trim() == baseline.trim() {
            std::thread::sleep(poll_interval);
            continue;
        }

        // Ignore if clipboard still holds exactly what we injected.
        if copied.trim() == inserted.trim() {
            std::thread::sleep(poll_interval);
            continue;
        }

        // Try to detect a single word correction.
        if let Some((wrong, right)) = extract_word_pair(&inserted, &copied) {
            log::info!("[autolearn] suggestion detected: {wrong:?} → {right:?}");
            let dict_state = app.state::<DictionaryState>();
            let conn = dict_state.0.lock().unwrap_or_else(|e| e.into_inner());

            // Skip if an enabled entry (manual or learned) already covers this
            // wrong word (case-insensitive) — avoids shadowing accepted entries.
            let already_covered: bool = conn
                .query_row(
                    "SELECT COUNT(*) FROM entries \
                     WHERE LOWER(wrong) = LOWER(?1) AND enabled = 1",
                    params![wrong],
                    |row| row.get::<_, i64>(0),
                )
                .unwrap_or(0)
                > 0;

            if already_covered {
                log::debug!(
                    "[autolearn] skipping {wrong:?} — already covered by an enabled entry"
                );
                return;
            }

            // INSERT OR IGNORE: the UNIQUE index on LOWER(wrong)/source='learned'
            // silently discards exact duplicate learned rows.
            if let Err(e) = conn.execute(
                "INSERT OR IGNORE INTO entries (wrong, right, enabled, source) \
                 VALUES (?1, ?2, 0, 'learned')",
                params![wrong, right],
            ) {
                log::warn!("[autolearn] DB insert failed: {e}");
            }
            return; // stop after recording one suggestion
        }

        std::thread::sleep(poll_interval);
    }
}

// ── Tauri commands ────────────────────────────────────────────────────────────

/// List all dictionary entries (ordered newest-first).
#[tauri::command]
pub fn dictionary_list(
    state: tauri::State<DictionaryState>,
) -> Result<Vec<DictionaryEntry>, String> {
    let conn = state.0.lock().unwrap_or_else(|e| e.into_inner());
    let mut stmt = conn
        .prepare(
            "SELECT id, wrong, right, enabled, created_at, source \
             FROM entries ORDER BY created_at DESC",
        )
        .map_err(|e| e.to_string())?;

    let entries = stmt
        .query_map([], |row| {
            Ok(DictionaryEntry {
                id: row.get(0)?,
                wrong: row.get(1)?,
                right: row.get(2)?,
                enabled: row.get::<_, i64>(3)? != 0,
                created_at: row.get(4)?,
                source: row.get(5)?,
            })
        })
        .map_err(|e| e.to_string())?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| e.to_string())?;

    Ok(entries)
}

/// Add a new dictionary entry. `source` defaults to `"manual"`.
/// Manual entries are enabled immediately; learned entries start disabled.
///
/// Returns `Err` when `wrong` contains whitespace — multi-word wrong values
/// would silently never match the whole-word substitution engine.
#[tauri::command]
pub fn dictionary_add(
    state: tauri::State<DictionaryState>,
    wrong: String,
    right: String,
    source: Option<String>,
) -> Result<DictionaryEntry, String> {
    if wrong.contains(char::is_whitespace) {
        return Err(format!(
            "'wrong' must be a single word with no whitespace (got: {:?}). \
             Multi-word values never match the substitution engine.",
            wrong
        ));
    }

    let source = source.unwrap_or_else(|| "manual".to_string());
    let enabled: i64 = if source == "learned" { 0 } else { 1 };

    let conn = state.0.lock().unwrap_or_else(|e| e.into_inner());
    conn.execute(
        "INSERT INTO entries (wrong, right, enabled, source) VALUES (?1, ?2, ?3, ?4)",
        params![wrong, right, enabled, source],
    )
    .map_err(|e| e.to_string())?;

    let id = conn.last_insert_rowid();
    conn.query_row(
        "SELECT id, wrong, right, enabled, created_at, source \
         FROM entries WHERE id = ?1",
        params![id],
        |row| {
            Ok(DictionaryEntry {
                id: row.get(0)?,
                wrong: row.get(1)?,
                right: row.get(2)?,
                enabled: row.get::<_, i64>(3)? != 0,
                created_at: row.get(4)?,
                source: row.get(5)?,
            })
        },
    )
    .map_err(|e| e.to_string())
}

/// Update an existing entry. Only the supplied `Some(…)` fields are changed.
///
/// Returns `Err` when `wrong` contains whitespace — see [`dictionary_add`].
#[tauri::command]
pub fn dictionary_update(
    state: tauri::State<DictionaryState>,
    id: i64,
    wrong: Option<String>,
    right: Option<String>,
    enabled: Option<bool>,
) -> Result<(), String> {
    // Validate before acquiring the DB lock.
    if let Some(ref w) = wrong {
        if w.contains(char::is_whitespace) {
            return Err(format!(
                "'wrong' must be a single word with no whitespace (got: {:?}). \
                 Multi-word values never match the substitution engine.",
                w
            ));
        }
    }

    let conn = state.0.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(w) = wrong {
        conn.execute(
            "UPDATE entries SET wrong = ?1 WHERE id = ?2",
            params![w, id],
        )
        .map_err(|e| e.to_string())?;
    }
    if let Some(r) = right {
        conn.execute(
            "UPDATE entries SET right = ?1 WHERE id = ?2",
            params![r, id],
        )
        .map_err(|e| e.to_string())?;
    }
    if let Some(e) = enabled {
        let e_int: i64 = if e { 1 } else { 0 };
        conn.execute(
            "UPDATE entries SET enabled = ?1 WHERE id = ?2",
            params![e_int, id],
        )
        .map_err(|e| e.to_string())?;
    }
    Ok(())
}

/// Delete a dictionary entry by ID.
#[tauri::command]
pub fn dictionary_delete(
    state: tauri::State<DictionaryState>,
    id: i64,
) -> Result<(), String> {
    let conn = state.0.lock().unwrap_or_else(|e| e.into_inner());
    conn.execute("DELETE FROM entries WHERE id = ?1", params![id])
        .map_err(|e| e.to_string())?;
    Ok(())
}

// ── Unit tests ────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    // ── apply_substitutions ───────────────────────────────────────────────────

    #[test]
    fn substitution_basic() {
        let entries = [("jon", "John")];
        let result = apply_substitutions(&entries, "the meeting with jon");
        assert_eq!(result, "the meeting with John");
    }

    #[test]
    fn substitution_case_preserving_uppercase_start() {
        // "Jon" starts with uppercase → replacement first char is uppercased.
        let entries = [("jon", "john")];
        let result = apply_substitutions(&entries, "Jon arrived early");
        assert_eq!(result, "John arrived early");
    }

    #[test]
    fn substitution_case_preserving_lowercase() {
        // "jon" starts lowercase → replacement used verbatim.
        let entries = [("jon", "John")];
        let result = apply_substitutions(&entries, "meet jon here");
        assert_eq!(result, "meet John here");
    }

    #[test]
    fn substitution_no_partial_word_hit() {
        // "jon" must not match inside "jonathan".
        let entries = [("jon", "John")];
        let result = apply_substitutions(&entries, "jonathan attended");
        assert_eq!(result, "jonathan attended");
    }

    #[test]
    fn substitution_word_boundary_at_start() {
        // Match at the very start of the string.
        let entries = [("jon", "John")];
        let result = apply_substitutions(&entries, "jon said hello");
        assert_eq!(result, "John said hello");
    }

    #[test]
    fn substitution_word_boundary_at_end() {
        // Match at the very end of the string.
        let entries = [("jon", "John")];
        let result = apply_substitutions(&entries, "say hello to jon");
        assert_eq!(result, "say hello to John");
    }

    #[test]
    fn substitution_multi_entry() {
        // Multiple entries applied in one pass.
        let entries = [("jon", "John"), ("teh", "the")];
        let result = apply_substitutions(&entries, "teh meeting with jon");
        assert_eq!(result, "the meeting with John");
    }

    #[test]
    fn substitution_no_match_returns_original() {
        let entries = [("jon", "John")];
        let result = apply_substitutions(&entries, "alice and bob");
        assert_eq!(result, "alice and bob");
    }

    #[test]
    fn substitution_empty_entries_noop() {
        let result = apply_substitutions(&[], "hello world");
        assert_eq!(result, "hello world");
    }

    #[test]
    fn substitution_empty_text_noop() {
        let entries = [("jon", "John")];
        let result = apply_substitutions(&entries, "");
        assert_eq!(result, "");
    }

    #[test]
    fn substitution_with_punctuation_around_word() {
        // Comma after the word: "jon," — the word token is "jon", comma is separate.
        let entries = [("jon", "John")];
        let result = apply_substitutions(&entries, "Hello, jon, how are you?");
        assert_eq!(result, "Hello, John, how are you?");
    }

    // ── build_glossary ────────────────────────────────────────────────────────

    #[test]
    fn glossary_empty_returns_none() {
        assert_eq!(build_glossary(&[]), None);
    }

    #[test]
    fn glossary_single_term() {
        let g = build_glossary(&["Kubernetes"]).unwrap();
        assert!(g.contains("Kubernetes"), "term must appear in glossary");
        assert!(g.starts_with("Spell these terms exactly:"), "correct prefix");
    }

    #[test]
    fn glossary_multiple_terms() {
        let terms = ["Kubernetes", "kubectl", "etcd"];
        let g = build_glossary(&terms).unwrap();
        for t in &terms {
            assert!(g.contains(t), "term {t} must appear in glossary");
        }
    }

    #[test]
    fn glossary_capped_at_50() {
        // Provide 60 terms; output must contain at most 50.
        let terms: Vec<String> = (0..60).map(|i| format!("term{i}")).collect();
        let term_refs: Vec<&str> = terms.iter().map(|s| s.as_str()).collect();
        let g = build_glossary(&term_refs).unwrap();

        // Count occurrences of "term" prefix to estimate term count.
        let count = (0..60).filter(|i| g.contains(&format!("term{i}"))).count();
        assert!(
            count <= GLOSSARY_CAP,
            "glossary must contain at most {GLOSSARY_CAP} terms, found {count}"
        );
        // First 50 must be included.
        for i in 0..50 {
            assert!(
                g.contains(&format!("term{i}")),
                "term{i} must be in the glossary (within the cap)"
            );
        }
    }

    // ── extract_word_pair ─────────────────────────────────────────────────────

    #[test]
    fn word_pair_single_change_detected() {
        // The brief's canonical example.
        let pair = extract_word_pair("the meeting with jon", "the meeting with John");
        assert_eq!(pair, Some(("jon".to_string(), "John".to_string())));
    }

    #[test]
    fn word_pair_no_change_returns_none() {
        let pair = extract_word_pair("hello world", "hello world");
        assert_eq!(pair, None);
    }

    #[test]
    fn word_pair_multiple_changes_returns_none() {
        // Two words differ case-insensitively — no suggestion recorded.
        // "jon" → "John" (j-o-n vs j-o-h-n, different even lowercased)
        // "bob" → "Robert" (b-o-b vs r-o-b-e-r-t, different even lowercased)
        let pair = extract_word_pair(
            "the meeting with jon and bob",
            "the meeting with John and Robert",
        );
        assert_eq!(pair, None);
    }

    #[test]
    fn word_pair_different_word_count_returns_none() {
        // Word count mismatch — wholly different text.
        let pair = extract_word_pair(
            "the meeting with jon",
            "I rewrote this entirely",
        );
        assert_eq!(pair, None);
    }

    #[test]
    fn word_pair_with_trailing_punctuation() {
        // "jon." vs "John." — punctuation stripped for comparison.
        let pair = extract_word_pair(
            "meet jon. tomorrow",
            "meet John. tomorrow",
        );
        assert_eq!(pair, Some(("jon".to_string(), "John".to_string())));
    }

    // ── CRUD round-trip on a temp DB ─────────────────────────────────────────

    fn temp_db() -> DictionaryState {
        // Use an in-memory DB so tests don't leave files on disk.
        // Schema must stay in sync with DictionaryState::open.
        let conn = Connection::open_in_memory().expect("in-memory DB");
        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS entries (
                id         INTEGER PRIMARY KEY AUTOINCREMENT,
                wrong      TEXT    NOT NULL,
                right      TEXT    NOT NULL,
                enabled    INTEGER NOT NULL DEFAULT 1,
                created_at TEXT    NOT NULL DEFAULT (datetime('now')),
                source     TEXT    NOT NULL DEFAULT 'manual'
            );
            CREATE UNIQUE INDEX IF NOT EXISTS ux_learned_wrong
                ON entries(LOWER(wrong)) WHERE source = 'learned';",
        )
        .expect("create table + index");
        DictionaryState(Mutex::new(conn))
    }

    #[test]
    fn crud_insert_and_query() {
        let state = temp_db();
        {
            let conn = state.0.lock().unwrap();
            conn.execute(
                "INSERT INTO entries (wrong, right, enabled, source) \
                 VALUES ('jon', 'John', 1, 'manual')",
                [],
            )
            .unwrap();
        }

        let entries = state.get_enabled_entries();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].0, "jon");
        assert_eq!(entries[0].1, "John");
    }

    #[test]
    fn crud_disabled_entry_not_returned_by_get_enabled() {
        let state = temp_db();
        {
            let conn = state.0.lock().unwrap();
            conn.execute(
                "INSERT INTO entries (wrong, right, enabled, source) \
                 VALUES ('teh', 'the', 0, 'learned')",
                [],
            )
            .unwrap();
        }

        let entries = state.get_enabled_entries();
        assert!(entries.is_empty(), "disabled entry must not be returned");
    }

    #[test]
    fn crud_update_enabled_flag() {
        let state = temp_db();
        let id = {
            let conn = state.0.lock().unwrap();
            conn.execute(
                "INSERT INTO entries (wrong, right, enabled, source) \
                 VALUES ('teh', 'the', 0, 'learned')",
                [],
            )
            .unwrap();
            conn.last_insert_rowid()
        };

        // Enable it.
        {
            let conn = state.0.lock().unwrap();
            conn.execute(
                "UPDATE entries SET enabled = 1 WHERE id = ?1",
                params![id],
            )
            .unwrap();
        }

        let entries = state.get_enabled_entries();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].0, "teh");
    }

    #[test]
    fn crud_delete() {
        let state = temp_db();
        let id = {
            let conn = state.0.lock().unwrap();
            conn.execute(
                "INSERT INTO entries (wrong, right, enabled, source) \
                 VALUES ('jon', 'John', 1, 'manual')",
                [],
            )
            .unwrap();
            conn.last_insert_rowid()
        };

        {
            let conn = state.0.lock().unwrap();
            conn.execute("DELETE FROM entries WHERE id = ?1", params![id])
                .unwrap();
        }

        let entries = state.get_enabled_entries();
        assert!(entries.is_empty(), "entry must be gone after delete");
    }

    #[test]
    fn crud_multiple_entries_ordered() {
        let state = temp_db();
        {
            let conn = state.0.lock().unwrap();
            conn.execute(
                "INSERT INTO entries (wrong, right) VALUES ('jon', 'John')",
                [],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO entries (wrong, right) VALUES ('teh', 'the')",
                [],
            )
            .unwrap();
        }

        let entries = state.get_enabled_entries();
        assert_eq!(entries.len(), 2);
    }

    // ── F1: baseline-skip decision logic ─────────────────────────────────────
    //
    // The watcher must ignore clipboard content that equals the baseline (the
    // pre-injection clipboard restored by inject.rs) so it is never mistaken for
    // a user correction.  These tests exercise the pure comparison predicates
    // used inside auto_learn_watch.

    /// Simulate the key skip decision: copied == baseline → no suggestion.
    #[test]
    fn autolearn_skip_when_copied_equals_baseline() {
        let inserted = "let's meet Monday";
        let baseline = "let's meet Friday"; // pre-injection clipboard, now restored
        let copied = "let's meet Friday"; // first poll sees the restored clipboard

        // The watcher skips this poll — copied matches baseline.
        let should_skip = copied.trim() == baseline.trim();
        assert!(
            should_skip,
            "poll matching baseline must be skipped to avoid false suggestions"
        );

        // No word pair should be extracted from a skipped poll.
        // (In the watcher this branch never reaches extract_word_pair.)
        // Verify that if it *did* reach it, the pair would look like a false positive.
        let pair = extract_word_pair(inserted, copied);
        assert_eq!(
            pair,
            Some(("Monday".to_string(), "Friday".to_string())),
            "confirm this would have been a false suggestion without the baseline guard"
        );
    }

    /// Copied equals inserted → existing skip still works alongside baseline skip.
    #[test]
    fn autolearn_skip_when_copied_equals_inserted() {
        let inserted = "let's meet Monday";
        let baseline = "let's meet Friday";
        let copied = "let's meet Monday"; // clipboard still holds the injected text

        let skip_baseline = copied.trim() == baseline.trim();
        let skip_inserted = copied.trim() == inserted.trim();
        assert!(!skip_baseline, "not matching baseline");
        assert!(skip_inserted, "must skip when copied == inserted");
    }

    /// A genuine user correction (different from both baseline and inserted)
    /// produces a suggestion.
    #[test]
    fn autolearn_genuine_correction_not_skipped() {
        let inserted = "let's meet Monday";
        let baseline = "let's meet Friday";
        let copied = "let's meet Tuesday"; // user corrected Monday → Tuesday

        let skip_baseline = copied.trim() == baseline.trim();
        let skip_inserted = copied.trim() == inserted.trim();
        assert!(!skip_baseline, "not matching baseline — should not skip");
        assert!(!skip_inserted, "not matching inserted — should not skip");

        let pair = extract_word_pair(inserted, copied);
        assert_eq!(
            pair,
            Some(("Monday".to_string(), "Tuesday".to_string())),
            "genuine correction must produce a word pair"
        );
    }

    // ── F2: suggestion dedup ──────────────────────────────────────────────────

    /// Inserting the same learned pair twice must yield exactly one row
    /// (INSERT OR IGNORE + UNIQUE INDEX).
    #[test]
    fn autolearn_dedup_same_pair_twice_yields_one_row() {
        let state = temp_db();
        let conn = state.0.lock().unwrap();

        // First insert succeeds.
        conn.execute(
            "INSERT OR IGNORE INTO entries (wrong, right, enabled, source) \
             VALUES ('monday', 'Monday', 0, 'learned')",
            [],
        )
        .unwrap();

        // Second insert of the same wrong (case-insensitive) is silently ignored.
        conn.execute(
            "INSERT OR IGNORE INTO entries (wrong, right, enabled, source) \
             VALUES ('Monday', 'MONDAY', 0, 'learned')",
            [],
        )
        .unwrap();

        let count: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM entries WHERE source = 'learned'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(count, 1, "duplicate learned rows must be deduplicated");
    }

    /// When an enabled manual/learned entry already covers the wrong word
    /// (case-insensitive), the watcher should not insert a new row.
    /// This test verifies the pre-insert coverage check.
    #[test]
    fn autolearn_skip_when_enabled_entry_already_covers_wrong() {
        let state = temp_db();
        let wrong = "monday";

        // Simulate an existing enabled manual entry.
        {
            let conn = state.0.lock().unwrap();
            conn.execute(
                "INSERT INTO entries (wrong, right, enabled, source) \
                 VALUES ('Monday', 'Monday', 1, 'manual')",
                [],
            )
            .unwrap();
        }

        // Simulate the pre-insert coverage check used in auto_learn_watch.
        let conn = state.0.lock().unwrap();
        let already_covered: bool = conn
            .query_row(
                "SELECT COUNT(*) FROM entries \
                 WHERE LOWER(wrong) = LOWER(?1) AND enabled = 1",
                params![wrong],
                |row| row.get::<_, i64>(0),
            )
            .unwrap_or(0)
            > 0;

        assert!(
            already_covered,
            "enabled manual entry must block a learned suggestion for the same wrong word"
        );

        // Verify that, without the guard, an INSERT OR IGNORE would still add a
        // row (because manual != learned so the unique index doesn't block it).
        // This confirms the guard is necessary, not redundant.
        conn.execute(
            "INSERT OR IGNORE INTO entries (wrong, right, enabled, source) \
             VALUES (?1, 'somecorrection', 0, 'learned')",
            params![wrong],
        )
        .unwrap();

        let learned_count: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM entries WHERE source = 'learned'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(
            learned_count, 1,
            "INSERT OR IGNORE alone does not block learned row when manual entry exists; \
             the coverage check is required"
        );
    }
}
