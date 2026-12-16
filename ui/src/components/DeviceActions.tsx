// The ⋯ on a device: what can be done with it, as buttons to tap.

import { useState } from "react";
import { FolderSimpleIcon, PencilSimpleIcon, ProhibitIcon, PulseIcon } from "@phosphor-icons/react";
import { api } from "../api";
import type { Shell } from "../App";
import type { Peer } from "../types";
import { DevIcon, RoleBadge } from "./Bits";
import { ConnTestSheet, DeviceStatus, useConnTest } from "./ConnTest";
import { Modal, TextDialog } from "./Modal";
import { granted } from "../lib/caps";

/** Whether this device may browse `p` (it gives files out, this one takes them). */
/** A device with capabilities: what it gives this one (its Accept). */
const grant = (shell: Shell, p: Peer) => granted(p.caps!, p.person, shell.snap.account.id);
export const canBrowse = (shell: Shell, p: Peer) => p.caps
  ? !!grant(shell, p)?.browse && !!grant(shell, p)?.send && shell.snap.me.role !== "sender"
  : !p.contact && shell.snap.me.role !== "sender" && p.role !== "receiver";
/** Whether this device may send to `p`. */
export const canSendTo = (shell: Shell, p: Peer) => p.caps
  ? !!grant(shell, p)?.receive && shell.snap.me.role !== "receiver"
  : shell.snap.me.role !== "receiver" && p.role !== "sender";

export function DeviceActions({ shell, p, close }: { shell: Shell; p: Peer; close: () => void }) {
  const [renaming, setRenaming] = useState(false);
  const test = useConnTest(shell, p);
  const key = p.key;
  const run = async (f: () => Promise<unknown>, done: string) => {
    try { await f(); shell.toast(done); } catch (e) { shell.fail(e); }
  };
  if (renaming && key) {
    return (
      <TextDialog title={`Rename ${p.name}`} label="Name" initial={p.name} okLabel="Rename"
        validate={(t) => (t.length > 64 ? "64 characters at most" : null)}
        onClose={close}
        onOk={(name) => { close(); if (name !== p.name) run(() => api.account.rename(key, name), `Renamed to ${name}`); }} />
    );
  }
  if (test.result) return <ConnTestSheet t={test.result} again={null} close={close} />;
  return (
    <Modal onClose={close} sheet>
      <div className="hstack" style={{ gap: 12, marginBottom: 6 }}>
        <DevIcon p={p} size={40} />
        <div className="vstack">
          <span className="hstack" style={{ gap: 6, fontWeight: 600, fontSize: 15 }}>{p.name}{!p.caps && <RoleBadge role={p.role} />}</span>
          <span className="faint"><DeviceStatus p={p} /></span>
        </div>
      </div>
      {key && <button className="btn block" onClick={() => setRenaming(true)}><PencilSimpleIcon size={17} />Rename</button>}
      {canBrowse(shell, p) && (
        <button className="btn block" onClick={() => { close(); shell.browse(p.id); }}><FolderSimpleIcon size={17} />Browse</button>
      )}
      <button className="btn block" disabled={!p.online || test.running || test.left > 0} onClick={test.run}>
        {test.running ? <span className="spinner" /> : <PulseIcon size={17} />}
        {test.running ? "Testing…" : test.left > 0 ? `Test Connection (${test.left} s)` : "Test Connection"}
      </button>
      {key && (
        <button className="btn block danger" onClick={async () => {
          if (await api.confirm(`${p.name} will be signed out and lose access to your other devices.`, `Remove ${p.name}?`, "Remove")) {
            close();
            run(() => api.account.remove(key), `Removed ${p.name}`);
          }
        }}><ProhibitIcon size={17} />Remove from My Devices</button>
      )}
      <button className="btn big" style={{ marginTop: 4 }} onClick={close}>Cancel</button>
    </Modal>
  );
}
