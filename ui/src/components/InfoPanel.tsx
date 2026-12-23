// ⓘ on a conversation: who it is, their devices, the files shared in it,
// and what can be done (as buttons). A third column when the window has
// room, else a card over it.

import { useEffect, useState } from "react";
import { CaretRightIcon, FileTextIcon, FolderSimpleIcon, PaperPlaneTiltIcon, ProhibitIcon, PushPinIcon, XIcon } from "@phosphor-icons/react";
import { api } from "../api";
import type { Shell } from "../App";
import type { Message } from "../types";
import type { Convo } from "../lib/convos";
import { bytes, plural } from "../lib/format";
import { AdminBadge, isAdmin, isOwner } from "./AdminBadge";
import { Avatar } from "./Avatar";
import { DevIcon, RoleBadge } from "./Bits";
import { ConnTestButton, DeviceStatus } from "./ConnTest";
import { canBrowse, canSendTo } from "./DeviceActions";

export function InfoPanel({ shell, convo, close }: { shell: Shell; convo: Convo; close: () => void }) {
  const { snap } = shell;
  const a = snap.account;
  const own = convo.person?.id === a.id;
  const lone = !convo.person;
  const accountId = convo.person ? Number(convo.person.id) : null;
  const admin = accountId !== null && isAdmin(a, accountId);
  const owner = accountId !== null && isOwner(a, accountId);
  const contact = a.contacts.find((c) => c.accountId === accountId);
  const [files, setFiles] = useState<Message[]>([]);
  useEffect(() => {
    api.messages(convo.key)
      .then((m) => setFiles(m.filter((x) => x.file?.available).reverse()))
      .catch(() => setFiles([]));
  }, [convo.key, snap]);

  const sendable = convo.devices.some((d) => canSendTo(shell, d));
  const browsable = convo.devices.filter((d) => canBrowse(shell, d));
  const pinned = shell.isPinned(convo.key);
  const run = async (f: () => Promise<unknown>, done: string) => {
    try { await f(); shell.toast(done); } catch (e) { shell.fail(e); }
  };
  const target = convo.person ? { person: convo.person.id } : { device: convo.devices[0].id };
  const subtitle = own ? `@${a.login} · ${plural(convo.devices.length + 1, "device")}`
    : lone ? (convo.devices[0].role === "both" ? "Device" : "Device · " + (convo.devices[0].role === "sender" ? "sends only" : "receives only"))
    : (convo.person?.displayName ? `@${convo.person.name} · ` : "")
      + (owner ? "Server owner" : admin ? `Admin · ${plural(convo.devices.length, "device")}` : `${plural(convo.devices.length, "device")}`);

  return (
    <div className="vstack" style={{ flex: 1, minHeight: 0, gap: 0 }}>
      <div className="pane-head" style={{ height: 52 }}>
        <h2>Info</h2>
        <button className="btn round" title="Close" aria-label="Close" onClick={close}><XIcon size={16} /></button>
      </div>
      <div className="info-scroll">
        <div className="hero">
          {convo.person
            ? <Avatar id={convo.person.id} login={convo.person.name} size={72} />
            : <DevIcon p={convo.devices[0]} size={72} server />}
          <div className="nm">{convo.name}{!own && admin && <AdminBadge />}{lone && <RoleBadge role={convo.devices[0].role} />}</div>
          <div className="faint">{subtitle}</div>
          <div className="pill-acts">
            <button className="pill-act" disabled={!sendable} onClick={() => shell.pickAndSend(target)}><PaperPlaneTiltIcon size={18} />Send</button>
            {(own || lone) && (
              <button className="pill-act" disabled={!browsable.length} onClick={() => shell.browse((browsable.find((d) => d.online) ?? browsable[0]).id)}>
                <FolderSimpleIcon size={18} />Browse
              </button>
            )}
            {!own && (
              <button className="pill-act" onClick={() => shell.togglePin(convo.key)}><PushPinIcon size={18} weight={pinned ? "fill" : "regular"} />{pinned ? "Pinned" : "Pin"}</button>
            )}
          </div>
        </div>

        {contact?.org && (
          <div className="org-note">
            <div className="hint">Through {contact.org}, without an invitation: this ends if you no longer share an organization.</div>
            <button className="btn small" onClick={() => run(() => api.account.addCollaborator(contact.login), `@${contact.login} stays a collaborator`)}>Keep as Collaborator</button>
          </div>
        )}

        {!lone && <>
          <div className="sect">Devices · {convo.devices.length + (own ? 1 : 0)}</div>
          {own && (
            <div className="prow">
              <DevIcon p={{ online: true, name: snap.me.name }} size={34} />
              <div className="body">
                <div className="t"><span className="nm">{snap.me.name}</span><span className="faint">· this device</span><RoleBadge role={snap.me.role} /></div>
                <div className="s">{snap.me.shortId}</div>
              </div>
            </div>
          )}
          {convo.devices.map((d) => (
            // Your own device opens its page, which holds everything that
            // can be done with it.
            <div key={d.id} className={`prow ${own ? "clickable" : ""}`} onClick={own ? () => shell.open({ kind: "device", id: d.id }) : undefined}>
              <DevIcon p={d} size={34} />
              <div className="body">
                <div className="t"><span className="nm">{d.name}</span><RoleBadge role={d.role} /></div>
                <div className="s"><DeviceStatus p={d} /></div>
              </div>
              <div className="acts-r" onClick={(e) => e.stopPropagation()}>
                {d.online && <ConnTestButton shell={shell} p={d} />}
              </div>
              {own && <CaretRightIcon size={15} color="var(--faint)" />}
            </div>
          ))}
        </>}

        {lone && (
          <>
            <div className="sect">Device</div>
            <div className="set"><div className="lbl">Status</div><div className="val"><DeviceStatus p={convo.devices[0]} /></div></div>
            <div className="set"><div className="lbl">Device ID</div><div className="val mono selectable">{convo.devices[0].shortId}</div></div>
            {convo.devices[0].online && <div className="set"><div className="lbl">Connection</div><div className="val"><ConnTestButton shell={shell} p={convo.devices[0]} /></div></div>}
          </>
        )}

        {files.length > 0 && <>
          <div className="sect">Shared files · {files.length}</div>
          {files.slice(0, 4).map((m) => (
            <div key={m.id} className="prow clickable" title="Open" onClick={() => api.openFile(m.device, m.id).catch(shell.fail)}>
              <FileTextIcon size={17} color="var(--dim)" />
              <div className="body"><div className="t"><span className="nm">{m.file!.name}</span></div></div>
              <span className="faint">{bytes(m.file!.size)}</span>
            </div>
          ))}
        </>}
      </div>

      {!own && !lone && accountId !== null && (
        <div className="actions-foot">
          {!owner && (
            <button className="btn danger" onClick={async () => {
              if (await api.confirm(`You and ${convo.name} will no longer be able to message each other or send files, and their invitations will be ignored. They won't be told.`, `Block ${convo.name}?`, "Block")) {
                close();
                run(() => api.account.block(accountId), `Blocked ${convo.name}`);
              }
            }}><ProhibitIcon size={16} />Block</button>
          )}
          <button className="btn danger" onClick={async () => {
            if (await api.confirm(`You and ${convo.name} will no longer be able to message each other or send files.`, `Remove ${convo.name}?`, "Remove")) {
              close();
              run(() => api.account.removeCollaborator(accountId), `Removed ${convo.name}`);
            }
          }}>Remove</button>
        </div>
      )}
      {lone && convo.devices[0].key && (
        <div className="actions-foot">
          <button className="btn danger" onClick={async () => {
            const d = convo.devices[0];
            if (d.key && await api.confirm(`${d.name} will be signed out and lose access to your other devices.`, `Remove ${d.name}?`, "Remove")) {
              close();
              run(() => api.account.remove(d.key!), `Removed ${d.name}`);
            }
          }}>Remove from My Devices</button>
        </div>
      )}
    </div>
  );
}
