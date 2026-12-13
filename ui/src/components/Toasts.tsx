import { ChatCircleIcon, XIcon } from "@phosphor-icons/react";

export interface Toast {
  id: number;
  text: string;
  ok: boolean;
  /** Clicking opens this conversation. */
  chat?: string;
  /** Buttons (e.g. "Remove" on a new-device notice). */
  actions?: { label: string; run: () => void }[];
}

/** Notes in the corner. Errors stay until dismissed; the rest fade. */
export function Toasts({ toasts, open, dismiss }: {
  toasts: Toast[];
  open: (t: Toast) => void;
  dismiss: (t: Toast) => void;
}) {
  return (
    <div className="toasts" role="status" aria-live="polite">
      {toasts.map((t) => (
        <div key={t.id} className={`toast ${t.chat ? "clickable" : ""} ${t.ok ? "" : "error"}`} onClick={() => t.chat && open(t)}>
          {t.chat ? <ChatCircleIcon size={16} color="var(--accent)" /> : <span className={`dot ${t.ok ? "ok" : "danger"}`} />}
          <span className="grow selectable">{t.text}</span>
          {t.actions?.map((a) => (
            <button key={a.label} className="btn" onClick={(e) => { e.stopPropagation(); a.run(); }}>{a.label}</button>
          ))}
          <button className="btn ghost icon" title="Dismiss" aria-label="Dismiss" onClick={(e) => { e.stopPropagation(); dismiss(t); }}>
            <XIcon size={13} />
          </button>
        </div>
      ))}
    </div>
  );
}
