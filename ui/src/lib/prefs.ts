// Preferences of this window, remembered between launches (localStorage):
// view choices, the sidebar, pinned chats, the theme.

import { useEffect, useState } from "react";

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

/** The accent colour (Settings → General): one of these, or any colour.
 *  The stylesheet derives the rest (text, selection, gradients) from it,
 *  lighter in the dark theme and deeper in the light one. */
export const ACCENTS: [string, string][] = [
  ["Blue", "#2f7ce6"], ["Violet", "#7c3aed"], ["Pink", "#db2777"], ["Rose", "#e11d48"], ["Orange", "#ea580c"],
  ["Amber", "#ca8a04"], ["Green", "#16a34a"], ["Teal", "#0d9488"], ["Slate", "#475569"],
];
const ACCENT_KEY = "ui.accent";
const DEFAULT_ACCENT = "#7c3aed";

export function storedAccent(): string {
  const v = read<string>(ACCENT_KEY, DEFAULT_ACCENT);
  return /^#[0-9a-f]{6}$/i.test(v) ? v : DEFAULT_ACCENT;
}

export function applyAccent(color: string = storedAccent()) {
  document.documentElement.style.setProperty("--accent-base", color);
}

export function setAccent(color: string) {
  localStorage.setItem(ACCENT_KEY, JSON.stringify(color));
  applyAccent(color);
  window.dispatchEvent(new CustomEvent("accent", { detail: color }));
}

/** The accent, as it changes. */
export function useAccent(): string {
  const [a, setA] = useState(storedAccent);
  useEffect(() => {
    const on = (e: Event) => setA((e as CustomEvent<string>).detail);
    window.addEventListener("accent", on);
    return () => window.removeEventListener("accent", on);
  }, []);
  return a;
}
