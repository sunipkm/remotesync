import { useEffect, useLayoutEffect, useRef, useState } from "react";
import {
  CheckIcon, ChecksIcon, ClockIcon, DotsThreeIcon, FileTextIcon, FilmStripIcon, ImageIcon, MusicNotesIcon,
  NotePencilIcon, PaperPlaneRightIcon, PaperclipIcon, PushPinIcon,
} from "@phosphor-icons/react";
import { api } from "../api";
import type { Shell } from "../App";
import type { Message } from "../types";
import { ContextMenu, Menu, type MenuItem } from "../components/Menu";
import { bytes, day, plural, rate, time } from "../lib/format";
import { useStored } from "../lib/prefs";
import { errorText } from "../App";
import { splitLinks } from "../lib/links";
import { conversations, summary, type Convo } from "../lib/convos";
import { DeleteMessagesDialog } from "../components/DeleteMessagesDialog";
import { AdminBadge, isAdmin } from "../components/AdminBadge";
import { Avatar } from "../components/Avatar";

/** A conversation's picture: the person's avatar, or a dot for a lone device. */
function ConvoMark({ convo, size }: { convo: Convo; size: number }) {
  return convo.person
    ? <Avatar id={convo.person.id} login={convo.person.name} online={convo.online} size={size} />
    : <span className={`dot ${convo.online ? "ok" : ""}`} />;
}

export function Chat({ shell, peer, setPeer }: { shell: Shell; peer: string | null; setPeer: (p: string | null) => void }) {
  const { snap } = shell;
  const [listMenu, setListMenu] = useState<{ at: { x: number; y: number }; key: string } | null>(null);
  const [pinned, setPinned] = useStored<string[]>("chat.pinned", []);
  // One conversation per person (all their devices) or ungrouped device.
  const all = conversations(snap);
  const mine = `person:${snap.account.id}`;
  const lastTs = (c: Convo) => summary(snap, c).last?.ts ?? null;
  // My devices first, always; then pinned ones, in the order pinned; then
  // the rest with history, newest first, plus the one being viewed
  // (opened from Devices or New Chat before its first message).
  const top = all.filter((c) => c.key === mine);
  const pins = pinned.flatMap((k) => all.filter((c) => c.key === k && c.key !== mine));
  const rest = all
    .filter((c) => c.key !== mine && !pinned.includes(c.key) && (lastTs(c) !== null || c.key === peer))
    .sort((a, b) => (lastTs(b) ?? Infinity) - (lastTs(a) ?? Infinity));
  const convos = [...top, ...pins, ...rest];
  const current = peer && all.some((c) => c.key === peer) ? peer : convos[0]?.key ?? null;
  useEffect(() => { if (current !== peer) setPeer(current); }, [current, peer, setPeer]);

  if (all.length === 0) {
    return (
      <>
        <div className="view-header"><h1>Chat</h1></div>
        <div className="empty">No one to chat with yet. Invite a collaborator under Devices, or sign in on another of your computers.</div>
      </>
    );
  }

  const isPinned = (key: string) => pinned.includes(key);
  const togglePin = (key: string) => setPinned(isPinned(key) ? pinned.filter((k) => k !== key) : [...pinned, key]);
  const others = all.filter((c) => !convos.some((x) => x.key === c.key));
  // Always there: whoever has no chat yet, and a way to invite someone.
  const newChat = (
    <Menu label="Start a chat" text button={<><NotePencilIcon size={15} />New Chat</>}
      items={[
        ...others.map((c) => ({ label: c.name, onClick: () => setPeer(c.key) })),
        { label: "Invite a Collaborator…", onClick: () => {
          shell.go("devices");
          // The invite field, once Devices is showing.
          setTimeout(() => document.getElementById("invite-login")?.focus(), 0);
        } },
      ]} />
  );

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
    if (!ok) return;
    try {
      await api.deleteChat(key);
      if (key !== mine && key === current) setPeer(convos.find((c) => c.key !== key)?.key ?? null);
    } catch (e) {
      shell.fail(e);
    }
  };
  const menuFor = (key: string): MenuItem[] => [
    ...(key === mine ? [] : [{ label: isPinned(key) ? "Unpin" : "Pin to Top", onClick: () => togglePin(key) }]),
    { label: key === mine ? "Delete All Messages…" : "Delete Chat…", danger: true, onClick: () => { remove(key); } },
  ];

  return (
    <div className="chat">
      <div className="chat-list">
        <div className="view-header"><h1 className="grow">Chat</h1>{newChat}</div>
        <div className="scroll">
          {convos.map((c) => {
            const { unread, last } = summary(snap, c);
            const preview = last ? (last.outgoing ? `You: ${last.preview}` : last.preview)
              : c.key === mine ? "Notes and files to yourself" : "No messages yet";
            return (
              <div
                key={c.key}
                className={`row clickable ${current === c.key ? "selected" : ""}`}
                style={{ border: 0, minHeight: 52 }}
                onClick={() => setPeer(c.key)}
                onContextMenu={(e) => { e.preventDefault(); setListMenu({ at: { x: e.clientX, y: e.clientY }, key: c.key }); }}
              >
                <ConvoMark convo={c} size={32} />
                <div className="vstack grow">
                  <span className="truncate" style={{ fontWeight: 500 }}>{c.name}{c.key !== mine && isAdmin(shell.snap.account, c.key) && <AdminBadge />}</span>
                  <span className="faint truncate">{preview}</span>
                </div>
                {isPinned(c.key) && <PushPinIcon size={12} className="pin" aria-label="Pinned" />}
                {unread > 0 && <span style={{ color: "var(--accent)", fontWeight: 600, fontSize: 11 }} aria-label={`${unread} unread`}>{unread}</span>}
              </div>
            );
          })}
        </div>
      </div>
      {current
        ? <Conversation key={current} shell={shell} convo={all.find((c) => c.key === current)!} own={current === mine}
            chatMenu={menuFor(current)} />
        : <div className="convo"><div className="empty" style={{ margin: "auto" }}>Choose a conversation</div></div>}
      {listMenu && <ContextMenu at={listMenu.at} close={() => setListMenu(null)} items={menuFor(listMenu.key)} />}
    </div>
  );
}

function Conversation({ shell, convo, own, chatMenu }: { shell: Shell; convo: Convo; own: boolean; chatMenu: MenuItem[] }) {
  const { snap } = shell;
  const peer = convo.key;
  const onlineDevices = convo.devices.filter((d) => d.online);
  const status = convo.person
    ? `${onlineDevices.length ? `Online on ${onlineDevices.map((d) => d.name).join(", ")}` : "Offline"} · ${plural(convo.devices.length, "device")}`
    : convo.online ? "Online" : "Offline";
  const [messages, setMessages] = useState<Message[]>([]);
  const [loadError, setLoadError] = useState<string | null>(null);
  const [text, setText] = useState("");
  const [menu, setMenu] = useState<{ at: { x: number; y: number }; items: MenuItem[] } | null>(null);
  const [lightbox, setLightbox] = useState<string | null>(null);
  const [deleting, setDeleting] = useState(false);
  const listRef = useRef<HTMLDivElement>(null);
  const stick = useRef(true);
  const inputRef = useRef<HTMLTextAreaElement>(null);

  // Refresh on every state push (new messages, delivery status, upload progress).
  useEffect(() => {
    api.messages(peer).then((m) => { setMessages(m); setLoadError(null); }).catch((e) => setLoadError(errorText(e)));
  }, [peer, snap]);
  // Escape closes the enlarged image.
  useEffect(() => {
    if (!lightbox) return;
    const key = (e: KeyboardEvent) => { if (e.key === "Escape") setLightbox(null); };
    window.addEventListener("keydown", key);
    return () => window.removeEventListener("keydown", key);
  }, [lightbox]);
  // Viewing it reads it.
  const unread = summary(snap, convo).unread;
  useEffect(() => { if (unread && document.hasFocus()) api.markRead(peer); }, [peer, unread]);
  // Stay pinned to the newest message unless the user scrolled up.
  useLayoutEffect(() => {
    const el = listRef.current;
    if (el && stick.current) el.scrollTop = el.scrollHeight;
  }, [messages]);
  useLayoutEffect(() => {
    const el = inputRef.current;
    if (el) { el.style.height = "auto"; el.style.height = `${Math.min(el.scrollHeight, 140)}px`; }
  }, [text]);

  const send = () => {
    const t = text.trim();
    if (!t) return;
    api.sendText(peer, t).catch((e) => { shell.fail(e); setText(t); });
    setText("");
    stick.current = true;
  };
  const attach = async () => {
    try {
      const paths = await api.pickFiles();
      if (!paths.length) return;
      const skipped = await api.sendAttachments(peer, paths);
      if (skipped) shell.toast(`${skipped === 1 ? "A folder wasn't" : `${skipped} folders weren't`} attached: use Send for folders`, false);
    } catch (e) {
      shell.fail(e);
    }
  };
  const deleteOne = async (m: Message) => {
    const ok = await api.confirm(
      own
        ? "It will be deleted from all your devices."
        : `It will be deleted here and on your other devices. ${convo.name} keeps their copy.`,
      "Delete this message?",
      "Delete",
    );
    if (ok) api.deleteMessage(peer, m.id).catch(shell.fail);
  };

  const contextItems = (m: Message): MenuItem[] => [
    ...(m.text ? [{
      label: "Copy",
      onClick: () => { navigator.clipboard.writeText(m.text!).then(() => shell.toast("Copied"), shell.fail); },
    }] : []),
    ...(m.file?.available ? [
      { label: "Open", onClick: () => { api.openFile(m.device, m.id).catch(shell.fail); } },
      { label: "Show in Folder", onClick: () => { api.revealFile(m.device, m.id).catch(shell.fail); } },
    ] : []),
    { label: "Delete…", danger: true, onClick: () => { deleteOne(m); } },
  ];

  let lastDay = "";
  return (
    <div className="convo">
      <div className="convo-head">
        <ConvoMark convo={convo} size={26} />
        <span style={{ fontWeight: 600, fontSize: 15 }}>{convo.name}{!own && isAdmin(shell.snap.account, peer) && <AdminBadge />}</span>
        <span className="faint grow truncate">{status}</span>
        <Menu label="Chat options" button={<DotsThreeIcon size={18} />} items={[
          {
            label: "Send Folder…",
            onClick: async () => {
              try {
                const d = await api.pickFolders();
                if (d.length) shell.send(d, convo.person ? { person: convo.person.id } : { device: convo.devices[0].id });
              } catch (e) {
                shell.fail(e);
              }
            },
          },
          ...chatMenu.filter((m) => !m.danger),
          { label: "Delete Messages…", danger: true, onClick: () => setDeleting(true) },
          ...chatMenu.filter((m) => m.danger),
        ]} />
        {deleting && <DeleteMessagesDialog shell={shell} peer={peer} name={convo.name} own={own} close={() => setDeleting(false)} />}
      </div>
      <div
        ref={listRef}
        className="messages"
        onScroll={(e) => { const el = e.currentTarget; stick.current = el.scrollHeight - el.scrollTop - el.clientHeight < 40; }}
      >
        {loadError && <div className="empty danger" style={{ alignSelf: "center", marginTop: 20 }}>Couldn't load messages: {loadError}</div>}
        {!loadError && messages.length === 0 && (
          <div className="empty" style={{ alignSelf: "center", marginTop: 20, textAlign: "center" }}>
            {own ? "Send yourself notes, links and files: they reach all your devices." : "No messages yet"}
          </div>
        )}
        {messages.map((m) => {
          const d = day(m.ts);
          const sep = d !== lastDay;
          lastDay = d;
          return (
            <div key={m.id} style={{ display: "contents" }}>
              {sep && <div className="day">{d}</div>}
              <div
                className={`msg ${m.outgoing ? "mine" : "theirs"}`}
                onContextMenu={(e) => { e.preventDefault(); setMenu({ at: { x: e.clientX, y: e.clientY }, items: contextItems(m) }); }}
              >
                <Body m={m} zoom={setLightbox} fail={shell.fail}
                  from={convo.person && !m.outgoing ? convo.devices.find((d) => d.id === m.device)?.name : undefined} />
                {m.progress != null && (m.status === "sending" || m.status === "receiving") && (
                  <div style={{ width: 200 }}>
                    <div className="bar"><div style={{ width: `${m.progress * 100}%` }} /></div>
                    <div className="faint">{Math.round(m.progress * 100)}%{m.rate ? ` · ${rate(m.rate)}` : ""}</div>
                  </div>
                )}
                <div className="meta-line">
                  {time(m.ts)}
                  {m.outgoing && m.status === "sending" && <ClockIcon size={12} aria-label="Sending" />}
                  {m.outgoing && m.status === "waiting" && (
                    <span title="Sent: delivered when their device is online"><CheckIcon size={12} aria-label="Sent" /></span>
                  )}
                  {m.outgoing && m.status === "delivered" && (
                    <span title="Delivered"><ChecksIcon size={13} aria-label="Delivered" /></span>
                  )}
                  {m.outgoing && m.status === "read" && (
                    <span title="Read" style={{ color: "var(--accent)" }}><ChecksIcon size={13} weight="bold" aria-label="Read" /></span>
                  )}
                  {m.status === "failed" && <>
                    <span className="danger">{m.error}</span>
                    <a onClick={() => { api.retry(peer, m.id).catch(shell.fail); }}>Retry</a>
                  </>}
                </div>
              </div>
            </div>
          );
        })}
      </div>
      <div className="composer">
        <button className="btn ghost icon" title="Attach files" onClick={attach}><PaperclipIcon size={17} /></button>
        <textarea
          ref={inputRef}
          rows={1}
          value={text}
          placeholder={own ? "Message your devices" : `Message ${convo.name}`}
          aria-label="Message"
          onChange={(e) => setText(e.target.value)}
          onKeyDown={(e) => { if (e.key === "Enter" && !e.shiftKey && !e.nativeEvent.isComposing) { e.preventDefault(); send(); } }}
        />
        <button className="btn primary icon" title="Send (Enter)" disabled={!text.trim()} onClick={send}><PaperPlaneRightIcon size={16} /></button>
      </div>
      {menu && <ContextMenu at={menu.at} items={menu.items} close={() => setMenu(null)} />}
      {lightbox && <div className="lightbox" onClick={() => setLightbox(null)} title="Click or press Escape to close"><img src={lightbox} alt="" /></div>}
    </div>
  );
}

const FILE_ICON = { image: ImageIcon, video: FilmStripIcon, audio: MusicNotesIcon, document: FileTextIcon };

/** One message. `from`: which of a person's devices sent it. Attachments
 *  are opened, shown and accepted on the device the copy is with. */
function Body({ m, zoom, fail, from }: { m: Message; zoom: (url: string) => void; fail: (e: unknown) => void; from?: string }) {
  const peer = m.device;
  return (
    <>
      {from && <span className="faint" style={{ fontSize: 11, marginBottom: 2 }}>{from}</span>}
      <BodyInner peer={peer} m={m} zoom={zoom} fail={fail} />
    </>
  );
}

function BodyInner({ peer, m, zoom, fail }: { peer: string; m: Message; zoom: (url: string) => void; fail: (e: unknown) => void }) {
  if (m.text != null) {
    return (
      <div className="bubble selectable">
        {splitLinks(m.text).map((part, i) =>
          part.link ? <a key={i} onClick={() => api.openUrl(part.text)}>{part.text}</a> : <span key={i}>{part.text}</span>,
        )}
      </div>
    );
  }
  const f = m.file!;
  const url = f.available ? api.mediaUrl(peer, m.id) : "";
  if (url && f.kind === "image") {
    return <div className="bubble media"><img src={url} alt={f.name} loading="lazy" onClick={() => zoom(url)} /></div>;
  }
  if (f.available && f.kind === "video") {
    return <div className="bubble media"><video src={url || undefined} controls preload="metadata" /></div>;
  }
  const Icon = FILE_ICON[f.kind];
  return (
    <div className="file-card">
      <Icon size={26} />
      <div className="vstack grow">
        <span className="truncate" style={{ fontWeight: 500 }}>{f.name}</span>
        <span className="faint">{bytes(f.size)}</span>
        {f.available && f.kind === "audio" && <audio src={url} controls preload="metadata" style={{ marginTop: 6, maxWidth: 260 }} />}
        {f.available ? (
          <span className="hstack" style={{ marginTop: 4, gap: 12 }}>
            <a onClick={() => { api.openFile(peer, m.id).catch(fail); }}>Open</a>
            <a onClick={() => { api.revealFile(peer, m.id).catch(fail); }}>Show in Folder</a>
          </span>
        ) : m.status === "offered" ? (
          // A contact's large file: nothing is downloaded until accepted.
          <span className="hstack" style={{ marginTop: 4, gap: 12 }}>
            <a onClick={() => api.acceptFile(peer, m.id).catch(fail)}>Accept</a>
            <a className="danger" onClick={() => api.declineFile(peer, m.id).catch(fail)}>Decline</a>
          </span>
        ) : m.status === "receiving" ? <span className="faint">Downloading…</span>
          : m.status === "declined" ? null
          : (m.status === "delivered" || m.status === "read" || m.status === "received")
            // Copied from another of this account's devices, which has the file.
            ? <a onClick={() => api.fetchCopy(peer, m.id).catch(fail)}>Get from your other device</a>
            : <span className="faint">No longer available</span>}
        {m.status === "awaiting" && <span className="faint">Waiting for them to accept</span>}
        {m.status === "declined" && <span className="faint">Declined</span>}
      </div>
    </div>
  );
}
