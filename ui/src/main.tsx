import React from "react";
import ReactDOM from "react-dom/client";
import App from "./App";
import { ArrangeWindow } from "./views/ArrangeWindow";
import "./styles.css";
import { applyAccent, applyTheme } from "./lib/prefs";

// Light or dark, and the accent, before the first paint (Settings → General).
applyTheme();
applyAccent();

// This is an app, not a web page: no browser context menu (Reload, Inspect…)
// except where it's useful — editing text or copying a selection. Views with
// their own menus call preventDefault themselves.
document.addEventListener("contextmenu", (e) => {
  const el = e.target as HTMLElement | null;
  const editable = !!el?.closest("input, textarea, [contenteditable='true']");
  const selected = !!window.getSelection()?.toString();
  if (!editable && !selected) e.preventDefault();
});

// No page reloads in release builds (they'd drop in-flight UI state).
if (!import.meta.env.DEV) {
  document.addEventListener("keydown", (e) => {
    const key = e.key.toLowerCase();
    if (key === "f5" || ((e.metaKey || e.ctrlKey) && key === "r")) e.preventDefault();
  });
}

ReactDOM.createRoot(document.getElementById("root")!).render(
  <React.StrictMode>
    {/* The screen arrangement's own window (Settings → Keyboard and Mouse). */}
    {new URLSearchParams(location.search).get("window") === "arrange" ? <ArrangeWindow /> : <App />}
  </React.StrictMode>,
);
