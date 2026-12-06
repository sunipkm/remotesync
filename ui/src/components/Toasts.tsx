import { ChatCircleIcon } from "@phosphor-icons/react";

export interface Toast {
  id: number;
  text: string;
  ok: boolean;
  /** Clicking opens this conversation. */
  chat?: string;
}

export function Toasts({ toasts, open }: { toasts: Toast[]; open: (t: Toast) => void }) {
  return (
    <div className="toasts">
      {toasts.map((t) => (
        <div key={t.id} className={`toast ${t.chat ? "clickable" : ""}`} onClick={() => t.chat && open(t)}>
          {t.chat ? <ChatCircleIcon size={16} color="var(--accent)" /> : <span className={`dot ${t.ok ? "ok" : ""}`} style={t.ok ? {} : { background: "var(--danger)" }} />}
          <span>{t.text}</span>
        </div>
      ))}
    </div>
  );
}
