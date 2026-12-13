// "Delete Messages…": everything older than a while, or what was sent
// between two dates. Deleted here and on your other devices; the other
// person's copy is theirs.

import { useState } from "react";
import { api } from "../api";
import type { Shell } from "../App";
import { Modal } from "./Modal";

const DAY = 86_400_000;
const OLDER: [string, number][] = [["1 week", 7], ["1 month", 30], ["3 months", 91], ["1 year", 365]];

/** A local date ("YYYY-MM-DD") at midnight, in ms. */
const midnight = (d: string) => new Date(`${d}T00:00`).getTime();
/** Today on this computer's calendar ("YYYY-MM-DD"), not UTC's. */
const today = () => {
  const d = new Date();
  const p = (x: number) => String(x).padStart(2, "0");
  return `${d.getFullYear()}-${p(d.getMonth() + 1)}-${p(d.getDate())}`;
};

export function DeleteMessagesDialog({ shell, peer, name, own, close }: {
  shell: Shell;
  peer: string;
  name: string;
  /** "My devices": no one else has a copy. */
  own: boolean;
  close: () => void;
}) {
  const [mode, setMode] = useState<"older" | "between">("older");
  const [days, setDays] = useState(30);
  const [from, setFrom] = useState("");
  const [to, setTo] = useState(today());

  // [start, end) in ms: older than N days is from the beginning (1970).
  const range: [number, number] | null =
    mode === "older"
      ? [0, Date.now() - days * DAY]
      : from && to && midnight(from) <= midnight(to)
        ? [midnight(from), midnight(to) + DAY] // the end day included
        : null;
  const what =
    mode === "older"
      ? `messages older than ${OLDER.find(([, d]) => d === days)?.[0]}`
      : `messages from ${from || "…"} to ${to || "…"}`;

  const [busy, setBusy] = useState(false);
  const go = async () => {
    if (!range) return;
    setBusy(true);
    try {
      await api.deleteRange(peer, range[0], range[1]);
      shell.toast(own ? `Deleted ${what} on all your devices` : `Deleted ${what} with ${name}, here and on your other devices`);
      close();
    } catch (e) {
      shell.fail(e);
      setBusy(false);
    }
  };

  return (
    <Modal onClose={close} width={460}>
        <h2>{own ? "Delete messages in My devices" : `Delete messages with ${name}`}</h2>
        <div className="vstack" style={{ gap: 10, margin: "8px 0 4px" }}>
          <label className="check">
            <input type="radio" checked={mode === "older"} onChange={() => setMode("older")} />
            Older than
            <select value={days} disabled={mode !== "older"} onChange={(e) => setDays(Number(e.target.value))} style={{ marginLeft: 8 }}>
              {OLDER.map(([label, d]) => <option key={d} value={d}>{label}</option>)}
            </select>
          </label>
          <label className="check">
            <input type="radio" checked={mode === "between"} onChange={() => setMode("between")} />
            Between
            <input type="date" value={from} max={to || undefined} disabled={mode !== "between"}
              onChange={(e) => setFrom(e.target.value)} style={{ marginLeft: 8 }} />
            and
            <input type="date" value={to} min={from || undefined} disabled={mode !== "between"}
              onChange={(e) => setTo(e.target.value)} />
          </label>
        </div>
        <div className="faint" style={{ marginTop: 8 }}>
          {own
            ? "Deleted on all your devices, with any attachments received in them."
            : `Deleted here and on your other devices, with any attachments received in them. ${name}'s copy stays on their devices.`}
        </div>
        <div className="actions">
          <button className="btn" onClick={close}>Cancel</button>
          <button className="btn primary" disabled={!range || busy} onClick={go}>Delete</button>
        </div>
    </Modal>
  );
}
