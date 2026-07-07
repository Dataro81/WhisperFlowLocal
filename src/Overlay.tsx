import { useState, useEffect } from "react";
import { listen } from "@tauri-apps/api/event";

/**
 * Overlay component — shown while recording, hidden on Idle.
 *
 * Listens to `flowlocal://partial` events and displays the live partial
 * transcript.  The window is frameless and transparent; this component
 * renders a single pill-shaped badge.
 */
export default function Overlay() {
  const [text, setText] = useState<string>("");

  // Transparent body for the frameless overlay window.
  useEffect(() => {
    document.body.style.background = "transparent";
    document.documentElement.style.background = "transparent";
  }, []);

  // Listen for partial transcript events.
  useEffect(() => {
    let unlistenFn: (() => void) | undefined;
    listen<string>("flowlocal://partial", (e) => {
      setText(e.payload ?? "");
    }).then((fn) => {
      unlistenFn = fn;
    });
    return () => {
      unlistenFn?.();
    };
  }, []);

  return (
    <div style={styles.pill}>
      <span style={styles.dot}>●</span>
      <span style={styles.text}>{text || "Listening…"}</span>
    </div>
  );
}

const styles = {
  pill: {
    display: "inline-flex",
    alignItems: "center",
    gap: 8,
    background: "rgba(20, 20, 20, 0.85)",
    backdropFilter: "blur(12px)",
    WebkitBackdropFilter: "blur(12px)",
    borderRadius: 999,
    padding: "8px 16px",
    color: "#f5f5f7",
    fontSize: 13,
    fontFamily:
      '-apple-system, BlinkMacSystemFont, "Segoe UI", sans-serif',
    fontWeight: 500,
    letterSpacing: 0.1,
    userSelect: "none",
    WebkitUserSelect: "none",
    boxShadow: "0 4px 16px rgba(0,0,0,0.4)",
    maxWidth: 440,
    overflow: "hidden",
    whiteSpace: "nowrap" as const,
    textOverflow: "ellipsis",
  },
  dot: {
    color: "#ff3b30",
    fontSize: 9,
    lineHeight: 1,
    flexShrink: 0,
  },
  text: {
    overflow: "hidden",
    whiteSpace: "nowrap" as const,
    textOverflow: "ellipsis",
  },
} as const;
