import { useState } from "react";
import { ArrowsClockwiseIcon, DotsThreeIcon, PaperPlaneTiltIcon, UserPlusIcon } from "@phosphor-icons/react";
import { api } from "../api";
import type { Shell } from "../App";
import type { Peer, Person, Role } from "../types";
import { AdminBadge, isAdmin } from "../components/AdminBadge";
import { Avatar } from "../components/Avatar";
import { ConnTestButton } from "../components/ConnTest";
import { Menu } from "../components/Menu";
import { TextDialog } from "../components/Modal";
import { bytes, plural } from "../lib/format";

/** "Sends only" / "Receives only" next to a device that can't do both. */
export function RoleBadge({ role }: { role: Role }) {
  if (role === "both") return null;
  return (
    <span className="role-badge" title={role === "sender" ? "Can send files, never receive them" : "Can receive files, never send or be browsed"}>
      {role === "sender" ? "Sends only" : "Receives only"}
    </span>
  );
}

/** My devices (every device signed in to this account) and collaborators
 *  (people who accepted each other). */
export function Devices({ shell }: { shell: Shell }) {
  const { snap } = shell;
  const a = snap.account;
  const [checking, setChecking] = useState(false);
  const [login, setLogin] = useState("");
  const own = snap.peers.filter((p) => !p.contact);
  const collaborators = snap.people.filter((p) => p.id !== a.id);
  const devicesOf = (person: Person) => snap.peers.filter((d) => person.devices.includes(d.id));
  const iSend = snap.me.role !== "receiver";
  const waiting = snap.prompts.filter((p) => shell.later.has(p.id));

  /** Runs an action; true if it worked (failures are reported). */
  const run = async (f: () => Promise<unknown>, done?: string) => {
    try {
      await f();
      if (done) shell.toast(done);
      return true;
    } catch (e) {
      shell.fail(e);
      return false;
    }
  };
  const add = () => {
    const who = login.trim().replace(/^@/, "");
    if (!who) return;
    run(() => api.account.addCollaborator(who), `Invitation sent to @${who}`).then((ok) => { if (ok) setLogin(""); });
  };

  return (
    <>
      <div className="view-header">
        <h1>Devices</h1>
        <button className="btn" disabled={checking} title="See which devices can be reached right now (this also happens every minute)"
          onClick={async () => {
            setChecking(true);
            try {
              const [ok, total] = await api.syncNow();
              shell.toast(total === 0 ? "No other devices yet" : `${ok} of ${plural(total, "device")} reachable`);
            } catch (e) {
              shell.fail(e);
            } finally {
              setChecking(false);
            }
          }}>
          {checking ? <span className="spinner" /> : <ArrowsClockwiseIcon size={15} />}{checking ? "Refreshing…" : "Refresh"}
        </button>
        <button className="btn primary" disabled={!iSend} title={iSend ? undefined : "This device only receives files"}
          onClick={() => shell.pickAndSend()}>
          <PaperPlaneTiltIcon size={15} />Send Files…
        </button>
      </div>
      <div className="scroll">
        {a.status === "offline" && (
          <div className="faint" style={{ margin: "4px 0 8px" }} title={a.detail ?? ""}>
            Can't reach the server. Retrying; devices on this network still work.
          </div>
        )}

        {waiting.length > 0 && <>
          <div className="section">Waiting for you <span>{waiting.length}</span></div>
          {waiting.map((p) => (
            <div key={p.id} className="row">
              <span className="dot warn" />
              <div className="vstack grow">
                <span className="title">{p.peerName} wants to send you files</span>
                <span className="faint truncate">
                  {p.items.slice(0, 2).join(", ")}{p.items.length > 2 ? ` and ${p.items.length - 2} more` : ""} · {plural(p.totalFiles, "file")}, {bytes(p.totalBytes)}
                </span>
              </div>
              <button className="btn primary" onClick={() => shell.reviewPrompt(p.id)}>Review</button>
            </div>
          ))}
        </>}

        <div className="section">My devices <span>{own.length}</span></div>
        {own.length === 0 && (
          <div className="empty">Sign in to RemoteSync on your other computers as @{a.login} and they'll show up here.</div>
        )}
        {own.map((p) => <OwnRow key={p.id} shell={shell} p={p} run={run} />)}

        <div className="section">Collaborators <span>{collaborators.length}</span></div>
        <div className="hstack" style={{ marginBottom: 6 }}>
          <input id="invite-login" value={login} placeholder="GitHub username" style={{ width: 220 }} aria-label="GitHub username to invite"
            onChange={(e) => setLogin(e.target.value)} onKeyDown={(e) => e.key === "Enter" && add()} />
          <button className="btn" disabled={!login.trim()} onClick={add}><UserPlusIcon size={15} />Invite</button>
        </div>
        {a.invitesIn.map((i) => (
          <div key={`in${i.accountId}`} className="row">
            <span className="dot warn" />
            <span className="grow truncate">@{i.login}{isAdmin(a, i.accountId) && <AdminBadge />} wants to collaborate with you</span>
            <button className="btn primary" onClick={() => run(() => api.account.answer(i.accountId, true), `You're now collaborating with @${i.login}`)}>Accept</button>
            <button className="btn" onClick={() => run(() => api.account.answer(i.accountId, false))}>Decline</button>
            {!isAdmin(a, i.accountId) && <Menu label={`More for @${i.login}`} button={<DotsThreeIcon size={18} />} items={[{
              label: "Block", danger: true,
              onClick: async () => {
                if (await api.confirm(`Invitations from @${i.login} will be ignored from now on. They won't be told.`, `Block @${i.login}?`, "Block"))
                  run(() => api.account.block(i.accountId), `Blocked @${i.login}`);
              },
            }]} />}
          </div>
        ))}
        {a.invitesOut.map((i) => (
          <div key={`out${i.accountId}`} className="row">
            <span className="dot" />
            <span className="grow faint truncate">Invited @{i.login}{isAdmin(a, i.accountId) && <AdminBadge />}: waiting for them to accept</span>
          </div>
        ))}
        {collaborators.length === 0 && a.invitesIn.length === 0 && a.invitesOut.length === 0 && (
          <div className="empty">Invite people by their GitHub username to chat and share files with them.</div>
        )}
        {collaborators.map((person) => {
          const devices = devicesOf(person);
          const online = devices.filter((d) => d.online);
          const accountId = Number(person.id);
          return (
            <div key={person.id} className="row">
              <Avatar id={person.id} login={person.name} online={online.length > 0} size={32} />
              <div className="vstack grow">
                <span className="title">@{person.name}{isAdmin(a, accountId) && <AdminBadge />}</span>
                <span className="faint truncate">
                  {online.length ? `Online on ${online.map((d) => d.name).join(", ")}` : "Offline"}
                  {" · "}{plural(devices.length, "device")}
                </span>
              </div>
              <button className="btn" disabled={!devices.length || !iSend} title={iSend ? undefined : "This device only receives files"}
                onClick={() => shell.pickAndSend({ person: person.id })}>Send…</button>
              <button className="btn" disabled={!devices.length} onClick={() => shell.openChat(`person:${person.id}`)}>Chat</button>
              <Menu label={`More for @${person.name}`} button={<DotsThreeIcon size={18} />} items={[{
                label: "Remove Collaborator", danger: true,
                onClick: async () => {
                  if (await api.confirm(`You and @${person.name} will no longer be able to message each other or send files.`, `Remove @${person.name}?`, "Remove"))
                    run(() => api.account.removeCollaborator(accountId), `Removed @${person.name}`);
                },
              }, ...(isAdmin(a, accountId) ? [] : [{
                label: "Block", danger: true,
                onClick: async () => {
                  if (await api.confirm(`You and @${person.name} will no longer be able to message each other or send files, and their invitations will be ignored. They won't be told.`, `Block @${person.name}?`, "Block"))
                    run(() => api.account.block(accountId), `Blocked @${person.name}`);
                },
              }])]} />
            </div>
          );
        })}
        {a.blocked.length > 0 && (
          <>
            <div className="section">Blocked <span>{a.blocked.length}</span></div>
            {a.blocked.map((b) => (
              <div key={`b${b.accountId}`} className="row">
                <span className="dot" />
                <span className="grow faint truncate">@{b.login}</span>
                <button className="btn" onClick={() => run(() => api.account.unblock(b.accountId), `Unblocked @${b.login}`)}>Unblock</button>
              </div>
            ))}
          </>
        )}
      </div>
    </>
  );
}

function OwnRow({ shell, p, run }: { shell: Shell; p: Peer; run: (f: () => Promise<unknown>, done?: string) => Promise<boolean> }) {
  const [renaming, setRenaming] = useState(false);
  const where = p.lan ? "On this network" : p.online ? "Online" : "Offline";
  const me = shell.snap.me.role;
  // Files only go from a device that sends to one that receives.
  const canSend = me !== "receiver" && p.role !== "sender";
  const canBrowse = me !== "sender" && p.role !== "receiver";
  const why = (dir: "send" | "browse") =>
    dir === "send"
      ? me === "receiver" ? "This device only receives files" : p.role === "sender" ? `${p.name} only sends files` : undefined
      : me === "sender" ? "This device only sends files" : p.role === "receiver" ? `${p.name} can't be browsed: it only receives files` : undefined;
  const key = p.key;
  return (
    <div className="row">
      <span className={`dot ${p.online ? "ok" : ""}`} />
      <div className="vstack grow">
        <span className="title">{p.name}<RoleBadge role={p.role} /></span>
        <span className="faint">{where} · {p.shortId}</span>
      </div>
      <button className="btn" disabled={!canSend} title={why("send")} onClick={() => shell.pickAndSend({ device: p.id })}>Send…</button>
      <button className="btn" disabled={!canBrowse} title={why("browse")} onClick={() => shell.browse(p.id)}>Browse</button>
      <ConnTestButton shell={shell} p={p} />
      {key && (
        <Menu label={`More for ${p.name}`} button={<DotsThreeIcon size={18} />} items={[
          { label: "Rename…", onClick: () => setRenaming(true) },
          {
            label: "Remove from Account", danger: true,
            onClick: async () => {
              if (await api.confirm(`${p.name} will be signed out and lose access to your other devices.`, `Remove ${p.name}?`, "Remove"))
                run(() => api.account.remove(key), `Removed ${p.name}`);
            },
          },
        ]} />
      )}
      {renaming && key && (
        <TextDialog title={`Rename ${p.name}`} label="Name" initial={p.name} okLabel="Rename"
          validate={(t) => (t.length > 64 ? "64 characters at most" : null)}
          onClose={() => setRenaming(false)}
          onOk={(name) => { setRenaming(false); if (name !== p.name) run(() => api.account.rename(key, name), `Renamed to ${name}`); }} />
      )}
    </div>
  );
}
