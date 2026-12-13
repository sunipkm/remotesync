import { ArrowDownLeftIcon, ArrowUpRightIcon, XIcon } from "@phosphor-icons/react";
import { api } from "../api";
import type { Shell } from "../App";
import type { Transfer } from "../types";
import { bytes, duration, plural, rate } from "../lib/format";
import { useStored } from "../lib/prefs";

type View = "time" | "device";
type Order = "newest" | "oldest";

export function Transfers({ shell }: { shell: Shell }) {
  const { snap } = shell;
  const [view, setView] = useStored<View>("transfers.view", "time");
  const [order, setOrder] = useStored<Order>("transfers.order", "newest");
  const finished = snap.transfers.some((t) => t.state === "done" || t.state === "failed");
  const fail = shell.fail;

  // Start time, then ID (creation order) for ties.
  const sorted = [...snap.transfers].sort((a, b) => a.startedMs - b.startedMs || a.id - b.id);
  if (order === "newest") sorted.reverse();
  // By device (its ID: names can repeat or change): groups in the same
  // order as their newest/oldest transfer, titled with its latest name.
  const groups: [string, string, Transfer[]][] = [];
  if (view === "device") {
    const at = new Map<string, Transfer[]>();
    for (const t of sorted) {
      const key = t.peerId ?? `name:${t.peer}`;
      if (!at.has(key)) { at.set(key, []); groups.push([key, t.peer, at.get(key)!]); }
      at.get(key)!.push(t);
    }
  }

  return (
    <>
      <div className="view-header">
        <h1>Transfers</h1>
        <div className="segmented" role="group" aria-label="Group">
          <button className={view === "time" ? "active" : ""} onClick={() => setView("time")}>By time</button>
          <button className={view === "device" ? "active" : ""} onClick={() => setView("device")}>By device</button>
        </div>
        <div className="segmented" role="group" aria-label="Order">
          <button className={order === "newest" ? "active" : ""} onClick={() => setOrder("newest")}>Newest first</button>
          <button className={order === "oldest" ? "active" : ""} onClick={() => setOrder("oldest")}>Oldest first</button>
        </div>
        <button className="btn" disabled={!finished} title="Remove finished and stopped transfers from this list"
          onClick={() => { api.clearFinished().catch(fail); }}>Clear Finished</button>
      </div>
      <div className="scroll">
        {snap.transfers.length === 0 && <div className="empty">No transfers yet. Files you send and receive show up here.</div>}
        {view === "time"
          ? sorted.map((t) => <Item key={t.id} t={t} shell={shell} />)
          : groups.map(([key, name, ts]) => (
            <div key={key}>
              <div className="section">{name} <span>{ts.length}</span></div>
              {ts.map((t) => <Item key={t.id} t={t} shell={shell} showPeer={false} />)}
            </div>
          ))}
        <details style={{ marginTop: 14 }}>
          <summary className="dim" style={{ cursor: "pointer" }}>Activity log</summary>
          <div className="selectable mono dim" style={{ marginTop: 6, display: "flex", flexDirection: "column", gap: 3 }}>
            {snap.log.map((l, i) => <span key={i}>{l}</span>)}
          </div>
        </details>
      </div>
    </>
  );
}

/** "14:05" today, else "Dec 11, 14:05". */
function started(ms: number): string {
  const d = new Date(ms);
  const hm = d.toLocaleTimeString([], { hour: "2-digit", minute: "2-digit" });
  return d.toDateString() === new Date().toDateString()
    ? hm
    : `${d.toLocaleDateString([], { month: "short", day: "numeric" })}, ${hm}`;
}

function Item({ t, shell, showPeer = true }: { t: Transfer; shell: Shell; showPeer?: boolean }) {
  const fail = shell.fail;
  const discard = async () => {
    const ok = await api.confirm(
      "The files and folders this transfer created here, and any partly received files, will be deleted. Files that were already here are kept.",
      `Discard ${t.label}?`,
      "Discard",
    );
    if (!ok) return;
    try {
      const n = await api.discard(t.id);
      shell.toast(n ? `Deleted ${plural(n, "item")}` : "Nothing to delete");
    } catch (e) {
      fail(e);
    }
  };
  const Icon = t.direction === "outgoing" ? ArrowUpRightIcon : ArrowDownLeftIcon;
  const kind = t.transport ? ` · ${t.transport}` : "";
  const failedFiles = t.summary?.filesFailed ?? 0;
  const [status, statusClass] =
    t.state === "waiting" ? ["Waiting", "dim"]
    : t.state === "running" ? [`${Math.round(t.fraction * 100)}%`, ""]
    : t.state === "done" ? (failedFiles ? [`${failedFiles} failed`, "warn"] : ["Done", "ok"])
    : ["Stopped", "danger"];
  const barClass = t.state === "done" ? (failedFiles ? "warn" : "ok") : t.state === "failed" ? "danger" : "";
  const fraction = t.state === "done" ? 1 : t.state === "waiting" ? 0 : t.fraction;

  let detail = "";
  if (t.state === "running") {
    detail = `${bytes(t.doneBytes)} of ${bytes(t.totalBytes)}`;
    if (t.rate) detail += ` · ${rate(t.rate)}`;
    if (t.etaSecs != null) detail += ` · ${duration(t.etaSecs)} left`;
    detail += ` · ${t.doneFiles}/${t.totalFiles} files${kind}`;
  } else if (t.state === "done" && t.summary) {
    const s = t.summary;
    detail = `${s.filesTransferred} of ${plural(s.filesTotal, "file")} updated · ${bytes(s.bytesSent)} transferred`;
    if (t.elapsedSecs != null) detail += ` in ${duration(t.elapsedSecs)}`;
    if (t.averageRate && s.bytesLogical > 0) detail += ` · avg ${rate(t.averageRate)}`;
    if (s.deleted) detail += ` · ${s.deleted} deleted`;
    detail += kind;
  }

  return (
    <div className="transfer">
      <div className="head">
        <Icon size={15} color="var(--dim)" />
        <span className="label truncate">{t.label}</span>
        <span className="dim">
          {showPeer ? `${t.direction === "outgoing" ? "to" : "from"} ${t.peer} · ` : `${t.direction === "outgoing" ? "sent" : "received"} · `}
          {started(t.startedMs)}
        </span>
        <span className="grow" />
        <span className={`status ${statusClass}`}>{status}</span>
        {t.canShow && (
          <button className="btn ghost" onClick={() => api.showTransfer(t.id).catch(fail)}
            title={t.direction === "incoming" ? "Show where it was saved" : "Show the item that was sent"}>
            Show
          </button>
        )}
        {t.canDiscard && (
          <button className="btn ghost" onClick={discard}
            title="Delete what this transfer received here: new files and folders, and partial files">
            Discard…
          </button>
        )}
        {t.canResume && (
          <button className="btn" onClick={() => { api.resume(t.id).catch(fail); }}
            title="Continue: finished files are skipped and partial ones pick up where they stopped">
            Resume
          </button>
        )}
        {(t.state === "waiting" || t.state === "running") && (
          <button className="btn ghost icon" title="Cancel" aria-label="Cancel" onClick={() => { api.cancel(t.id).catch(fail); }}><XIcon size={14} /></button>
        )}
      </div>
      <div className={`bar ${barClass}`}><div style={{ width: `${fraction * 100}%` }} /></div>
      {t.state === "waiting" && <span className="faint">{t.message}</span>}
      {t.state === "running" && (
        <div className="hstack faint"><span>{detail}</span><span className="grow" /><span className="truncate">{t.current}</span></div>
      )}
      {t.state === "done" && <span className="faint">{detail}</span>}
      {t.state === "failed" && <span className="danger" style={{ fontSize: 11.5 }}>{t.message}</span>}
    </div>
  );
}
