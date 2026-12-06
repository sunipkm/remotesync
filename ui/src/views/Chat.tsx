import { useEffect, useLayoutEffect, useRef, useState } from "react";
import {
  CheckIcon, ClockIcon, DotsThreeIcon, FileTextIcon, FilmStripIcon, ImageIcon, MusicNotesIcon,
  NotePencilIcon, PaperPlaneRightIcon, PaperclipIcon,
} from "@phosphor-icons/react";
import { api } from "../api";
import type { Shell } from "../App";
import type { Message } from "../types";
import { ContextMenu, Menu, type MenuItem } from "../components/Menu";
import { bytes, day, rate, time } from "../lib/format";
import { splitLinks } from "../lib/links";

export function Chat({ shell, peer, setPeer }: { shell: Shell; peer: string | null; setPeer: (p: string | null) => void }) {
  const { snap } = shell;
  const [listMenu, setListMenu] = useState<{ at: { x: number; y: number }; peer: string } | null>(null);
  const lastTs = (id: string) => snap.chats.find((c) => c.peer === id)?.last?.ts ?? null;
  // Conversations with history, newest first, plus the one being viewed
  // (opened from Devices or New Chat before its first message).
  const convos = snap.peers
    .filter((p) => lastTs(p.id) !== null || p.id === peer)
    .sort((a, b) => (lastTs(b.id) ?? Infinity) - (lastTs(a.id) ?? Infinity));
  const current = peer && snap.peers.some((p) => p.id === peer) ? peer : convos[0]?.id ?? null;
  useEffect(() => { if (current !== peer) setPeer(current); }, [current, peer, setPeer]);

  if (snap.peers.length === 0) {
    return (
      <>
        <div className="view-header"><h1>Chat</h1></div>
        <div className="empty">Pair with a device to chat</div>
      </>
    );
  }

  const others = snap.peers.filter((p) => !convos.some((c) => c.id === p.id));
  const newChat = others.length > 0 && (
    <Menu button={<NotePencilIcon size={17} />} items={others.map((p) => ({ label: p.name, onClick: () => setPeer(p.id) }))} />
  );

  const remove = async (id: string) => {
    const name = snap.peers.find((p) => p.id === id)?.name ?? "this device";
    const ok = await api.confirm(
      `Messages and attachments received from ${name} will be deleted from this device.`,
      `Delete chat with ${name}?`,
      "Delete",
    );
    if (!ok) return;
    try {
      await api.deleteChat(id);
      if (id === current) setPeer(convos.find((c) => c.id !== id)?.id ?? null);
    } catch (e) {
      shell.toast(String(e), false);
    }
  };

  return (
    <div className="chat">
      <div className="chat-list">
        <div className="view-header"><h1 className="grow">Chat</h1>{newChat}</div>
        <div className="scroll">
          {convos.length === 0 && <div className="empty">No conversations</div>}
          {convos.map((p) => {
            const c = snap.chats.find((x) => x.peer === p.id);
            const preview = c?.last ? (c.last.outgoing ? `You: ${c.last.preview}` : c.last.preview) : "";
            return (
              <div
                key={p.id}
                className={`row clickable ${current === p.id ? "selected" : ""}`}
                style={{ border: 0, minHeight: 52 }}
                onClick={() => setPeer(p.id)}
                onContextMenu={(e) => { e.preventDefault(); setListMenu({ at: { x: e.clientX, y: e.clientY }, peer: p.id }); }}
              >
                <span className={`dot ${p.online ? "ok" : ""}`} />
                <div className="vstack grow">
                  <span className="truncate" style={{ fontWeight: 500 }}>{p.name}</span>
                  <span className="faint truncate">{preview}</span>
                </div>
                {!!c?.unread && <span style={{ color: "var(--accent)", fontWeight: 600, fontSize: 11 }}>{c.unread}</span>}
              </div>
            );
          })}
        </div>
      </div>
      {current
        ? <Conversation key={current} shell={shell} peer={current} onDelete={() => remove(current)} />
        : <div className="convo"><div className="empty" style={{ margin: "auto" }}>Select a conversation</div></div>}
      {listMenu && (
        <ContextMenu at={listMenu.at} close={() => setListMenu(null)} items={[
          { label: "Delete Chat", danger: true, onClick: () => remove(listMenu.peer) },
        ]} />
      )}
    </div>
  );
}

function Conversation({ shell, peer, onDelete }: { shell: Shell; peer: string; onDelete: () => void }) {
  const { snap } = shell;
  const info = snap.peers.find((p) => p.id === peer)!;
  const [messages, setMessages] = useState<Message[]>([]);
  const [text, setText] = useState("");
  const [menu, setMenu] = useState<{ at: { x: number; y: number }; items: MenuItem[] } | null>(null);
  const [lightbox, setLightbox] = useState<string | null>(null);
  const listRef = useRef<HTMLDivElement>(null);
  const stick = useRef(true);
  const inputRef = useRef<HTMLTextAreaElement>(null);

  // Refresh on every state push (new messages, delivery status, upload progress).
  useEffect(() => { api.messages(peer).then(setMessages); }, [peer, snap]);
  // Viewing it reads it.
  const unread = snap.chats.find((c) => c.peer === peer)?.unread ?? 0;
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
    api.sendText(peer, t);
    setText("");
    stick.current = true;
  };
  const attach = async () => {
    const paths = await api.pickFiles();
    if (!paths.length) return;
    const skipped = await api.sendAttachments(peer, paths);
    if (skipped) shell.toast(`${skipped} skipped: folders can't be attached (use Send)`, false);
  };

  const contextItems = (m: Message): MenuItem[] => [
    ...(m.text ? [{ label: "Copy", onClick: () => navigator.clipboard.writeText(m.text!) }] : []),
    ...(m.file?.available ? [
      { label: "Open", onClick: () => api.openFile(peer, m.id) },
      { label: "Show in Folder", onClick: () => api.revealFile(peer, m.id) },
    ] : []),
    { label: "Delete", danger: true, onClick: () => api.deleteMessage(peer, m.id) },
  ];

  let lastDay = "";
  return (
    <div className="convo">
      <div className="convo-head">
        <span className={`dot ${info.online ? "ok" : ""}`} />
        <span style={{ fontWeight: 600, fontSize: 15 }}>{info.name}</span>
        <span className="faint grow">{info.online ? "online" : "offline"}</span>
        <Menu button={<DotsThreeIcon size={18} />} items={[
          { label: "Send Folder…", onClick: async () => { const d = await api.pickFolders(); if (d.length) shell.send(d, { device: peer }); } },
          { label: "Delete Chat…", danger: true, onClick: onDelete },
        ]} />
      </div>
      <div
        ref={listRef}
        className="messages"
        onScroll={(e) => { const el = e.currentTarget; stick.current = el.scrollHeight - el.scrollTop - el.clientHeight < 40; }}
      >
        {messages.length === 0 && <div className="empty" style={{ alignSelf: "center", marginTop: 20 }}>No messages yet</div>}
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
                <Body peer={peer} m={m} zoom={setLightbox} fail={(e) => shell.toast(String(e), false)} />
                {m.progress != null && (m.status === "sending" || m.status === "receiving") && (
                  <div style={{ width: 200 }}>
                    <div className="bar"><div style={{ width: `${m.progress * 100}%` }} /></div>
                    <div className="faint">{Math.round(m.progress * 100)}%{m.rate ? ` · ${rate(m.rate)}` : ""}</div>
                  </div>
                )}
                <div className="meta-line">
                  {time(m.ts)}
                  {m.outgoing && m.status === "sending" && <ClockIcon size={12} />}
                  {m.outgoing && m.status === "sent" && <CheckIcon size={12} aria-label="Delivered" />}
                  {m.status === "failed" && <>
                    <span className="danger">{m.error}</span>
                    <a onClick={() => api.retry(peer, m.id)}>Retry</a>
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
          placeholder="Message"
          onChange={(e) => setText(e.target.value)}
          onKeyDown={(e) => { if (e.key === "Enter" && !e.shiftKey && !e.nativeEvent.isComposing) { e.preventDefault(); send(); } }}
        />
        <button className="btn primary icon" title="Send (Enter)" disabled={!text.trim()} onClick={send}><PaperPlaneRightIcon size={16} /></button>
      </div>
      {menu && <ContextMenu at={menu.at} items={menu.items} close={() => setMenu(null)} />}
      {lightbox && <div className="lightbox" onClick={() => setLightbox(null)}><img src={lightbox} alt="" /></div>}
    </div>
  );
}

const FILE_ICON = { image: ImageIcon, video: FilmStripIcon, audio: MusicNotesIcon, document: FileTextIcon };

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
      <Icon size={26} />
      <div className="vstack grow">
        <span className="truncate" style={{ fontWeight: 500 }}>{f.name}</span>
        <span className="faint">{bytes(f.size)}</span>
        {f.available && f.kind === "audio" && <audio src={url} controls preload="metadata" style={{ marginTop: 6, maxWidth: 260 }} />}
        {f.available ? (
          <span className="hstack" style={{ marginTop: 4, gap: 12 }}>
            <a onClick={() => api.openFile(peer, m.id)}>Open</a>
            <a onClick={() => api.revealFile(peer, m.id)}>Show in Folder</a>
          </span>
        ) : m.status === "offered" ? (
          // A contact's large file: nothing is downloaded until accepted.
          <span className="hstack" style={{ marginTop: 4, gap: 12 }}>
            <a onClick={() => api.acceptFile(peer, m.id).catch(fail)}>Accept</a>
            <a className="danger" onClick={() => api.declineFile(peer, m.id).catch(fail)}>Decline</a>
          </span>
        ) : m.status === "receiving" ? <span className="faint">Downloading…</span>
          : m.status === "declined" ? null
          : <span className="faint">File not available</span>}
        {m.status === "awaiting" && <span className="faint">Waiting for them to accept</span>}
        {m.status === "declined" && <span className="faint">Declined</span>}
      </div>
    </div>
  );
}
