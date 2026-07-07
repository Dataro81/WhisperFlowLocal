import React from "react";
import ReactDOM from "react-dom/client";
import App from "./App";
import Onboarding from "./Onboarding";
import Overlay from "./Overlay";
import "./index.css";
import { getCurrentWebviewWindow } from "@tauri-apps/api/webviewWindow";

const windowLabel = getCurrentWebviewWindow().label;

const root = document.getElementById("root") as HTMLElement;
ReactDOM.createRoot(root).render(
  <React.StrictMode>
    {windowLabel === "onboarding" ? (
      <Onboarding />
    ) : windowLabel === "overlay" ? (
      <Overlay />
    ) : (
      <App />
    )}
  </React.StrictMode>
);
