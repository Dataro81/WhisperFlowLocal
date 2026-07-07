import { useState, useEffect } from "react";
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
  // Unknown extra fields are preserved transparently by the Rust backend;
  // the JS layer doesn't need to know about them.
  [key: string]: unknown;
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
};

type SaveStatus = "idle" | "saving" | "saved" | "error";
type TestStatus = "idle" | "testing" | "ok" | "error";

export default function App() {
  const [settings, setSettings] = useState<Settings>(DEFAULT_SETTINGS);
  const [status, setStatus] = useState<SaveStatus>("idle");
  const [errorMsg, setErrorMsg] = useState("");
  const [testStatus, setTestStatus] = useState<TestStatus>("idle");
  const [testMsg, setTestMsg] = useState("");
  // Last detected app context (from the most recent dictation transcript event).
  const [detectedContext, setDetectedContext] = useState<{ bundle_id?: string; category: string } | null>(null);

  // Load settings on mount.
  useEffect(() => {
    invoke<Settings>("get_settings")
      .then((s) => setSettings(s))
      .catch((e) => {
        console.error("Failed to load settings:", e);
        // Use JS defaults — app still usable.
      });
  }, []);

  // Listen for transcript events to update the detected app/category display.
  // The transcript event includes bundle_id + category (see ARCHITECTURE.md).
  useEffect(() => {
    const unlisten = listen<TranscriptEvent>("flowlocal://transcript", (event) => {
      const { bundle_id, category } = event.payload;
      setDetectedContext({ bundle_id, category });
    });
    return () => {
      unlisten.then((f) => f());
    };
  }, []);

  function handleChange(
    field: keyof Settings,
    value: string | boolean
  ) {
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

  return (
    <div style={styles.container}>
      <h1 style={styles.heading}>FlowLocal Settings</h1>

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

        {/* Detected app context (read-only; captured at hotkey press time) */}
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

        {/* Save button + status */}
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
    </div>
  );
}

// Plain inline styles — no component library needed.
const styles = {
  container: {
    maxWidth: 440,
    margin: "0 auto",
    padding: "28px 24px",
  },
  heading: {
    fontSize: 20,
    fontWeight: 600,
    marginBottom: 24,
    letterSpacing: -0.3,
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
} as const;
