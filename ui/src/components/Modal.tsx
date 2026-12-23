// A dialog over the window: Escape closes it (the top one only, when
// dialogs stack), clicking outside closes it, and focus moves into it.

import { useEffect, useRef, useState, type ReactNode } from "react";

/** Open dialogs, innermost last: only it answers Escape. */
const stack: number[] = [];
let nextId = 1;

export function Modal({ onClose, width = 540, height, sheet = false, className = "", children }: {
  /** Escape and a click outside. `undefined`: neither closes it. */
  onClose?: () => void;
  width?: number;
  height?: string;
  /** Rises from the bottom (choices to tap), instead of the centre. */
  sheet?: boolean;
  className?: string;
  children: ReactNode;
}) {
  const ref = useRef<HTMLDivElement>(null);
  const close = useRef(onClose);
  close.current = onClose;
  useEffect(() => {
    const id = nextId++;
    stack.push(id);
    const key = (e: KeyboardEvent) => {
      if (e.key === "Escape" && stack[stack.length - 1] === id && close.current) {
        e.preventDefault();
        close.current();
      }
    };
    window.addEventListener("keydown", key);
    // Focus what asks for it, else the primary button, else the dialog.
    const el = ref.current;
    const target = el?.querySelector<HTMLElement>("[data-autofocus], input:not([type=checkbox]):not([type=radio]), .btn.primary:not(:disabled)");
    (target ?? el)?.focus();
    return () => {
      window.removeEventListener("keydown", key);
      stack.splice(stack.indexOf(id), 1);
    };
  }, []);
  return (
    <div className={`backdrop ${sheet ? "bottom" : ""} ${className}`} onMouseDown={(e) => e.target === e.currentTarget && onClose?.()}>
      <div ref={ref} className={`modal ${sheet ? "sheet" : ""}`} role="dialog" aria-modal="true" tabIndex={-1} style={{ width, height }}>
        {children}
      </div>
    </div>
  );
}

/** Asks for one line of text (renaming): Enter saves, Escape cancels. */
export function TextDialog({ title, label, initial, okLabel, validate, onOk, onClose }: {
  title: string;
  label: string;
  initial: string;
  okLabel: string;
  /** A problem with the text, shown under it (and OK disabled), or null. */
  validate?: (text: string) => string | null;
  onOk: (text: string) => void;
  onClose: () => void;
}) {
  const [text, setText] = useState(initial);
  const problem = validate?.(text.trim()) ?? (text.trim() ? null : "Required");
  const ok = () => { if (!problem) onOk(text.trim()); };
  return (
    <Modal onClose={onClose} width={400}>
      <h2>{title}</h2>
      <label className="field">
        {label}
        <input value={text} onChange={(e) => setText(e.target.value)} data-autofocus
          onFocus={(e) => e.currentTarget.select()} onKeyDown={(e) => e.key === "Enter" && ok()} />
      </label>
      {problem && text.trim() !== "" && <div className="faint">{problem}</div>}
      <div className="actions">
        <button className="btn" onClick={onClose}>Cancel</button>
        <button className="btn primary" disabled={!!problem} onClick={ok}>{okLabel}</button>
      </div>
    </Modal>
  );
}

/** Mute a conversation: for how long. `onMute` gets when it ends (ms since
 *  the epoch; 0: until unmuted). */
export function MuteDialog({ name, onMute, onClose }: { name: string; onMute: (until: number) => void; onClose: () => void }) {
  const hour = 3600_000;
  const choices: [string, number][] = [["1 Hour", hour], ["8 Hours", 8 * hour], ["1 Day", 24 * hour], ["Until Unmuted", 0]];
  return (
    <Modal onClose={onClose} width={400}>
      <h2>Mute {name}</h2>
      <div className="faint">Messages in a muted chat arrive and count as unread, without notifications or pop-ups.</div>
      <div className="mute-choices">
        {choices.map(([label, span]) => (
          <button key={label} className="btn" onClick={() => onMute(span ? Date.now() + span : 0)}>{label}</button>
        ))}
      </div>
      <div className="actions">
        <button className="btn" onClick={onClose}>Cancel</button>
      </div>
    </Modal>
  );
}

/** Until when a mute holds, in words: "until unmuted", "until 14:30", "until Tue 09:00". */
export function mutedUntil(until: number): string {
  if (until === 0) return "Until unmuted";
  const d = new Date(until);
  const time = d.toLocaleTimeString([], { hour: "2-digit", minute: "2-digit" });
  return d.toDateString() === new Date().toDateString() ? `Until ${time}` : `Until ${d.toLocaleDateString([], { weekday: "short" })} ${time}`;
}
