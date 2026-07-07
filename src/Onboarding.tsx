import { useState, useEffect } from "react";
import { invoke } from "@tauri-apps/api/core";
import { listen } from "@tauri-apps/api/event";

interface PermissionStatus {
  microphone: boolean;
  accessibility: boolean;
  input_monitoring: boolean;
}

interface PermCard {
  key: keyof PermissionStatus;
  kind: "microphone" | "accessibility" | "input_monitoring";
  icon: string;
  name: string;
  why: string;
}

const CARDS: PermCard[] = [
  {
    key: "microphone",
    kind: "microphone",
    icon: "🎤",
    name: "Microphone",
    why: "Captures your voice for local speech-to-text transcription.",
  },
  {
    key: "accessibility",
    kind: "accessibility",
    icon: "♿",
    name: "Accessibility",
    why: "Required to synthesize the Cmd+V keystroke that pastes transcribed text.",
  },
  {
    key: "input_monitoring",
    kind: "input_monitoring",
    icon: "⌨️",
    name: "Input Monitoring",
    why: "Lets FlowLocal detect when you hold Right-⌘ without intercepting other keys.",
  },
];

export default function Onboarding() {
  const [perms, setPerms] = useState<PermissionStatus>({
    microphone: false,
    accessibility: false,
    input_monitoring: false,
  });

  // Load permissions on mount and poll every second.
  useEffect(() => {
    let cancelled = false;

    const fetchPerms = async () => {
      try {
        const p = await invoke<PermissionStatus>("get_permissions");
        if (!cancelled) setPerms(p);
      } catch (e) {
        console.error("get_permissions failed:", e);
      }
    };

    // Initial fetch.
    fetchPerms();

    // Poll every 1 second.
    const interval = setInterval(fetchPerms, 1_000);

    // Also listen to the push event from Rust.
    let unlisten: (() => void) | undefined;
    listen<PermissionStatus>("flowlocal://permissions", (event) => {
      if (!cancelled) setPerms(event.payload);
    }).then((fn) => {
      unlisten = fn;
    });

    return () => {
      cancelled = true;
      clearInterval(interval);
      unlisten?.();
    };
  }, []);

  const allGranted =
    perms.microphone && perms.accessibility && perms.input_monitoring;

  async function openSettings(
    kind: "microphone" | "accessibility" | "input_monitoring"
  ) {
    try {
      await invoke("open_permission_settings", { kind });
    } catch (e) {
      console.error("open_permission_settings failed:", e);
    }
  }

  /**
   * Trigger the macOS TCC microphone prompt via the plugin's request command.
   * If the prompt is dismissed (or denied), offer System Settings as fallback.
   * Re-queries permissions after the dialog closes so the badge updates.
   */
  async function requestMicrophone() {
    try {
      await invoke("request_microphone_permission");
    } catch (e) {
      console.error("request_microphone_permission failed:", e);
    }
    // Re-query after the TCC dialog closes regardless of outcome.
    try {
      const p = await invoke<PermissionStatus>("get_permissions");
      setPerms(p);
    } catch (e) {
      console.error("get_permissions failed:", e);
    }
  }

  if (allGranted) {
    return (
      <div style={styles.container}>
        <div style={styles.completionBox}>
          <div style={styles.completionIcon}>✅</div>
          <h1 style={styles.completionTitle}>You're all set!</h1>
          <p style={styles.completionBody}>
            Hold <kbd style={styles.kbd}>RIGHT-⌘</kbd> and speak. Release to
            transcribe and paste.
          </p>
          <p style={styles.completionHint}>
            You can close this window — FlowLocal runs in your menu bar.
          </p>
        </div>
      </div>
    );
  }

  return (
    <div style={styles.container}>
      <h1 style={styles.heading}>Grant Permissions</h1>
      <p style={styles.subtitle}>
        FlowLocal needs three permissions to work. All processing stays on your
        Mac — nothing leaves the device.
      </p>

      <div style={styles.cardList}>
        {CARDS.map((card) => {
          const granted = perms[card.key];
          return (
            <div key={card.kind} style={styles.card}>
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
                    {/* Trigger the native TCC prompt first; fall back to
                        System Settings if the user dismissed or it was already shown. */}
                    <button
                      style={styles.openBtn}
                      onClick={requestMicrophone}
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
                {!granted && card.kind !== "microphone" && (
                  <button
                    style={styles.openBtn}
                    onClick={() => openSettings(card.kind)}
                  >
                    Open Settings
                  </button>
                )}
              </div>
            </div>
          );
        })}
      </div>

      <p style={styles.footer}>
        After granting each permission, return here — status updates
        automatically.
      </p>
    </div>
  );
}

const styles = {
  container: {
    maxWidth: 480,
    margin: "0 auto",
    padding: "28px 24px 20px",
    fontFamily:
      "-apple-system, BlinkMacSystemFont, 'Segoe UI', sans-serif",
  },
  heading: {
    fontSize: 20,
    fontWeight: 600,
    marginBottom: 8,
    letterSpacing: -0.3,
  },
  subtitle: {
    fontSize: 13,
    color: "#666",
    marginBottom: 20,
    lineHeight: 1.5,
  },
  cardList: {
    display: "flex" as const,
    flexDirection: "column" as const,
    gap: 10,
  },
  card: {
    display: "flex" as const,
    alignItems: "center",
    justifyContent: "space-between",
    padding: "12px 14px",
    borderRadius: 10,
    border: "1px solid #e0e0e0",
    background: "transparent",
    gap: 12,
  },
  cardLeft: {
    display: "flex" as const,
    alignItems: "center",
    gap: 10,
    flex: 1,
    minWidth: 0,
  },
  cardIcon: {
    fontSize: 22,
    lineHeight: 1,
    flexShrink: 0,
  },
  cardText: {
    minWidth: 0,
  },
  cardName: {
    fontSize: 14,
    fontWeight: 600,
    marginBottom: 2,
  },
  cardWhy: {
    fontSize: 12,
    color: "#888",
    lineHeight: 1.4,
  },
  cardRight: {
    display: "flex" as const,
    flexDirection: "column" as const,
    alignItems: "flex-end",
    gap: 6,
    flexShrink: 0,
  },
  badge: {
    padding: "2px 8px",
    borderRadius: 999,
    fontSize: 11,
    fontWeight: 600,
  },
  badgeGranted: {
    background: "#d4f4dd",
    color: "#1a7a2e",
  },
  badgeMissing: {
    background: "#fde8e8",
    color: "#b91c1c",
  },
  openBtn: {
    padding: "5px 10px",
    borderRadius: 7,
    border: "1px solid #ccc",
    background: "transparent",
    fontSize: 12,
    fontWeight: 500,
    cursor: "pointer",
    color: "inherit",
  },
  footer: {
    marginTop: 16,
    fontSize: 12,
    color: "#999",
    textAlign: "center" as const,
    lineHeight: 1.5,
  },
  completionBox: {
    display: "flex" as const,
    flexDirection: "column" as const,
    alignItems: "center",
    justifyContent: "center",
    padding: "40px 20px",
    textAlign: "center" as const,
  },
  completionIcon: {
    fontSize: 48,
    marginBottom: 16,
  },
  completionTitle: {
    fontSize: 22,
    fontWeight: 700,
    marginBottom: 10,
    letterSpacing: -0.3,
  },
  completionBody: {
    fontSize: 14,
    lineHeight: 1.6,
    marginBottom: 12,
    color: "inherit",
  },
  completionHint: {
    fontSize: 12,
    color: "#888",
  },
  kbd: {
    fontFamily: "inherit",
    background: "#f0f0f0",
    border: "1px solid #ccc",
    borderRadius: 4,
    padding: "1px 5px",
    fontSize: 13,
  },
} as const;
