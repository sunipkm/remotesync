import { ArrowDownLeftIcon, ArrowUpRightIcon, XIcon } from "@phosphor-icons/react";
import { api } from "../api";
import type { Shell } from "../App";
import type { Transfer } from "../types";
import { bytes, duration, plural, rate } from "../lib/format";

export function Transfers({ shell }: { shell: Shell }) {
  const { snap } = shell;
  const finished = snap.transfers.some((t) => t.state === "done" || t.state === "failed");
  return (
    <>
      <div className="view-header">
        <h1>Transfers</h1>
        <button className="btn" disabled={!finished} onClick={() => api.clearFinished()}>Clear Finished</button>
      </div>
      <div className="scroll">
        {snap.transfers.length === 0 && <div className="empty">No transfers</div>}
        {snap.transfers.map((t) => <Item key={t.id} t={t} fail={(e) => shell.toast(String(e), false)} />)}
        <details style={{ marginTop: 14 }}>
          <summary className="dim" style={{ cursor: "pointer" }}>Activity</summary>
          <div className="selectable mono dim" style={{ marginTop: 6, display: "flex", flexDirection: "column", gap: 3 }}>
            {snap.log.map((l, i) => <span key={i}>{l}</span>)}
          </div>
        </details>
      </div>
    </>
  );
}

function Item({ t, fail }: { t: Transfer; fail: (e: unknown) => void }) {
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
        <span className="dim">{t.direction === "outgoing" ? "to" : "from"} {t.peer}</span>
        <span className="grow" />
        <span className={`status ${statusClass}`}>{status}</span>
        {t.canShow && (
          <button className="btn ghost" onClick={() => api.showTransfer(t.id).catch(fail)}
            title={t.direction === "incoming" ? "Show where it was saved" : "Show the item that was sent"}>
            Show
          </button>
        )}
        {t.canDiscard && (
          <button className="btn ghost" onClick={() => api.discard(t.id)}
            title="Delete what this transfer received here: new files and folders, and partial files. Files that already existed are kept.">
            Discard
          </button>
        )}
        {t.canResume && (
          <button className="btn" onClick={() => api.resume(t.id)}
            title="Continue: finished files are skipped and partial ones pick up where they stopped">
            Resume
          </button>
        )}
        {(t.state === "waiting" || t.state === "running") && (
          <button className="btn ghost icon" title="Cancel" onClick={() => api.cancel(t.id)}><XIcon size={14} /></button>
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
