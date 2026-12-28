// One conversation: a person (all their devices), My devices, or a device.

import { type ClipboardEvent, useEffect, useLayoutEffect, useRef, useState } from "react";
import {
  ArrowLeftIcon, CheckIcon, ChecksIcon, ClockIcon, DotsThreeIcon, FileTextIcon, FilmStripIcon, FolderSimpleIcon, ImageIcon,
  InfoIcon, MusicNotesIcon, PaperPlaneRightIcon, PaperPlaneTiltIcon, PaperclipIcon, PhoneIcon, VideoCameraIcon, XIcon,
} from "@phosphor-icons/react";
import { api } from "../api";
import { errorText, type Shell } from "../App";
import type { Message } from "../types";
import { AdminBadge, isAdmin } from "../components/AdminBadge";
import { RoleBadge } from "../components/Bits";
import { DeleteMessagesDialog } from "../components/DeleteMessagesDialog";
import { MuteDialog } from "../components/Modal";
import { canBrowse, canSendTo } from "../components/DeviceActions";
import { ContextMenu, Menu, type MenuItem } from "../components/Menu";
import { isMuted, summary, type Convo } from "../lib/convos";
import { bytes, day, plural, rate, time } from "../lib/format";
import { splitLinks } from "../lib/links";
import { PRESENCE, devicePresence, personStatus } from "../lib/presence";
import { ChatsUnavailable, ConvoMark } from "./ChatList";

export function Conversation({ shell, convo, own, infoOpen }: { shell: Shell; convo: Convo; own: boolean; infoOpen: boolean }) {
  const { snap } = shell;
  const peer = convo.key;
  const status = convo.person
    ? convo.presence === "busy" && !own
      ? personStatus(convo.person, "busy", true)
      : `${PRESENCE[own && convo.presence === "busy" ? "active" : convo.presence]} · ${plural(convo.devices.length, "device")}`
    : devicePresence(convo.devices[0]);
  const [messages, setMessages] = useState<Message[]>([]);
  const [loadError, setLoadError] = useState<string | null>(null);
  const [text, setText] = useState("");
  // Pasted media, waiting in the message box until Send.
  const [pending, setPending] = useState<Pending[]>([]);
  const pendingRef = useRef<Pending[]>([]);
  pendingRef.current = pending;
  useEffect(() => () => pendingRef.current.forEach(unpreview), []);
  const [menu, setMenu] = useState<{ at: { x: number; y: number }; items: MenuItem[] } | null>(null);
  const [lightbox, setLightbox] = useState<string | null>(null);
  const [deleting, setDeleting] = useState(false);
  const [muting, setMuting] = useState(false);
  const muted = isMuted(snap, peer);
  const listRef = useRef<HTMLDivElement>(null);
  const stick = useRef(true);
  const inputRef = useRef<HTMLTextAreaElement>(null);
  const one = shell.columns === "one";
  const target = convo.person ? { person: convo.person.id } : { device: convo.devices[0].id };
  const sendable = convo.devices.some((d) => canSendTo(shell, d));
  const browsable = convo.devices.filter((d) => canBrowse(shell, d));
  const admin = convo.person && !own && isAdmin(snap.account, Number(convo.person.id));

  // Refresh on every state push (new messages, delivery status, upload progress).
  useEffect(() => {
    api.messages(peer).then((m) => { setMessages(m); setLoadError(null); }).catch((e) => setLoadError(errorText(e)));
  }, [peer, snap]);
  useEffect(() => {
    if (!lightbox) return;
    const key = (e: KeyboardEvent) => { if (e.key === "Escape") setLightbox(null); };
    window.addEventListener("keydown", key);
    return () => window.removeEventListener("keydown", key);
  }, [lightbox]);
  // Viewing it reads it.
  const unread = summary(snap, convo).unread;
  useEffect(() => { if (unread && document.hasFocus()) api.markRead(peer); }, [peer, unread]);
  // Stay at the newest message unless the user scrolled up.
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
    const items = pending;
    if (!t && !items.length) return;
    setText("");
    setPending([]);
    stick.current = true;
    // The attachments first, then the text: in that order in the chat.
    void (async () => {
      for (const p of items) {
        try {
          await api.sendPasted(peer, p.name, await base64(p.file));
        } catch (e) {
          shell.fail(e);
        }
        unpreview(p);
      }
      if (t) api.sendText(peer, t).catch((e) => { shell.fail(e); setText(t); });
    })();
  };
  const unstage = (p: Pending) => {
    unpreview(p);
    setPending((all) => all.filter((x) => x !== p));
  };
  const attach = async () => {
    try {
      const paths = await api.pickFiles();
      if (!paths.length) return;
      const skipped = await api.sendAttachments(peer, paths);
      if (skipped) shell.toast(`${skipped === 1 ? "A folder was" : `${skipped} folders were`} not attached. Use Send for folders.`, false);
    } catch (e) {
      shell.fail(e);
    }
  };
  // Media on the clipboard (a screenshot, an image copied from a page, or
  // copied files) waits in the message box, to be sent with Send; text is
  // pasted as usual.
  const paste = (e: ClipboardEvent<HTMLTextAreaElement>) => {
    const files = Array.from(e.clipboardData.files);
    if (!files.length) return;
    e.preventDefault();
    const staged: Pending[] = [];
    for (const f of files) {
      const name = pastedName(f);
      if (f.size > PASTE_MAX) {
        shell.toast(`${name} is too large to paste. Attach it instead.`, false);
        continue;
      }
      staged.push({ id: nextPending++, file: f, name, preview: f.type.startsWith("image/") ? URL.createObjectURL(f) : null });
    }
    if (staged.length) setPending((all) => [...all, ...staged]);
  };
  const deleteOne = async (m: Message) => {
    const ok = await api.confirm(
      own ? "It will be deleted from all your devices." : `It will be deleted here and on your other devices. ${convo.name} keeps their copy.`,
      "Delete this message?",
      "Delete",
    );
    if (ok) api.deleteMessage(peer, m.id).catch(shell.fail);
  };
  const deleteChat = async () => {
    const ok = await api.confirm(
      own ? "All messages and attachments in My devices will be deleted from all your devices."
        : `All messages and attachments in this chat will be deleted here and on your other devices. ${convo.name} keeps their copy.`,
      own ? "Delete all messages in My devices?" : `Delete chat with ${convo.name}?`,
      "Delete",
    );
    if (ok) api.deleteChat(peer).catch(shell.fail);
  };

  const contextItems = (m: Message): MenuItem[] => [
    ...(m.text ? [{ label: "Copy", onClick: () => { navigator.clipboard.writeText(m.text!).then(() => shell.toast("Copied"), shell.fail); } }] : []),
    ...(m.file?.available ? [
      { label: "Open", onClick: () => { api.openFile(m.device, m.id).catch(shell.fail); } },
      { label: "Show in Folder", onClick: () => { api.revealFile(m.device, m.id).catch(shell.fail); } },
    ] : []),
    { label: "Delete…", danger: true, onClick: () => { deleteOne(m); } },
  ];

  /** Who a call rings: every device of the conversation's that is online. */
  const callees = convo.devices.filter((d) => d.online).map((d) => d.id);
  let lastDay = "";
  return (
    <div className="main-col">
      <div className="pane-head" data-tauri-drag-region>
        {one && <button className="btn round" title="Back" aria-label="Back" onClick={shell.back}><ArrowLeftIcon size={17} /></button>}
        <span style={{ cursor: "pointer" }} onClick={shell.toggleInfo}><ConvoMark convo={convo} size={38} /></span>
        <div className="who" style={{ cursor: "pointer" }} onClick={shell.toggleInfo}>
          <div className="name"><span>{convo.name}</span>{admin && <AdminBadge />}{!convo.person && <RoleBadge role={convo.devices[0].role} />}</div>
          <div className="faint truncate">{status}</div>
        </div>
        {!own && <>
          <button className="btn round" title="Voice Call" aria-label="Voice call" disabled={callees.length === 0 || shell.inCall}
            onClick={() => shell.startCall(callees, convo.name)}>
            <PhoneIcon size={17} />
          </button>
          <button className="btn round" title="Video Call" aria-label="Video call" disabled={callees.length === 0 || shell.inCall}
            onClick={() => shell.startCall(callees, convo.name, true)}>
            <VideoCameraIcon size={17} />
          </button>
        </>}
        {!one && <>
          <button className="btn round" title="Send Files…" aria-label="Send files" disabled={!sendable} onClick={() => shell.pickAndSend(target)}>
            <PaperPlaneTiltIcon size={17} />
          </button>
          {(own || !convo.person) && (
            <button className="btn round" title="Browse" aria-label="Browse" disabled={!browsable.length}
              onClick={() => shell.browse((browsable.find((d) => d.online) ?? browsable[0]).id)}>
              <FolderSimpleIcon size={17} />
            </button>
          )}
        </>}
        <button className={`btn round ${infoOpen ? "on" : ""}`} title="Info" aria-label="Info" aria-pressed={infoOpen} onClick={shell.toggleInfo}
          style={infoOpen ? { background: "var(--accent-soft)", color: "var(--accent)" } : undefined}>
          <InfoIcon size={18} />
        </button>
        <Menu label="More" button={<DotsThreeIcon size={18} />} items={[
          {
            label: "Send Folder…",
            onClick: async () => {
              try {
                const d = await api.pickFolders();
                if (d.length) shell.send(d, target);
              } catch (e) {
                shell.fail(e);
              }
            },
          },
          ...(own ? [] : [{ label: shell.isPinned(peer) ? "Unpin" : "Pin to Top", onClick: () => shell.togglePin(peer) }]),
          muted
            ? { label: "Unmute", onClick: () => { api.mute(peer, null).catch(shell.fail); } }
            : { label: "Mute…", onClick: () => setMuting(true) },
          { label: "Delete Messages…", danger: true, onClick: () => setDeleting(true) },
          { label: own ? "Delete All Messages…" : "Delete Chat…", danger: true, onClick: () => { deleteChat(); } },
        ]} />
        {muting && <MuteDialog name={convo.name} onClose={() => setMuting(false)}
          onMute={(until) => { setMuting(false); api.mute(peer, until).catch(shell.fail); }} />}
        {deleting && <DeleteMessagesDialog shell={shell} peer={peer} name={convo.name} own={own} close={() => setDeleting(false)} />}
      </div>
      <div
        ref={listRef}
        className="messages"
        onScroll={(e) => { const el = e.currentTarget; stick.current = el.scrollHeight - el.scrollTop - el.clientHeight < 40; }}
      >
        {loadError && <div className="empty danger" style={{ alignSelf: "center", marginTop: 20 }}>Could not load messages: {loadError}</div>}
        {!loadError && messages.length === 0 && (snap.chatsUnavailable ? <ChatsUnavailable /> : (
          <div className="placeholder">
            <div className="big"><PaperPlaneTiltIcon size={28} /></div>
            <h3>No messages yet</h3>
            {own && <div>Notes, links and files sent here are synchronized across your user devices.</div>}
          </div>
        ))}
        {messages.map((m, i) => {
          const d = day(m.ts);
          const sep = d !== lastDay;
          lastDay = d;
          // A run of messages from one sender, close together, shares one
          // time (and sender name): under its last message.
          const prev = messages[i - 1];
          const next = messages[i + 1];
          const joinsPrev = !sep && prev != null && sameRun(prev, m);
          const joinsNext = next != null && day(next.ts) === d && sameRun(m, next);
          const busy = m.status === "sending" || m.status === "receiving" || m.status === "failed" || m.progress != null;
          const showMeta = !joinsNext || busy || m.status !== next.status;
          return (
            <div key={m.id} style={{ display: "contents" }}>
              {sep && <div className="day">{d}</div>}
              <div className={`msg ${m.outgoing ? "mine" : "theirs"}${showMeta ? "" : " cont"}`}
                onContextMenu={(e) => { e.preventDefault(); setMenu({ at: { x: e.clientX, y: e.clientY }, items: contextItems(m) }); }}>
                {convo.person && !m.outgoing && !joinsPrev && (
                  <span className="faint" style={{ fontSize: 11, marginBottom: 2 }}>{convo.devices.find((x) => x.id === m.device)?.name}</span>
                )}
                <Body peer={m.device} m={m} zoom={setLightbox} fail={shell.fail} />
                {m.progress != null && (m.status === "sending" || m.status === "receiving") && (
                  <div style={{ width: 200 }}>
                    <div className="bar"><div style={{ width: `${m.progress * 100}%` }} /></div>
                    <div className="faint">{Math.round(m.progress * 100)}%{m.rate ? ` · ${rate(m.rate)}` : ""}</div>
                  </div>
                )}
                {showMeta && <div className="meta-line">
                  {time(m.ts)}
                  {m.outgoing && m.status === "sending" && <ClockIcon size={12} aria-label="Sending" />}
                  {m.outgoing && m.status === "waiting" && <span title={own ? "Queued. Delivered when the device comes online." : "Queued. Delivered when the collaborator comes online."}><CheckIcon size={12} aria-label="Sent" /></span>}
                  {m.outgoing && m.status === "delivered" && <span title="Delivered"><ChecksIcon size={13} aria-label="Delivered" /></span>}
                  {m.outgoing && m.status === "read" && (
                    <span title="Read" style={{ color: "var(--accent)" }}><ChecksIcon size={13} weight="bold" aria-label="Read" /></span>
                  )}
                  {m.status === "failed" && <>
                    <span className="danger">{m.error ?? "Not delivered"}</span>
                    <button className="btn small" onClick={() => { api.retry(peer, m.id).catch(shell.fail); }}>Retry</button>
                    <button className="btn small danger" onClick={() => { deleteOne(m); }}>Delete</button>
                  </>}
                </div>}
              </div>
            </div>
          );
        })}
      </div>
      {pending.length > 0 && (
        <div className="pasted">
          {pending.map((p) => (
            <div key={p.id} className={p.preview ? "pasted-item media" : "pasted-item"} title={p.name}>
              {p.preview ? <img src={p.preview} alt={p.name} /> : <>
                <span className="fic"><FileTextIcon size={18} /></span>
                <div className="vstack" style={{ gap: 2, minWidth: 0 }}>
                  <span className="truncate" style={{ fontWeight: 500 }}>{p.name}</span>
                  <span className="faint">{bytes(p.file.size)}</span>
                </div>
              </>}
              <button className="btn round remove" title="Remove" aria-label={`Remove ${p.name}`} onClick={() => unstage(p)}><XIcon size={14} /></button>
            </div>
          ))}
        </div>
      )}
      <div className="composer">
        <button className="btn round" title="Attach files" aria-label="Attach files" onClick={attach} style={{ height: 40, width: 40 }}><PaperclipIcon size={18} /></button>
        <textarea
          ref={inputRef}
          rows={1}
          value={text}
          placeholder={own ? "Message your devices" : `Message ${convo.name}`}
          aria-label="Message"
          onChange={(e) => setText(e.target.value)}
          onPaste={paste}
          onKeyDown={(e) => { if (e.key === "Enter" && !e.shiftKey && !e.nativeEvent.isComposing) { e.preventDefault(); send(); } }}
        />
        <button className="btn primary send" title="Send (Enter)" aria-label="Send" disabled={!text.trim() && !pending.length} onClick={send}><PaperPlaneRightIcon size={17} /></button>
      </div>
      {menu && <ContextMenu at={menu.at} items={menu.items} close={() => setMenu(null)} />}
      {lightbox && <div className="lightbox" onClick={() => setLightbox(null)}><img src={lightbox} alt="" /></div>}
    </div>
  );
}

/** Messages close enough to share a time: one sender (device, for
 *  theirs), at most two minutes apart. */
const RUN_GAP_MS = 2 * 60e3;
function sameRun(a: Message, b: Message): boolean {
  return a.outgoing === b.outgoing && (a.outgoing || a.device === b.device) && b.ts - a.ts <= RUN_GAP_MS;
}

/** A pasted item waiting in the message box; `preview`: an image's
 *  object URL, released with `unpreview`. */
type Pending = { id: number; file: File; name: string; preview: string | null };
let nextPending = 0;
function unpreview(p: Pending) {
  if (p.preview) URL.revokeObjectURL(p.preview);
}

/** The most a pasted item may hold (`PASTE_MAX` in the engine). */
const PASTE_MAX = 64 * 1024 * 1024;

/** A file's bytes in base64. */
function base64(f: File): Promise<string> {
  return new Promise((resolve, reject) => {
    const r = new FileReader();
    r.onload = () => {
      const url = String(r.result);
      resolve(url.slice(url.indexOf(",") + 1));
    };
    r.onerror = () => reject(r.error ?? new Error(`Could not read ${f.name || "the pasted item"}`));
    r.readAsDataURL(f);
  });
}

const EXTENSIONS: Record<string, string> = { jpeg: "jpg", "svg+xml": "svg", quicktime: "mov", mpeg: "mp3", "x-m4a": "m4a" };

/** A copied file keeps its name. An image from the clipboard has none of
 *  its own (the webview calls it image.png), so it is named for when it
 *  was pasted: "Pasted image 2026-12-21 at 14.05.09.png". */
function pastedName(f: File): string {
  if (f.name && !/^image\.[a-z0-9]+$/i.test(f.name)) return f.name;
  const [kind, sub = ""] = f.type.split("/");
  const what = kind === "image" || kind === "video" || kind === "audio" ? kind : "file";
  const ext = EXTENSIONS[sub] ?? (/^[a-z0-9]+$/i.test(sub) ? sub : "bin");
  const d = new Date();
  const two = (n: number) => String(n).padStart(2, "0");
  return `Pasted ${what} ${d.getFullYear()}-${two(d.getMonth() + 1)}-${two(d.getDate())} at ${two(d.getHours())}.${two(d.getMinutes())}.${two(d.getSeconds())}.${ext}`;
}

const FILE_ICON = { image: ImageIcon, video: FilmStripIcon, audio: MusicNotesIcon, document: FileTextIcon };

/** One message. Attachments are opened, shown and accepted on the device
 *  the copy is with. */
function Body({ peer, m, zoom, fail }: { peer: string; m: Message; zoom: (url: string) => void; fail: (e: unknown) => void }) {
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
      <span className="fic"><Icon size={20} /></span>
      <div className="vstack grow" style={{ gap: 3 }}>
        <span className="truncate" style={{ fontWeight: 500 }}>{f.name}</span>
        <span className="faint">{bytes(f.size)}</span>
        {f.available && f.kind === "audio" && <audio src={url} controls preload="metadata" style={{ marginTop: 6, maxWidth: 260 }} />}
        {f.available ? (
          <span className="hstack" style={{ marginTop: 4, gap: 6 }}>
            <button className="btn" onClick={() => { api.openFile(peer, m.id).catch(fail); }}>Open</button>
            <button className="btn" onClick={() => { api.revealFile(peer, m.id).catch(fail); }}>Show in Folder</button>
          </span>
        ) : m.status === "offered" ? (
          // A contact's large file: nothing is downloaded until accepted.
          <span className="hstack" style={{ marginTop: 4, gap: 6 }}>
            <button className="btn" onClick={() => api.acceptFile(peer, m.id).catch(fail)}>Accept</button>
            <button className="btn danger" onClick={() => api.declineFile(peer, m.id).catch(fail)}>Decline</button>
          </span>
        ) : m.status === "receiving" ? <span className="faint">Downloading…</span>
          : m.status === "declined" ? null
          : (m.status === "delivered" || m.status === "read" || m.status === "received")
            // Copied from another of this account's devices, which has the file.
            ? <button className="btn" style={{ alignSelf: "flex-start", marginTop: 4 }} onClick={() => api.fetchCopy(peer, m.id).catch(fail)}>Get from Your Other Device</button>
            : <span className="faint">No longer available</span>}
        {m.status === "awaiting" && <span className="faint">Awaiting acceptance</span>}
        {m.status === "declined" && <span className="faint">Declined</span>}
      </div>
    </div>
  );
}
