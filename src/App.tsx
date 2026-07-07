import { useState, useEffect, useCallback } from "react";
import { invoke } from "@tauri-apps/api/core";
import { listen } from "@tauri-apps/api/event";

// Mirror of the Rust Settings struct.
interface Settings {
  hotkey: string;
  stt_model_path: string;
  cleanup_enabled: boolean;
  ollama_model: string;
  ollama_url: string;
  /** Custom system prompt for the Ollama cleanup pass; null/undefined = use built-in default. */
  cleanup_prompt?: string | null;
  /** Enable clipboard-watching auto-learn for single-word corrections. */
  auto_learn: boolean;
  /** Selected input device name; null/undefined = system default. */
  input_device?: string | null;
  // Unknown extra fields are preserved transparently by the Rust backend.
  [key: string]: unknown;
}

interface InputDeviceInfo {
  name: string;
  is_default: boolean;
}

interface DictionaryEntry {
  id: number;
  wrong: string;
  right: string;
  enabled: boolean;
  created_at: string;
  source: "manual" | "learned";
}

// Subset of TranscriptEvent we care about for displaying app context.
interface TranscriptEvent {
  bundle_id?: string;
  category: string;
  [key: string]: unknown;
}

const DEFAULT_SETTINGS: Settings = {
  hotkey: "right_cmd",
  stt_model_path: "",
  cleanup_enabled: true,
  ollama_model: "gemma3:4b",
  ollama_url: "http://localhost:11434",
  auto_learn: true,
  input_device: null,
};

type SaveStatus = "idle" | "saving" | "saved" | "error";
type TestStatus = "idle" | "testing" | "ok" | "error";
type Tab = "general" | "dictionary";

export default function App() {
  const [activeTab, setActiveTab] = useState<Tab>("general");

  // ── General settings ───────────────────────────────────────────────────────
  const [settings, setSettings] = useState<Settings>(DEFAULT_SETTINGS);
  const [inputDevices, setInputDevices] = useState<InputDeviceInfo[]>([]);
  const [status, setStatus] = useState<SaveStatus>("idle");
  const [errorMsg, setErrorMsg] = useState("");
  const [testStatus, setTestStatus] = useState<TestStatus>("idle");
  const [testMsg, setTestMsg] = useState("");
  const [detectedContext, setDetectedContext] = useState<{ bundle_id?: string; category: string } | null>(null);

  // ── Dictionary ─────────────────────────────────────────────────────────────
  const [entries, setEntries] = useState<DictionaryEntry[]>([]);
  const [newWrong, setNewWrong] = useState("");
  const [newRight, setNewRight] = useState("");
  const [addError, setAddError] = useState("");
  const [editingId, setEditingId] = useState<number | null>(null);
  const [editWrong, setEditWrong] = useState("");
  const [editRight, setEditRight] = useState("");
  const [editError, setEditError] = useState("");

  // Load settings on mount.
  useEffect(() => {
    invoke<Settings>("get_settings")
      .then((s) => setSettings(s))
      .catch((e) => console.error("Failed to load settings:", e));
    invoke<InputDeviceInfo[]>("list_input_devices")
      .then(setInputDevices)
      .catch((e) => console.error("Failed to load input devices:", e));
  }, []);

  // Listen for transcript events to update the detected app/category display.
  useEffect(() => {
    const unlisten = listen<TranscriptEvent>("flowlocal://transcript", (event) => {
      const { bundle_id, category } = event.payload;
      setDetectedContext({ bundle_id, category });
    });
    return () => {
      unlisten.then((f) => f());
    };
  }, []);

  // Load dictionary entries when the dictionary tab becomes active.
  const loadEntries = useCallback(() => {
    invoke<DictionaryEntry[]>("dictionary_list")
      .then(setEntries)
      .catch((e) => console.error("Failed to load dictionary:", e));
  }, []);

  useEffect(() => {
    if (activeTab === "dictionary") {
      loadEntries();
    }
  }, [activeTab, loadEntries]);

  // ── General settings handlers ──────────────────────────────────────────────

  function handleChange(field: keyof Settings, value: string | boolean) {
    setSettings((prev) => ({ ...prev, [field]: value }));
  }

  async function handleTestConnection() {
    setTestStatus("testing");
    setTestMsg("");
    try {
      const msg = await invoke<string>("test_ollama_connection");
      setTestMsg(msg);
      setTestStatus("ok");
    } catch (e) {
      setTestMsg(String(e));
      setTestStatus("error");
    }
  }

  async function handleSave(e: React.FormEvent) {
    e.preventDefault();
    setStatus("saving");
    setErrorMsg("");
    try {
      await invoke("set_settings", { settings });
      setStatus("saved");
      setTimeout(() => setStatus("idle"), 2000);
    } catch (e) {
      setErrorMsg(String(e));
      setStatus("error");
    }
  }

  // ── Dictionary handlers ────────────────────────────────────────────────────

  async function handleAddEntry(e: React.FormEvent) {
    e.preventDefault();
    setAddError("");
    if (!newWrong.trim() || !newRight.trim()) {
      setAddError("Both fields are required.");
      return;
    }
    try {
      await invoke("dictionary_add", {
        wrong: newWrong.trim(),
        right: newRight.trim(),
        source: "manual",
      });
      setNewWrong("");
      setNewRight("");
      loadEntries();
    } catch (e) {
      setAddError(String(e));
    }
  }

  async function handleToggleEnabled(entry: DictionaryEntry) {
    try {
      await invoke("dictionary_update", {
        id: entry.id,
        wrong: null,
        right: null,
        enabled: !entry.enabled,
      });
      loadEntries();
    } catch (e) {
      console.error("Failed to toggle entry:", e);
    }
  }

  async function handleDeleteEntry(id: number) {
    try {
      await invoke("dictionary_delete", { id });
      loadEntries();
    } catch (e) {
      console.error("Failed to delete entry:", e);
    }
  }

  function startEdit(entry: DictionaryEntry) {
    setEditingId(entry.id);
    setEditWrong(entry.wrong);
    setEditRight(entry.right);
    setEditError("");
  }

  async function handleSaveEdit(id: number) {
    setEditError("");
    try {
      await invoke("dictionary_update", {
        id,
        wrong: editWrong.trim() || null,
        right: editRight.trim() || null,
        enabled: null,
      });
      setEditingId(null);
      loadEntries();
    } catch (e) {
      setEditError(String(e));
    }
  }

  // Accept a learned suggestion (enable it).
  async function handleAcceptSuggestion(id: number) {
    try {
      await invoke("dictionary_update", { id, wrong: null, right: null, enabled: true });
      loadEntries();
    } catch (e) {
      console.error("Failed to accept suggestion:", e);
    }
  }

  // Split entries into active/manual and pending suggestions.
  const activeEntries = entries.filter((e) => e.source === "manual" || e.enabled);
  const suggestions = entries.filter((e) => e.source === "learned" && !e.enabled);

  // ── Render ─────────────────────────────────────────────────────────────────

  return (
    <div style={styles.container}>
      <h1 style={styles.heading}>FlowLocal Settings</h1>

      {/* Tab bar */}
      <div style={styles.tabBar}>
        <button
          style={{ ...styles.tabBtn, ...(activeTab === "general" ? styles.tabBtnActive : {}) }}
          onClick={() => setActiveTab("general")}
        >
          General
        </button>
        <button
          style={{ ...styles.tabBtn, ...(activeTab === "dictionary" ? styles.tabBtnActive : {}) }}
          onClick={() => setActiveTab("dictionary")}
        >
          Dictionary
          {suggestions.length > 0 && (
            <span style={styles.badge}>{suggestions.length}</span>
          )}
        </button>
      </div>

      {/* ── General tab ─────────────────────────────────────────────────── */}
      {activeTab === "general" && (
        <form onSubmit={handleSave} style={styles.form}>
          {/* Hotkey */}
          <label style={styles.label}>
            Push-to-talk hotkey
            <input
              type="text"
              value={settings.hotkey}
              onChange={(e) => handleChange("hotkey", e.target.value)}
              style={styles.input}
              placeholder="right_cmd"
            />
            <span style={styles.fieldHint}>
              Applies immediately when saved — requires Input Monitoring permission.
            </span>
          </label>

          {/* Microphone */}
          <label style={styles.label}>
            Microphone
            <select
              value={settings.input_device ?? ""}
              onChange={(e) => {
                const val = e.target.value;
                setSettings((prev) => ({ ...prev, input_device: val || null }));
              }}
              style={styles.input}
            >
              <option value="">System default</option>
              {inputDevices.map((d) => (
                <option key={d.name} value={d.name}>
                  {d.name}{d.is_default ? " (system default)" : ""}
                </option>
              ))}
            </select>
          </label>

          {/* STT model path */}
          <label style={styles.label}>
            Whisper model path
            <input
              type="text"
              value={settings.stt_model_path}
              onChange={(e) => handleChange("stt_model_path", e.target.value)}
              style={styles.input}
              placeholder="/path/to/ggml-large-v3-turbo.bin"
            />
          </label>

          {/* Cleanup toggle */}
          <label style={{ ...styles.label, ...styles.checkboxLabel }}>
            <input
              type="checkbox"
              checked={settings.cleanup_enabled}
              onChange={(e) => handleChange("cleanup_enabled", e.target.checked)}
              style={styles.checkbox}
            />
            Enable LLM cleanup (Ollama)
          </label>

          {/* Ollama model */}
          <label style={styles.label}>
            Ollama model
            <input
              type="text"
              value={settings.ollama_model}
              onChange={(e) => handleChange("ollama_model", e.target.value)}
              style={styles.input}
              placeholder="gemma3:4b"
              disabled={!settings.cleanup_enabled}
            />
          </label>

          {/* Ollama URL */}
          <label style={styles.label}>
            Ollama endpoint
            <input
              type="url"
              value={settings.ollama_url}
              onChange={(e) => handleChange("ollama_url", e.target.value)}
              style={styles.input}
              placeholder="http://localhost:11434"
              disabled={!settings.cleanup_enabled}
            />
          </label>

          {/* Auto-learn toggle */}
          <label style={{ ...styles.label, ...styles.checkboxLabel }}>
            <input
              type="checkbox"
              checked={settings.auto_learn ?? true}
              onChange={(e) => handleChange("auto_learn", e.target.checked)}
              style={styles.checkbox}
            />
            Auto-learn corrections (clipboard watcher)
          </label>

          {/* Detected app context */}
          <div style={styles.contextRow}>
            <span style={styles.contextLabel}>Detected app (last dictation)</span>
            <span style={styles.contextValue}>
              {detectedContext
                ? `${detectedContext.bundle_id ?? "(unknown)"} — ${detectedContext.category}`
                : "Not yet detected — dictate to detect"}
            </span>
            <span style={styles.contextHint}>
              Captured at hotkey press time. Override categories via{" "}
              <code>app_categories</code> in settings.json.
            </span>
          </div>

          {/* Test Ollama connection */}
          <div style={styles.testRow}>
            <button
              type="button"
              style={styles.testBtn}
              disabled={!settings.cleanup_enabled || testStatus === "testing"}
              onClick={handleTestConnection}
            >
              {testStatus === "testing" ? "Testing…" : "Test Connection"}
            </button>
            {testStatus === "ok" && (
              <span style={{ ...styles.statusMsg, color: "#34c759" }}>{testMsg}</span>
            )}
            {testStatus === "error" && (
              <span style={{ ...styles.statusMsg, color: "#ff3b30" }}>{testMsg}</span>
            )}
          </div>

          {/* Save */}
          <div style={styles.footer}>
            <button type="submit" style={styles.saveBtn} disabled={status === "saving"}>
              {status === "saving" ? "Saving…" : "Save Settings"}
            </button>
            {status === "saved" && (
              <span style={{ ...styles.statusMsg, color: "#34c759" }}>Saved!</span>
            )}
            {status === "error" && (
              <span style={{ ...styles.statusMsg, color: "#ff3b30" }}>
                Error: {errorMsg}
              </span>
            )}
          </div>
        </form>
      )}

      {/* ── Dictionary tab ───────────────────────────────────────────────── */}
      {activeTab === "dictionary" && (
        <div style={styles.form}>

          {/* Add new entry */}
          <form onSubmit={handleAddEntry} style={styles.addRow}>
            <input
              type="text"
              placeholder="Wrong (STT output)"
              value={newWrong}
              onChange={(e) => setNewWrong(e.target.value)}
              style={{ ...styles.input, flex: 1 }}
            />
            <span style={styles.arrow}>→</span>
            <input
              type="text"
              placeholder="Right (correct spelling)"
              value={newRight}
              onChange={(e) => setNewRight(e.target.value)}
              style={{ ...styles.input, flex: 1 }}
            />
            <button type="submit" style={styles.addBtn}>Add</button>
          </form>
          {addError && (
            <span style={{ ...styles.statusMsg, color: "#ff3b30", fontSize: 12 }}>{addError}</span>
          )}
          {editError && (
            <span style={{ ...styles.statusMsg, color: "#ff3b30", fontSize: 12 }}>{editError}</span>
          )}

          {/* Active / manual entries */}
          {activeEntries.length > 0 ? (
            <div style={styles.entryList}>
              <div style={styles.sectionLabel}>Entries</div>
              {activeEntries.map((entry) => (
                <div key={entry.id} style={styles.entryRow}>
                  {editingId === entry.id ? (
                    // Inline edit mode
                    <>
                      <input
                        value={editWrong}
                        onChange={(e) => setEditWrong(e.target.value)}
                        style={{ ...styles.input, flex: 1, fontSize: 12 }}
                      />
                      <span style={styles.arrow}>→</span>
                      <input
                        value={editRight}
                        onChange={(e) => setEditRight(e.target.value)}
                        style={{ ...styles.input, flex: 1, fontSize: 12 }}
                      />
                      <button
                        style={styles.iconBtn}
                        onClick={() => handleSaveEdit(entry.id)}
                        title="Save"
                      >
                        ✓
                      </button>
                      <button
                        style={styles.iconBtn}
                        onClick={() => setEditingId(null)}
                        title="Cancel"
                      >
                        ✕
                      </button>
                    </>
                  ) : (
                    // Read mode
                    <>
                      <input
                        type="checkbox"
                        checked={entry.enabled}
                        onChange={() => handleToggleEnabled(entry)}
                        style={{ ...styles.checkbox, flexShrink: 0 }}
                        title={entry.enabled ? "Disable" : "Enable"}
                      />
                      <span style={{ ...styles.entryWord, color: entry.enabled ? "inherit" : "#8e8e93" }}>
                        {entry.wrong}
                      </span>
                      <span style={styles.arrow}>→</span>
                      <span style={{ ...styles.entryWord, color: entry.enabled ? "inherit" : "#8e8e93" }}>
                        {entry.right}
                      </span>
                      <button
                        style={styles.iconBtn}
                        onClick={() => startEdit(entry)}
                        title="Edit"
                      >
                        ✎
                      </button>
                      <button
                        style={{ ...styles.iconBtn, color: "#ff3b30" }}
                        onClick={() => handleDeleteEntry(entry.id)}
                        title="Delete"
                      >
                        ✕
                      </button>
                    </>
                  )}
                </div>
              ))}
            </div>
          ) : (
            <p style={styles.emptyHint}>
              No entries yet. Add a word above or dictate with auto-learn enabled.
            </p>
          )}

          {/* Suggestions (learned, not yet enabled) */}
          {suggestions.length > 0 && (
            <div style={styles.entryList}>
              <div style={styles.sectionLabel}>Suggestions</div>
              <p style={styles.hintText}>
                Auto-learned from your corrections. Accept to activate, reject to discard.
              </p>
              {suggestions.map((entry) => (
                <div key={entry.id} style={styles.suggestionRow}>
                  <span style={styles.entryWord}>{entry.wrong}</span>
                  <span style={styles.arrow}>→</span>
                  <span style={styles.entryWord}>{entry.right}</span>
                  <button
                    style={{ ...styles.iconBtn, color: "#34c759" }}
                    onClick={() => handleAcceptSuggestion(entry.id)}
                    title="Accept"
                  >
                    ✓
                  </button>
                  <button
                    style={{ ...styles.iconBtn, color: "#ff3b30" }}
                    onClick={() => handleDeleteEntry(entry.id)}
                    title="Reject"
                  >
                    ✕
                  </button>
                </div>
              ))}
            </div>
          )}
        </div>
      )}
    </div>
  );
}

// Plain inline styles — no component library needed.
const styles = {
  container: {
    maxWidth: 480,
    margin: "0 auto",
    padding: "28px 24px",
  },
  heading: {
    fontSize: 20,
    fontWeight: 600,
    marginBottom: 16,
    letterSpacing: -0.3,
  },
  tabBar: {
    display: "flex",
    gap: 4,
    marginBottom: 20,
    borderBottom: "1px solid rgba(0,0,0,0.1)",
    paddingBottom: 4,
  },
  tabBtn: {
    padding: "6px 14px",
    borderRadius: 6,
    border: "none",
    background: "transparent",
    color: "#8e8e93",
    fontWeight: 500,
    fontSize: 13,
    cursor: "pointer",
    display: "flex",
    alignItems: "center",
    gap: 6,
  },
  tabBtnActive: {
    background: "rgba(0,113,227,0.1)",
    color: "#0071e3",
  },
  badge: {
    background: "#ff3b30",
    color: "#fff",
    borderRadius: 99,
    fontSize: 10,
    fontWeight: 700,
    padding: "1px 5px",
    minWidth: 16,
    textAlign: "center" as const,
  },
  form: {
    display: "flex",
    flexDirection: "column" as const,
    gap: 18,
  },
  label: {
    display: "flex",
    flexDirection: "column" as const,
    gap: 6,
    fontSize: 13,
    fontWeight: 500,
    color: "inherit",
  },
  checkboxLabel: {
    flexDirection: "row" as const,
    alignItems: "center",
    gap: 8,
  },
  input: {
    padding: "7px 10px",
    borderRadius: 8,
    border: "1px solid #d1d1d6",
    fontSize: 13,
    background: "transparent",
    color: "inherit",
    outline: "none",
    width: "100%",
    boxSizing: "border-box" as const,
  },
  checkbox: {
    width: 16,
    height: 16,
    cursor: "pointer",
  },
  footer: {
    display: "flex",
    alignItems: "center",
    gap: 12,
    marginTop: 8,
  },
  testRow: {
    display: "flex",
    alignItems: "center",
    gap: 12,
  },
  contextRow: {
    display: "flex",
    flexDirection: "column" as const,
    gap: 4,
    padding: "10px 12px",
    borderRadius: 8,
    background: "rgba(0,0,0,0.04)",
    border: "1px solid rgba(0,0,0,0.08)",
  },
  contextLabel: {
    fontSize: 11,
    fontWeight: 600,
    color: "#8e8e93",
    textTransform: "uppercase" as const,
    letterSpacing: 0.5,
  },
  contextValue: {
    fontSize: 13,
    fontWeight: 500,
    fontFamily: "monospace",
    wordBreak: "break-all" as const,
  },
  contextHint: {
    fontSize: 11,
    color: "#8e8e93",
  },
  testBtn: {
    padding: "7px 14px",
    borderRadius: 8,
    border: "1px solid #d1d1d6",
    background: "transparent",
    color: "inherit",
    fontWeight: 500,
    fontSize: 13,
    cursor: "pointer",
  },
  saveBtn: {
    padding: "8px 18px",
    borderRadius: 8,
    border: "none",
    background: "#0071e3",
    color: "#fff",
    fontWeight: 600,
    fontSize: 13,
    cursor: "pointer",
  },
  statusMsg: {
    fontSize: 13,
    fontWeight: 500,
  },
  fieldHint: {
    fontSize: 11,
    color: "#8e8e93",
    marginTop: 2,
    fontWeight: 400,
  },
  // Dictionary styles
  addRow: {
    display: "flex",
    alignItems: "center",
    gap: 8,
  },
  addBtn: {
    padding: "7px 14px",
    borderRadius: 8,
    border: "none",
    background: "#0071e3",
    color: "#fff",
    fontWeight: 600,
    fontSize: 13,
    cursor: "pointer",
    flexShrink: 0,
  },
  arrow: {
    color: "#8e8e93",
    flexShrink: 0,
    fontSize: 14,
  },
  sectionLabel: {
    fontSize: 11,
    fontWeight: 600,
    color: "#8e8e93",
    textTransform: "uppercase" as const,
    letterSpacing: 0.5,
    marginBottom: 4,
  },
  entryList: {
    display: "flex",
    flexDirection: "column" as const,
    gap: 6,
    padding: "10px 12px",
    borderRadius: 8,
    background: "rgba(0,0,0,0.03)",
    border: "1px solid rgba(0,0,0,0.07)",
  },
  entryRow: {
    display: "flex",
    alignItems: "center",
    gap: 8,
    minHeight: 32,
  },
  suggestionRow: {
    display: "flex",
    alignItems: "center",
    gap: 8,
    minHeight: 32,
    padding: "2px 0",
    borderTop: "1px solid rgba(0,0,0,0.05)",
  },
  entryWord: {
    flex: 1,
    fontSize: 13,
    fontFamily: "monospace",
    overflow: "hidden",
    textOverflow: "ellipsis",
    whiteSpace: "nowrap" as const,
  },
  iconBtn: {
    padding: "2px 6px",
    borderRadius: 4,
    border: "none",
    background: "transparent",
    color: "#8e8e93",
    fontSize: 13,
    cursor: "pointer",
    flexShrink: 0,
  },
  emptyHint: {
    fontSize: 13,
    color: "#8e8e93",
    textAlign: "center" as const,
    margin: "8px 0",
  },
  hintText: {
    fontSize: 11,
    color: "#8e8e93",
    margin: "0 0 4px",
  },
} as const;
