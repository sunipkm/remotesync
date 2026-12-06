import { useEffect, useLayoutEffect, useRef, useState } from "react";
import {
  CheckIcon, ClockIcon, DotsThreeIcon, FileTextIcon, FilmStripIcon, ImageIcon, MusicNotesIcon,
  PaperPlaneRightIcon, PaperclipIcon,
} from "@phosphor-icons/react";
import { api } from "../api";
import type { Shell } from "../App";
import type { Message } from "../types";
import { ContextMenu, Menu, type MenuItem } from "../components/Menu";
import { bytes, day, rate, time } from "../lib/format";
import { splitLinks } from "../lib/links";

export function Chat({ shell, peer, setPeer }: { shell: Shell; peer: string | null; setPeer: (p: string) => void }) {
  const { snap } = shell;
  const current = peer && snap.peers.some((p) => p.id === peer) ? peer : snap.peers[0]?.id ?? null;
  useEffect(() => { if (current && current !== peer) setPeer(current); }, [current, peer, setPeer]);

  if (snap.peers.length === 0) {
    return (
      <>
        <div className="view-header"><h1>Chat</h1></div>
        <div className="empty">Pair with a device to chat</div>
      </>
    );
  }

  const convos = [...snap.peers].sort((a, b) => {
    const la = snap.chats.find((c) => c.peer === a.id)?.last?.ts ?? 0;
    const lb = snap.chats.find((c) => c.peer === b.id)?.last?.ts ?? 0;
    return lb - la;
  });

  return (
    <div className="chat">
      <div className="chat-list">
        <div className="view-header"><h1>Chat</h1></div>
        <div className="scroll">
          {convos.map((p) => {
            const c = snap.chats.find((x) => x.peer === p.id);
            const preview = c?.last ? (c.last.outgoing ? `You: ${c.last.preview}` : c.last.preview) : "";
            return (
              <div key={p.id} className={`row clickable ${current === p.id ? "selected" : ""}`} style={{ border: 0, minHeight: 52 }} onClick={() => setPeer(p.id)}>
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
      {current && <Conversation key={current} shell={shell} peer={current} />}
    </div>
  );
}

function Conversation({ shell, peer }: { shell: Shell; peer: string }) {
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
          { label: "Clear History", danger: true, onClick: () => api.clearChat(peer) },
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
                <Body peer={peer} m={m} zoom={setLightbox} />
                {m.progress != null && m.status === "sending" && (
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

function Body({ peer, m, zoom }: { peer: string; m: Message; zoom: (url: string) => void }) {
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
        ) : <span className="faint">File not available</span>}
      </div>
    </div>
  );
}
