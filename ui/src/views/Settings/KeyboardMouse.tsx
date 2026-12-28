// The Keyboard and Mouse page.

import { Fragment, useState } from "react";
import { DotsThreeIcon } from "@phosphor-icons/react";
import { api, isMac } from "../../api";
import type { Shell } from "../../App";
import type { Desk } from "../../types";
import { Switch } from "../../components/Bits";
import { ScreenLayout, deskLabel } from "../../components/ScreenLayout";
import { TextDialog } from "../../components/Modal";
import { Menu } from "../../components/Menu";
import { Page, Row } from "./Page";

/** New Desk…: an empty desk, named, then arranged in the Arrange window. */
function NewDesk({ shell }: { shell: Shell }) {
  const [open, setOpen] = useState(false);
  const desks = shell.snap.keyboardMouse.desks ?? [];
  const taken = (name: string) =>
    desks.some((d) => d.name.toLowerCase() === name.toLowerCase()) ? "A desk with this name exists" : null;
  return (
    <>
      <button className="btn" onClick={() => setOpen(true)}>New Desk…</button>
      {open && (
        <TextDialog title="New Desk" label="Name" initial="" okLabel="Create" validate={taken}
          onOk={(t) => { setOpen(false); api.newDesk(t).then((id) => api.openArrangeWindow(id)).catch(shell.fail); }}
          onClose={() => setOpen(false)} />
      )}
    </>
  );
}

/** The desks: each one's state, and choosing, naming and deleting them
 *  (on all of a desk's devices). */
function Desks({ shell }: { shell: Shell }) {
  const desks = shell.snap.keyboardMouse.desks ?? [];
  const [dialog, setDialog] = useState<{ kind: "rename"; desk: Desk } | null>(null);
  const label = (d: Desk) => deskLabel(d, shell.snap.peers);
  /** Why the desk cannot be used during a remote desktop session. */
  const inSession = (d: Desk) => d.session
    ? `Not available while a remote desktop session with ${shell.snap.peers.find((p) => p.id === d.session)?.name ?? "one of its devices"} is open.`
    : null;
  const taken = (name: string, except?: string) =>
    desks.some((d) => d.id !== except && d.name.toLowerCase() === name.toLowerCase()) ? "A desk with this name exists" : null;
  if (!desks.length) return null;
  const remove = async (d: Desk) => {
    if (await api.confirm(`${label(d)} is deleted on all its devices.`, "Delete Desk?", "Delete")) {
      api.deleteDesk(d.id).catch(shell.fail);
    }
  };
  return (
    <>
      <div className="sect">Desks</div>
      {shell.snap.keyboardMouse.desksDisconnected && (
        <div className="hint">Disconnected until a device of another desk connects or the network changes.</div>
      )}
      {desks.map((d) => (
        <Fragment key={d.id}>
        <div className="set">
          <div className="lbl truncate">{label(d)}</div>
          <div className="desk-actions">
            {d.active
              ? <>
                  <span className="desk-tag">In Use</span>
                  <button className="btn small" onClick={() => api.disconnectDesks().catch(shell.fail)}>Disconnect</button>
                </>
              : <button className="btn small" disabled={!d.available} title={d.available ? undefined : inSession(d) ?? "Not all of its devices are reachable"}
                  onClick={() => api.useDesk(d.id).catch(shell.fail)}>Use</button>}
            <Menu label={`More for ${label(d)}`} button={<DotsThreeIcon size={18} />} items={[
              { label: "Arrange…", onClick: () => api.openArrangeWindow(d.id).catch(shell.fail) },
              { label: "Rename…", onClick: () => setDialog({ kind: "rename", desk: d }) },
              { label: "Delete", onClick: () => { remove(d); }, danger: true },
            ]} />
          </div>
        </div>
        {inSession(d) && <div className="hint">{inSession(d)}</div>}
        </Fragment>
      ))}
      {dialog?.kind === "rename" && (
        <TextDialog title="Rename Desk" label="Name" initial={dialog.desk.name} okLabel="Rename"
          validate={(t) => taken(t, dialog.desk.id)}
          onOk={(t) => { const id = dialog.desk.id; setDialog(null); api.renameDesk(id, t).catch(shell.fail); }}
          onClose={() => setDialog(null)} />
      )}
    </>
  );
}

/** Keyboard and mouse sharing: whether others may use this computer, and
 *  how scrolling goes to them. Where each device is: on its own page. */
export function KeyboardMouse({ shell }: { shell: Shell }) {
  const km = shell.snap.keyboardMouse;
  const st = km.status;
  const set = (allow: boolean, mouse: boolean, trackpad: boolean) => api.setKeyboardMouse(allow, mouse, trackpad).catch(shell.fail);
  return (
    <Page shell={shell} title="Keyboard and Mouse">
      {st.unavailable && <div className="hint">{st.unavailable}</div>}
      {!st.unavailable && (
        <ScreenLayout snap={shell.snap} fail={shell.fail} popOut={() => api.openArrangeWindow().catch(shell.fail)}
          actions={<NewDesk shell={shell} />} readOnly />
      )}
      {!st.unavailable && <Desks shell={shell} />}
      <Row label="Allow control from the account's devices" hint={st.controlledBy ? "Changeable only on this computer." : undefined}>
        <Switch on={km.allowControl} disabled={!!st.controlledBy} label="Allow control from the account's devices"
          set={(v) => set(v, km.naturalScrollingMouse, km.naturalScrollingTrackpad)} />
      </Row>
      <Row label="Keep screens on while this desk is in use">
        <Switch on={km.keepScreensOn ?? true} set={(v) => api.setKeepScreensOn(v).catch(shell.fail)} label="Keep screens on while this desk is in use" />
      </Row>
      <div className="sect">Natural Scrolling on Other Devices</div>
      <Row label="Mouse">
        <Switch on={km.naturalScrollingMouse} set={(v) => set(km.allowControl, v, km.naturalScrollingTrackpad)} label="Natural scrolling, mouse" />
      </Row>
      <Row label="Trackpad" hint={isMac ? undefined : /Win/.test(navigator.platform) ? "Functions as mouse." : "Functions as mouse."}>
        <Switch on={km.naturalScrollingTrackpad} set={(v) => set(km.allowControl, km.naturalScrollingMouse, v)} label="Natural scrolling, trackpad" />
      </Row>
      {!st.unavailable && (!st.canCapture || !st.canInject) && (
        <Row label="Permission" hint={!st.canCapture
          ? (isMac ? "Requires Accessibility and Input Monitoring, and a restart of RemoteSync." : "Permits RemoteSync to capture input. Requested once.")
          : (isMac ? "Requires Accessibility, and a restart of RemoteSync." : "Permits RemoteSync to control this computer. Requested once.")}>
          <button className="btn" onClick={() => api.requestInputAccess().catch(shell.fail)}>Allow…</button>
        </Row>
      )}
    </Page>
  );
}
