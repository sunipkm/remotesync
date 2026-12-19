// The Transfers tab: what's moving now, and what moved earlier. A transfer
// opens its details.

import { useState } from "react";
import { ArrowDownLeftIcon, ArrowLeftIcon, ArrowUpRightIcon, CheckIcon, ClockCounterClockwiseIcon } from "@phosphor-icons/react";
import { api } from "../api";
import type { Shell } from "../App";
import type { Transfer } from "../types";
import { SearchBox, matches } from "../components/Bits";
import { Modal } from "../components/Modal";
import { bytes, duration, plural, rate } from "../lib/format";

/** A transfer's connection, as the app names them. */
/** How a connection is labelled (transfers, keyboard and mouse). */
export const CONNECTION: Record<string, string> = {
  local: "Local", internet: "Internet", relay: "Relay",
  // From older versions (the transport, not where the device is).
  QUIC: "Local", TCP: "Local", punched: "Internet", direct: "Internet",
};

/** "14:05" today, else "Dec 11, 14:05". */
function started(ms: number): string {
  const d = new Date(ms);
  const hm = d.toLocaleTimeString([], { hour: "2-digit", minute: "2-digit" });
  return d.toDateString() === new Date().toDateString() ? hm : `${d.toLocaleDateString([], { month: "short", day: "numeric" })}, ${hm}`;
}

const isActive = (t: Transfer) => t.state === "waiting" || t.state === "running";

/** The one-line status under a transfer's name. */
function line(t: Transfer): [string, string] {
  const who = `${t.direction === "outgoing" ? "To" : "From"} ${t.peer}`;
  if (t.state === "waiting") return [`${who} · ${t.message ?? "Waiting"}`, ""];
  if (t.state === "running") {
    let s = `${who} · ${bytes(t.doneBytes)} of ${bytes(t.totalBytes)}`;
    if (t.rate) s += ` · ${rate(t.rate)}`;
    if (t.etaSecs != null) s += ` · ${duration(t.etaSecs)} left`;
    return [s, ""];
  }
  if (t.state === "done") {
    const failed = t.summary?.filesFailed ?? 0;
    return [`${who} · ${failed ? `${failed} failed` : bytes(t.summary?.bytesLogical ?? t.totalBytes)} · ${started(t.startedMs)}`, failed ? "warn" : ""];
  }
  return [`${who} · ${t.message ?? "Stopped"}`, "danger"];
}

/** A double click: the transfer's item, in the file manager. */
function showInFolder(shell: Shell, t: Transfer) {
  if (t.canShow) api.showTransfer(t.id).catch(shell.fail);
}

export function TransfersList({ shell, current }: { shell: Shell; current: number | null }) {
  const { snap } = shell;
  const [q, setQ] = useState("");
  const [log, setLog] = useState(false);
  const shown = [...snap.transfers]
    .filter((t) => matches(q, t.label, t.peer))
    .sort((a, b) => b.startedMs - a.startedMs || b.id - a.id);
  const now = shown.filter(isActive);
  const earlier = shown.filter((t) => !isActive(t));
  const finished = snap.transfers.some((t) => !isActive(t));

  const row = (t: Transfer) => {
    const [text, cls] = line(t);
    const Icon = t.direction === "outgoing" ? ArrowUpRightIcon : ArrowDownLeftIcon;
    return (
      <div key={t.id} className={`item ${current === t.id ? "sel" : ""}`} onClick={() => shell.open({ kind: "transfer", id: t.id })}
        onDoubleClick={() => showInFolder(shell, t)}>
        <div className="devicon"><Icon size={18} /></div>
        <div className="body">
          <div className="l1" style={{ justifyContent: "space-between" }}>
            <span className="nm">{t.label}</span>
            {t.state === "running" && <span className="faint">{Math.round(t.fraction * 100)}%</span>}
          </div>
          <div className={`l2 ${cls}`}>{text}</div>
          {isActive(t) && <div className="bar"><div style={{ width: `${(t.state === "running" ? t.fraction : 0) * 100}%` }} /></div>}
        </div>
        <div className="acts-r" onClick={(e) => e.stopPropagation()} onDoubleClick={(e) => e.stopPropagation()}>
          {t.canResume && <button className="btn small" onClick={() => { api.resume(t.id).catch(shell.fail); }}>Resume</button>}
          {t.state === "done" && !(t.summary?.filesFailed) && <CheckIcon size={16} color="var(--ok)" aria-label="Done" />}
        </div>
      </div>
    );
  };

  return (
    <>
      <div className="list-top" data-tauri-drag-region>
        <SearchBox value={q} set={setQ} placeholder="Search transfers" />
        <button className="btn round" title="Activity log" aria-label="Activity log" onClick={() => setLog(true)}><ClockCounterClockwiseIcon size={17} /></button>
      </div>
      <div className="list-scroll">
        {shown.length === 0 && <div className="empty">{q ? `Nothing matches “${q.trim()}”.` : "No transfers yet."}</div>}
        {now.length > 0 && <div className="sect">Now</div>}
        {now.map(row)}
        {earlier.length > 0 && <div className="sect">Earlier</div>}
        {earlier.map(row)}
        {finished && (
          <button className="add-row" onClick={() => { api.clearFinished().catch(shell.fail); }}>Clear Finished</button>
        )}
      </div>
      {log && (
        <Modal onClose={() => setLog(false)} width={640}>
          <h2>Activity log</h2>
          <div className="body selectable mono dim" style={{ gap: 3, maxHeight: "60vh" }}>
            {snap.log.length === 0 && <span>Nothing yet.</span>}
            {snap.log.map((l, i) => <span key={i}>{l}</span>)}
          </div>
          <div className="actions"><button className="btn primary" onClick={() => setLog(false)}>Done</button></div>
        </Modal>
      )}
    </>
  );
}

export function TransferPage({ shell, id }: { shell: Shell; id: number }) {
  const t = shell.snap.transfers.find((x) => x.id === id);
  const back = shell.columns === "one" && <button className="btn round" title="Back" aria-label="Back" onClick={shell.back}><ArrowLeftIcon size={17} /></button>;
  if (!t) {
    return <div className="main-col"><div className="pane-head">{back}<h2>Transfer</h2></div><div className="placeholder">This transfer was cleared from the list.</div></div>;
  }
  const s = t.summary;
  const discard = async () => {
    const ok = await api.confirm(
      "Files and folders created during this transfer, including partial transfers, will be deleted. Files present before beginning of transfer are not accessed.",
      `Discard ${t.label}?`, "Discard",
    );
    if (!ok) return;
    try {
      const n = await api.discard(t.id);
      shell.toast(n ? `Deleted ${plural(n, "item")}` : "Nothing to delete");
    } catch (e) {
      shell.fail(e);
    }
  };
  const status = t.state === "waiting" ? (t.message ?? "Waiting")
    : t.state === "running" ? `${Math.round(t.fraction * 100)}%`
    : t.state === "done" ? (s?.filesFailed ? `Done · ${s.filesFailed} failed` : "Done")
    : (t.message ?? "Stopped");
  const rows: [string, string][] = [
    [t.direction === "outgoing" ? "To" : "From", t.peer],
    ["Started", started(t.startedMs)],
    ["Status", status],
    ["Files", s ? `${s.filesTransferred} of ${s.filesTotal} updated${s.deleted ? ` · ${s.deleted} deleted` : ""}` : `${t.doneFiles} of ${t.totalFiles}`],
    ["Size", s ? `${bytes(s.bytesLogical)} · ${bytes(s.bytesSent)} transferred` : `${bytes(t.doneBytes)} of ${bytes(t.totalBytes)}`],
  ];
  if (t.state === "running" && t.rate) rows.push(["Speed", rate(t.rate)]);
  if (t.elapsedSecs != null && t.state !== "running") rows.push(["Took", duration(t.elapsedSecs)]);
  if (t.averageRate && s && s.bytesLogical > 0) rows.push(["Average speed", rate(t.averageRate)]);
  if (t.transport) rows.push(["Connection", CONNECTION[t.transport] ?? t.transport]);
  if (t.state === "running" && t.current) rows.push(["Now", t.current]);

  return (
    <div className="main-col">
      <div className="pane-head" data-tauri-drag-region>{back}<h2 className="truncate">{t.label}</h2></div>
      {/* Not on its text (a double click selects a word) or buttons. */}
      <div className="info-scroll" onDoubleClick={(e) => { if (!(e.target as HTMLElement).closest(".selectable, button")) showInFolder(shell, t); }}>
        {t.state === "running" && <div style={{ padding: "12px 16px 0" }}><div className="bar" style={{ height: 6 }}><div style={{ width: `${t.fraction * 100}%` }} /></div></div>}
        <div style={{ paddingTop: 6 }}>
          {rows.map(([k, v]) => <div key={k} className="set"><div className="lbl">{k}</div><div className="val selectable">{v}</div></div>)}
        </div>
        <div className="hstack" style={{ padding: "8px 16px", flexWrap: "wrap" }}>
          {t.canShow && <button className="btn primary" onClick={() => api.showTransfer(t.id).catch(shell.fail)}>Show in Folder</button>}
          {t.canResume && <button className="btn primary" onClick={() => { api.resume(t.id).catch(shell.fail); }}>Resume</button>}
          {isActive(t) && <button className="btn danger" onClick={() => { api.cancel(t.id).catch(shell.fail); }}>Cancel</button>}
          {t.canDiscard && <button className="btn danger" onClick={discard}>Discard…</button>}
        </div>
      </div>
    </div>
  );
}
