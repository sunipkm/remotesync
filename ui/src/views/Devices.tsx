import { useState } from "react";
import { ArrowsClockwiseIcon, DotsThreeIcon, PaperPlaneTiltIcon, UserPlusIcon } from "@phosphor-icons/react";
import { api } from "../api";
import type { Shell } from "../App";
import type { Peer, Person } from "../types";
import { AdminBadge, isAdmin } from "../components/AdminBadge";
import { ConnTestButton } from "../components/ConnTest";
import { Menu } from "../components/Menu";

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

  const run = async (f: () => Promise<unknown>, done?: string) => {
    try {
      await f();
      if (done) shell.toast(done);
    } catch (e) {
      shell.toast(String(e), false);
    }
  };
  const add = () => {
    const who = login.trim().replace(/^@/, "");
    if (!who) return;
    run(() => api.account.addCollaborator(who), `Asked @${who} to collaborate`).then(() => setLogin(""));
  };

  return (
    <>
      <div className="view-header">
        <h1>Devices</h1>
        <button className="btn" disabled={checking} title="Check which devices are reachable now (runs every minute anyway)"
          onClick={async () => {
            setChecking(true);
            try {
              const [ok, total] = await api.syncNow();
              shell.toast(`${ok} of ${total} devices reachable`);
            } catch (e) {
              shell.toast(String(e), false);
            } finally {
              setChecking(false);
            }
          }}>
          <ArrowsClockwiseIcon size={15} />{checking ? "Checking…" : "Check"}
        </button>
        <button className="btn primary" onClick={() => shell.pickAndSend()}>
          <PaperPlaneTiltIcon size={15} />Send Files…
        </button>
      </div>
      <div className="scroll">
        {a.status === "offline" && (
          <div className="faint" style={{ margin: "4px 0 8px" }} title={a.detail ?? ""}>
            Server unreachable, retrying. Devices on this network still work.
          </div>
        )}

        <div className="section">My devices <span>{own.length}</span></div>
        {own.length === 0 && (
          <div className="empty">Sign in on your other computers with @{a.login} to use them from here.</div>
        )}
        {own.map((p) => <OwnRow key={p.id} shell={shell} p={p} run={run} />)}

        <div className="section">Collaborators <span>{collaborators.length}</span></div>
        <div className="hstack" style={{ marginBottom: 6 }}>
          <input value={login} placeholder="GitHub username" style={{ width: 220 }}
            onChange={(e) => setLogin(e.target.value)} onKeyDown={(e) => e.key === "Enter" && add()} />
          <button className="btn" disabled={!login.trim()} onClick={add}><UserPlusIcon size={15} />Add Collaborator</button>
        </div>
        {a.invitesIn.map((i) => (
          <div key={`in${i.accountId}`} className="row">
            <span className="dot warn" />
            <span className="grow">@{i.login}{isAdmin(a, i.accountId) && <AdminBadge />} wants to collaborate</span>
            <button className="btn primary" onClick={() => run(() => api.account.answer(i.accountId, true))}>Accept</button>
            <button className="btn" onClick={() => run(() => api.account.answer(i.accountId, false))}>Decline</button>
            {!isAdmin(a, i.accountId) && <Menu button={<DotsThreeIcon size={18} />} items={[{
              label: "Block", danger: true,
              onClick: async () => {
                if (await api.confirm(`Requests from @${i.login} will be dropped from now on. They aren't told.`, `Block @${i.login}?`, "Block"))
                  run(() => api.account.block(i.accountId));
              },
            }]} />}
          </div>
        ))}
        {a.invitesOut.map((i) => (
          <div key={`out${i.accountId}`} className="row">
            <span className="dot" />
            <span className="grow faint">Waiting for @{i.login}{isAdmin(a, i.accountId) && <AdminBadge />} to accept</span>
          </div>
        ))}
        {collaborators.length === 0 && a.invitesIn.length === 0 && a.invitesOut.length === 0 && (
          <div className="empty">Add people by their GitHub username to chat and send them files.</div>
        )}
        {collaborators.map((person) => {
          const devices = devicesOf(person);
          const online = devices.filter((d) => d.online);
          const accountId = Number(person.id);
          return (
            <div key={person.id} className="row">
              <span className={`dot ${online.length ? "ok" : ""}`} />
              <div className="vstack grow">
                <span className="title">@{person.name}{isAdmin(a, accountId) && <AdminBadge />}</span>
                <span className="faint">
                  {online.length ? `online on ${online.map((d) => d.name).join(", ")}` : "offline"}
                  {" · "}{devices.length} {devices.length === 1 ? "device" : "devices"}
                </span>
              </div>
              <button className="btn" disabled={!devices.length} onClick={() => shell.pickAndSend({ person: person.id })}>Send…</button>
              <button className="btn" disabled={!devices.length} onClick={() => shell.openChat(`person:${person.id}`)}>Chat</button>
              <Menu button={<DotsThreeIcon size={18} />} items={[{
                label: "Remove Collaborator", danger: true,
                onClick: async () => {
                  if (await api.confirm(`@${person.name} will no longer be able to message you or send you files.`, `Remove @${person.name}?`, "Remove"))
                    run(() => api.account.removeCollaborator(accountId));
                },
              }, ...(isAdmin(a, accountId) ? [] : [{
                label: "Block", danger: true,
                onClick: async () => {
                  if (await api.confirm(`@${person.name} will no longer be able to message you or send you files, and their requests to collaborate will be dropped. They aren't told.`, `Block @${person.name}?`, "Block"))
                    run(() => api.account.block(accountId));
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
                <span className="grow faint">@{b.login}</span>
                <button className="btn" onClick={() => run(() => api.account.unblock(b.accountId))}>Unblock</button>
              </div>
            ))}
          </>
        )}
      </div>
    </>
  );
}

function OwnRow({ shell, p, run }: { shell: Shell; p: Peer; run: (f: () => Promise<unknown>, done?: string) => Promise<void> }) {
  const where = p.lan ? "on this network" : p.online ? "online" : "offline";
  return (
    <div className="row">
      <span className={`dot ${p.online ? "ok" : ""}`} />
      <div className="vstack grow">
        <span className="title">{p.name}</span>
        <span className="faint">{where} · {p.shortId}</span>
      </div>
      <button className="btn" onClick={() => shell.pickAndSend({ device: p.id })}>Send…</button>
      <button className="btn" onClick={() => shell.browse(p.id)}>Browse</button>
      <ConnTestButton shell={shell} p={p} />
      <Menu button={<DotsThreeIcon size={18} />} items={[
        {
          label: "Rename…",
          onClick: () => {
            const name = prompt("New name", p.name);
            if (name && name !== p.name && p.key) run(() => api.account.rename(p.key!, name));
          },
        },
        {
          label: "Remove from Account", danger: true,
          onClick: async () => {
            if (p.key && await api.confirm(`${p.name} will be signed out and lose access to your devices.`, `Remove ${p.name}?`, "Remove"))
              run(() => api.account.remove(p.key!), `${p.name} removed`);
          },
        },
      ]} />
    </div>
  );
}
