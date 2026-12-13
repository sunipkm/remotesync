// Preferences of this window, remembered between launches (localStorage):
// view choices, the sidebar, pinned chats, the theme.

import { useState } from "react";

function read<T>(key: string, initial: T): T {
  try {
    const raw = localStorage.getItem(key);
    return raw === null ? initial : (JSON.parse(raw) as T);
  } catch {
    return initial;
  }
}

/** A choice remembered between launches. */
export function useStored<T>(key: string, initial: T): [T, (v: T) => void] {
  const [v, setV] = useState<T>(() => read(key, initial));
  return [v, (x: T) => { localStorage.setItem(key, JSON.stringify(x)); setV(x); }];
}

export type Theme = "system" | "light" | "dark";
const THEME_KEY = "ui.theme";
const dark = typeof matchMedia !== "undefined" ? matchMedia("(prefers-color-scheme: dark)") : null;

export function storedTheme(): Theme {
  return read<Theme>(THEME_KEY, "system");
}

/** Shows `theme` now (System follows the OS, also when it changes). */
export function applyTheme(theme: Theme = storedTheme()) {
  const light = theme === "light" || (theme === "system" && dark !== null && !dark.matches);
  document.documentElement.dataset.theme = light ? "light" : "dark";
}

export function setTheme(theme: Theme) {
  localStorage.setItem(THEME_KEY, JSON.stringify(theme));
  applyTheme(theme);
}

dark?.addEventListener("change", () => applyTheme());
