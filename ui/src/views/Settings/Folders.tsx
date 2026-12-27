// The Shared Folders page.

import { FolderSimpleIcon, TrashIcon } from "@phosphor-icons/react";
import { api } from "../../api";
import type { Shell } from "../../App";
import type { Settings } from "../../types";
import { Page, useDraft } from "./Page";

export function Folders({ shell }: { shell: Shell }) {
  const d = useDraft(shell);
  const shares = d.s.shares;
  const add = async () => {
    try {
      const dir = await api.pickFolder();
      if (!dir) return;
      const base = dir.split(/[\\/]/).filter(Boolean).pop() ?? "Shared";
      let name = base;
      for (let n = 2; shares.some((x) => x.name === name); n++) name = `${base} ${n}`;
      d.set("shares", [...shares, { name, path: dir, writable: true }]);
    } catch (e) {
      shell.fail(e);
    }
  };
  const edit = (i: number, patch: Partial<Settings["shares"][number]>) => d.set("shares", shares.map((x, j) => (j === i ? { ...x, ...patch } : x)));
  return (
    <Page shell={shell} title="Shared Folders" edit={d}>
      <div className="hint" style={{ paddingTop: 12 }}>Shared with the account's devices only.</div>
      {shares.length === 0 && <div className="empty">No shared folders.</div>}
      {shares.map((sh, i) => (
        <div key={i} className="prow" style={{ alignItems: "flex-start" }}>
          <span className="set" style={{ padding: 0, minHeight: 0 }}><span className="ico"><FolderSimpleIcon size={18} /></span></span>
          <div className="body vstack" style={{ gap: 6 }}>
            <input value={sh.name} aria-label="Name shown to your other devices" onChange={(e) => edit(i, { name: e.target.value })} />
            <span className="faint mono truncate" title={sh.path}>{sh.path}</span>
            <label className="check faint"><input type="checkbox" checked={sh.writable} onChange={(e) => edit(i, { writable: e.target.checked })} />Writable: the account's other devices may add and change files</label>
          </div>
          <button className="btn round" title="Stop sharing" aria-label={`Stop sharing ${sh.name}`} onClick={() => d.set("shares", shares.filter((_, j) => j !== i))}>
            <TrashIcon size={15} />
          </button>
        </div>
      ))}
      <button className="add-row" onClick={add}><FolderSimpleIcon size={16} />Share a Folder…</button>
    </Page>
  );
}
