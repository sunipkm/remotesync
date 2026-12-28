// The Chats tab: My devices first, then pinned chats, then the rest by the
// latest message. Snapped narrow, only the pictures show.

import { useState } from "react";
import { ArrowsDownUpIcon, BellSlashIcon, ChatCircleIcon, MagnifyingGlassIcon, PushPinIcon, UserPlusIcon, XIcon } from "@phosphor-icons/react";
import { api } from "../api";
import type { Shell } from "../App";
import { AdminBadge, isAdmin } from "../components/AdminBadge";
import { Avatar } from "../components/Avatar";
import { DevIcon, RoleBadge, SearchBox, matches } from "../components/Bits";
import { ContextMenu, type MenuItem } from "../components/Menu";
import { conversations, isMuted, summary, type Convo } from "../lib/convos";
import { PrivacyBanner } from "../components/PrivacyNotice";
import { BookmarkSimpleIcon } from "@phosphor-icons/react";
import { DndButton, useUntil } from "../components/Dnd";
import { TONE, busyUntil } from "../lib/presence";
import { time } from "../lib/format";

/** A conversation's picture: the person's, or the device's. */
/** Your notes to yourself (the self chat): your picture, with a bookmark
 *  in your status's colour as others see it, and its unread count. */
function SelfChat({ shell, current, mine, convo }: { shell: Shell; current: string | null; mine: string; convo?: Convo }) {
  const a = shell.snap.account;
  useUntil(busyUntil(a));
  if (!convo) return null;
  const { unread } = summary(shell.snap, convo);
  const presence = busyUntil(a) ? "busy" : convo.presence;
  return (
    <button className={`self-chat ${current === mine ? "sel" : ""}`} title="My devices" aria-label="My devices"
      onClick={() => shell.openChat(mine)}>
      <Avatar id={a.id} login={a.login ?? "?"} size={34} />
      <BookmarkSimpleIcon size={15} weight="fill" className={`self-mark ${TONE[presence]}`} />
      {unread > 0 && <span className="count self-count">{unread}</span>}
    </button>
  );
}

export function ConvoMark({ convo, size }: { convo: Convo; size: number }) {
  return convo.person
    ? <Avatar id={convo.person.id} login={convo.person.name} presence={convo.presence} size={size} />
    : <DevIcon p={convo.devices[0]} size={size} server />;
}

/** "7:05 PM" today, "Tue" this week, else "Dec 2". */
function when(ts: number): string {
  const d = new Date(ts);
  const now = new Date();
  if (d.toDateString() === now.toDateString()) return time(ts);
  if (now.getTime() - ts < 6 * 86400e3) return d.toLocaleDateString([], { weekday: "short" });
  return d.toLocaleDateString([], { month: "short", day: "numeric" });
}

/** In place of the chats while another process has the chat history. */
export function ChatsUnavailable() {
  return (
    <div className="placeholder">
      <div className="big"><ChatCircleIcon size={30} /></div>
      <h3>Chats Not Available</h3>
      <div>Another RemoteSync process on this device is using the chat history.</div>
      <div>The chats will be shown when that process ends. No messages were deleted.</div>
    </div>
  );
}

export function useConvoOrder(shell: Shell) {
  const { snap } = shell;
  const all = conversations(snap);
  const mine = `person:${snap.account.id}`;
  const lastTs = (c: Convo) => summary(snap, c).last?.ts ?? null;
  const pins = shell.pinned.flatMap((k) => all.filter((c) => c.key === k && c.key !== mine));
  const rest = all
    .filter((c) => c.key !== mine && !shell.pinned.includes(c.key) && lastTs(c) !== null)
    .sort((a, b) => (lastTs(b) ?? 0) - (lastTs(a) ?? 0));
  return { all, mine, pins, rest };
}

export function ChatList({ shell, current, narrow }: { shell: Shell; current: string | null; narrow: boolean }) {
  const { snap } = shell;
  const a = snap.account;
  const [q, setQ] = useState("");
  const [menu, setMenu] = useState<{ at: { x: number; y: number }; key: string } | null>(null);
  const { all, mine, pins, rest } = useConvoOrder(shell);
  // Searching also finds people without a chat yet.
  const found = q.trim() ? all.filter((c) => matches(q, c.name, ...c.devices.map((d) => d.name))) : null;
  const active = snap.transfers.filter((t) => t.state === "waiting" || t.state === "running");
  const request = a.invitesIn[0];
  /** An invitation waiting for this account's decision: stays until decided. */
  const vet = a.requests.toDecide[0];

  const remove = async (key: string) => {
    const name = all.find((x) => x.key === key)?.name ?? "them";
    const own = key === mine;
    const ok = await api.confirm(
      own
        ? "All messages and attachments in My devices will be deleted from all your devices."
        : `All messages and attachments in this chat will be deleted here and on your other devices. ${name} keeps their copy.`,
      own ? "Delete all messages in My devices?" : `Delete chat with ${name}?`,
      "Delete",
    );
    if (ok) api.deleteChat(key).catch(shell.fail);
  };
  const menuFor = (key: string): MenuItem[] => [
    ...(key === mine ? [] : [{ label: shell.isPinned(key) ? "Unpin" : "Pin to Top", onClick: () => shell.togglePin(key) }]),
    { label: key === mine ? "Delete All Messages…" : "Delete Chat…", danger: true, onClick: () => { remove(key); } },
  ];

  const row = (c: Convo) => {
    const { unread, last } = summary(snap, c);
    const preview = last ? (last.outgoing ? `You: ${last.preview}` : last.preview)
      : c.key === mine ? "Notes and files across your devices" : "No messages yet";
    const admin = c.person && c.key !== mine && isAdmin(a, Number(c.person.id));
    return (
      <div key={c.key} className={`item ${current === c.key ? "sel" : ""}`} title={narrow ? c.name : undefined}
        onClick={() => shell.openChat(c.key)}
        onContextMenu={(e) => { e.preventDefault(); setMenu({ at: { x: e.clientX, y: e.clientY }, key: c.key }); }}>
        <ConvoMark convo={c} size={42} />
        <div className="body">
          <div className="l1"><span className="nm">{c.name}</span>{admin && <AdminBadge />}{!c.person && <RoleBadge role={c.devices[0].role} />}
            {isMuted(snap, c.key) && <BellSlashIcon size={13} className="muted-mark" aria-label="Muted" />}</div>
          <div className="l2">{preview}</div>
        </div>
        <div className="meta">
          <span>{last ? when(last.ts) : ""}</span>
          {unread > 0 ? <span className="count" aria-label={`${unread} unread`}>{unread}</span>
            : shell.isPinned(c.key) || c.key === mine ? <PushPinIcon size={13} className="pin" aria-label="Pinned" /> : null}
        </div>
        {unread > 0 && <span className="count rail-badge">{unread}</span>}
      </div>
    );
  };

  return (
    <>
      <div className="list-top" data-tauri-drag-region>
        <SelfChat shell={shell} current={current} mine={mine} convo={all.find((x) => x.key === mine)} />
        <SearchBox value={q} set={setQ} placeholder="Search" />
        <DndButton shell={shell} />
        <button className="btn round narrow-search" title="Search" aria-label="Search" onClick={() => shell.setNarrow(false)}>
          <MagnifyingGlassIcon size={17} />
        </button>
      </div>
      <div className="list-scroll">
        {!q && <PrivacyBanner system={shell.snap.me.system} />}
        {active.length > 0 && !q && (
          <div className="banner accent" title="Transfers" onClick={() => shell.go("transfers")}>
            <ArrowsDownUpIcon size={16} />
            <div className="grow">
              <div className="hstack" style={{ justifyContent: "space-between" }}>
                <span className="truncate"><b style={{ fontWeight: 500 }}>{active.length === 1 ? "1 transfer" : `${active.length} transfers`}</b> · {active[0].label}</span>
                <span className="faint">{Math.round(active[0].fraction * 100)}%</span>
              </div>
              <div className="bar"><div style={{ width: `${active[0].fraction * 100}%` }} /></div>
            </div>
          </div>
        )}
        {request && !q && (
          <div className="banner" title={`@${request.login} requests to collaborate`}>
            <Avatar id={String(request.accountId)} login={request.login} size={26} />
            <div className="grow truncate"><b style={{ fontWeight: 500 }}>@{request.login}</b> requests to collaborate</div>
            <button className="btn small primary pill" onClick={() => api.account.answer(request.accountId, true)
              .then(() => shell.toast(`Collaborating with @${request.login}`), shell.fail)}>Accept</button>
            <button className="btn round banner-x" title="Decline" aria-label="Decline" onClick={() => api.account.answer(request.accountId, false).catch(shell.fail)}>
              <XIcon size={14} />
            </button>
            <span className="count rail-badge">!</span>
          </div>
        )}
        {vet && !q && (
          <div className="banner" title={`@${vet.from.login} requests to invite ${vet.invitee} to ${vet.org}`}>
            <Avatar id={String(vet.from.accountId)} login={vet.from.login} size={26} />
            <div className="grow truncate"><b style={{ fontWeight: 500 }}>@{vet.from.login}</b> requests to invite {vet.invitee} to {vet.org}{a.requests.toDecide.length > 1 ? ` (+${a.requests.toDecide.length - 1})` : ""}</div>
            <button className="btn small primary pill" onClick={() => api.account.decide(vet.id, true)
              .then(() => shell.toast(`GitHub sent ${vet.invitee} an invitation`), shell.fail)}>Approve</button>
            <button className="btn round banner-x" title="Decline" aria-label="Decline" onClick={() => api.account.decide(vet.id, false).catch(shell.fail)}>
              <XIcon size={14} />
            </button>
            <span className="count rail-badge">!</span>
          </div>
        )}
        {found ? (
          <>
            <div className="sect">Results</div>
            {found.length === 0 && <div className="empty">No results for “{q.trim()}”.</div>}
            {found.map(row)}
          </>
        ) : snap.chatsUnavailable ? <ChatsUnavailable /> : !all.some((c) => c.key !== mine) ? (
          <div className="placeholder">
            <div className="big"><UserPlusIcon size={30} /></div>
            <h3>No Chats</h3>
            <div>Sign in on your other devices, or invite a collaborator by their GitHub username.</div>
            <button className="btn primary" onClick={() => { shell.go("people"); shell.addCollaborator(); }}>Add a Collaborator</button>
          </div>
        ) : (
          <>
            {pins.length > 0 && <div className="sect">Pinned</div>}
            {pins.map(row)}
            {rest.length > 0 && <div className="sect">Chats</div>}
            {rest.map(row)}
            {pins.length + rest.length === 0 && (
              <div className="placeholder">
                <div className="big"><ChatCircleIcon size={30} /></div>
                <h3>No Chats</h3>
                <div>Choose a collaborator to start a chat.</div>
                <button className="btn primary" onClick={() => shell.go("people")}>Show People</button>
              </div>
            )}
          </>
        )}
      </div>
      {menu && <ContextMenu at={menu.at} close={() => setMenu(null)} items={menuFor(menu.key)} />}
    </>
  );
}
