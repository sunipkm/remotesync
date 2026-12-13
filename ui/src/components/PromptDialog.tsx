import { useState } from "react";
import { FolderSimpleIcon } from "@phosphor-icons/react";
import { api } from "../api";
import type { Prompt } from "../types";
import { bytes, plural } from "../lib/format";
import { Modal } from "./Modal";

/** Files a collaborator offers. Shown on all of this account's devices;
 *  the first to accept takes them and the others' dialogs close. "Later"
 *  (or Escape) puts it aside: it stays under Devices until answered. */
export function PromptDialog({ prompt, later, fail }: { prompt: Prompt; later: () => void; fail: (e: unknown) => void }) {
  const [dest, setDest] = useState(prompt.defaultDest);
  const [busy, setBusy] = useState(false);
  const answer = async (accept: boolean) => {
    setBusy(true);
    try {
      await api.answer(prompt.id, accept, accept ? dest : null);
    } catch (e) {
      fail(e);
      setBusy(false);
    }
  };

  return (
    <Modal onClose={later} width={460}>
      <h2>{prompt.peerName} wants to send you files</h2>
      <div className="body" style={{ maxHeight: 150, marginTop: 6 }}>
        {prompt.items.map((it) => <div key={it} className="truncate" style={{ minHeight: 22 }} title={it}>{it}</div>)}
      </div>
      <div className="dim">{plural(prompt.totalFiles, "file")} · {bytes(prompt.totalBytes)}</div>
      <div className="section">Save to</div>
      <div className="hstack">
        <FolderSimpleIcon size={16} color="var(--accent)" />
        <span className="grow truncate" title={dest}>{dest}</span>
        <button className="btn" disabled={busy}
          onClick={async () => { try { const d = await api.pickFolder(dest); if (d) setDest(d); } catch (e) { fail(e); } }}>Change…</button>
      </div>
      <div className="actions">
        <button className="btn" style={{ marginRight: "auto" }} disabled={busy} onClick={later}
          title="Decide later: it waits under Devices">Later</button>
        <button className="btn" disabled={busy} onClick={() => answer(false)}>Decline</button>
        <button className="btn primary" disabled={busy} onClick={() => answer(true)}>Accept</button>
      </div>
    </Modal>
  );
}
