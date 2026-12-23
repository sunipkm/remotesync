import React from "react";
import ReactDOM from "react-dom/client";
import App from "./App";
import { ArrangeWindow } from "./views/ArrangeWindow";
import { ShareControl } from "./views/ShareControl";
import { CallWindow } from "./views/CallWindow";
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

const view = new URLSearchParams(location.search).get("window");

ReactDOM.createRoot(document.getElementById("root")!).render(
  <React.StrictMode>
    {/* The screen arrangement's own window (Settings → Keyboard and Mouse),
        the sharing control (while this device shares in a call) and the
        call window (while a call is in progress). */}
    {view === "arrange" ? <ArrangeWindow />
      : view === "share-control" ? <ShareControl />
        : view === "call" ? <CallWindow /> : <App />}
  </React.StrictMode>,
);
