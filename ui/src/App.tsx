import { useCallback, useEffect, useRef, useState } from "react";
import {
  ArrowsDownUpIcon, ChatCircleIcon, DevicesIcon, FolderOpenIcon, GearSixIcon, PaperPlaneTiltIcon,
} from "@phosphor-icons/react";
import { api, inTauri, isMac } from "./api";
import { convoOf } from "./lib/convos";
import type { Snapshot, Target } from "./types";
import { Devices } from "./views/Devices";
import { Chat } from "./views/Chat";
import { Browse } from "./views/Browse";
import { Transfers } from "./views/Transfers";
import { SettingsView } from "./views/Settings";
import { SendDialog } from "./components/SendDialog";
import { PromptDialog } from "./components/PromptDialog";
import { Toasts, type Toast } from "./components/Toasts";
import { SignIn } from "./components/SignIn";

export type View = "devices" | "chat" | "browse" | "transfers" | "settings";

/** What views can ask the shell to do. */
export interface Shell {
  snap: Snapshot;
  toast: (text: string, ok?: boolean) => void;
  send: (paths: string[], target?: Target) => void;
  pickAndSend: (target?: Target) => void;
  openChat: (peer: string) => void;
  browse: (peer: string) => void;
  go: (view: View) => void;
}

const params = new URLSearchParams(location.search);

export default function App() {
  const [snap, setSnap] = useState<Snapshot | null>(null);
  const [view, setView] = useState<View>((params.get("view") as View) ?? "devices");
  const [chatPeer, setChatPeer] = useState<string | null>(null);
  const [browsePeer, setBrowsePeer] = useState<string | null>(null);
  const [sending, setSending] = useState<{ paths: string[]; target?: Target; pick?: boolean } | null>(
    params.get("dialog") === "send" ? { paths: ["/Users/you/Documents/Q3-report.pdf", "/Users/you/Photos/Vacation 2026"] } : null,
  );
  const [toasts, setToasts] = useState<Toast[]>([]);
  const [dragging, setDragging] = useState(false);

  // Listeners are registered once; they read current state through refs.
  const viewRef = useRef(view);
  const chatRef = useRef(chatPeer);
  const snapRef = useRef(snap);
  /** The update already announced (one toast per version). */
  const offeredRef = useRef<string | null>(null);
  viewRef.current = view;
  chatRef.current = chatPeer;
  snapRef.current = snap;

  const toast = useCallback((text: string, ok = true, chat?: string) => {
    const id = Math.random();
    setToasts((t) => [...t, { id, text, ok, chat }]);
    setTimeout(() => setToasts((t) => t.filter((x) => x.id !== id)), chat ? 8000 : 5000);
  }, []);

  const send = useCallback((paths: string[], target?: Target) => {
    setSending((cur) => (cur ? { ...cur, paths: [...new Set([...cur.paths, ...paths])], target: target ?? cur.target } : { paths, target }));
  }, []);

  /** "Send Files…": choose files and folders, then the Send dialog. Uses
   *  the OS panel where it can mix both (macOS); elsewhere the Send dialog
   *  opens with the built-in picker. */
  const pickAndSend = useCallback(async (target?: Target) => {
    const paths = await api.pickItems();
    if (paths === null) setSending({ paths: [], target, pick: true });
    else if (paths.length) send(paths, target);
  }, [send]);

  /** Opens the conversation of a device (or person:<id>): a device that's
   *  grouped under a person opens the person's conversation. */
  const openChat = useCallback((peer: string) => {
    setChatPeer(peer.startsWith("person:") ? peer : convoOf(snapRef.current, peer));
    setView("chat");
  }, []);

  useEffect(() => {
    api.state().then(setSnap);
    const subs = [
      api.onState(setSnap),
      // Explorer/Finder "Send with RemoteSync" (and a second launch with paths).
      api.onSendFiles((paths) => send(paths)),
      api.onPickAndSend(() => pickAndSend()),
      api.onNavigate(({ view, peer }) => {
        if (view === "chat" && peer) openChat(peer);
        else setView(view as View);
      }),
      api.onNotice((n) => {
        const id = Math.random();
        const close = () => setToasts((t) => t.filter((x) => x.id !== id));
        const actions = n.kind === "newDevice" && n.key
          ? [{ label: "Remove", run: () => { close(); api.account.remove(n.key!).catch((e) => toast(String(e), false)); } }]
          : [{ label: "Show", run: () => { close(); setView("devices"); } }];
        setToasts((t) => [...t, { id, text: `${n.title}. ${n.body}`, ok: true, actions }]);
        setTimeout(close, 30000);
      }),
      api.onUpdate((u) => {
        // Once per version, when found (not on every check).
        if (!u.available || u.busy || offeredRef.current === u.available) return;
        offeredRef.current = u.available;
        const id = Math.random();
        const close = () => setToasts((t) => t.filter((x) => x.id !== id));
        setToasts((t) => [...t, {
          id, text: `RemoteSync ${u.available} is available.`, ok: true,
          actions: [{ label: "Update", run: () => { close(); setView("settings"); } }],
        }]);
        setTimeout(close, 30000);
      }),
      api.onChatMessage(({ peer, name, preview }) => {
        const convo = convoOf(snapRef.current, peer);
        if (!(viewRef.current === "chat" && chatRef.current === convo)) toast(`${name}: ${preview}`, true, convo);
      }),
      api.onDragDrop((e) => {
        if (e.type === "over") setDragging(true);
        else if (e.type === "leave") setDragging(false);
        else {
          setDragging(false);
          // In a conversation, dropped files become attachments.
          if (viewRef.current === "chat" && chatRef.current) {
            api.sendAttachments(chatRef.current, e.paths).then((skipped) => {
              if (skipped > 0) toast(`${skipped} skipped: folders can't be attached (use Send)`, false);
            });
          } else send(e.paths);
        }
      }),
    ];
    // Deliver queued events (e.g. the Send that launched the app) now.
    Promise.all(subs).then(() => api.ready());
    return () => { subs.forEach((s) => s.then((un) => un())); };
  }, [send, pickAndSend, openChat, toast]);

  if (!snap) return <div className="app" />;

  const shell: Shell = {
    snap, toast, send, pickAndSend, openChat,
    browse: (peer) => { setBrowsePeer(peer); setView("browse"); },
    go: setView,
  };
  const unread = snap.chats.reduce((n, c) => n + c.unread, 0);
  const active = snap.transfers.filter((t) => t.state === "waiting" || t.state === "running").length;
  // Signed in once (also while the server can't be reached): the app;
  // otherwise only the sign-in screen.
  const a = snap.account;
  if (!a.login || a.status === "signedOut" || a.status === "denied") {
    return (
      <div className={`app ${isMac && inTauri ? "mac" : ""}`}>
        {isMac && inTauri && <div className="drag-strip" data-tauri-drag-region />}
        <SignIn shell={shell} />
        <Toasts toasts={toasts} open={() => {}} />
      </div>
    );
  }
  const requests = a.invitesIn.length;
  const nav: [View, string, typeof DevicesIcon, number][] = [
    ["devices", "Devices", DevicesIcon, snap.prompts.length + requests],
    ["chat", "Chat", ChatCircleIcon, unread],
    ["browse", "Browse", FolderOpenIcon, 0],
    ["transfers", "Transfers", ArrowsDownUpIcon, active],
    ["settings", "Settings", GearSixIcon, 0],
  ];

  return (
    <div className={`app ${isMac && inTauri ? "mac" : ""}`}>
      {isMac && inTauri && <div className="drag-strip" data-tauri-drag-region />}
      <aside className="sidebar">
        <div className="brand"><PaperPlaneTiltIcon size={18} weight="bold" /> RemoteSync</div>
        {nav.map(([id, label, Icon, badge]) => (
          <button key={id} className={`nav ${view === id ? "active" : ""}`} onClick={() => setView(id)}>
            <Icon size={16} />
            {label}
            {badge > 0 && <span className="badge">{badge}</span>}
          </button>
        ))}
        <div className="me">
          <div className="name"><span className={`dot ${a.status === "online" ? "ok" : ""}`} />{snap.me.name}</div>
          <div className="faint">@{a.login}{a.status === "online" ? "" : " · offline"}</div>
        </div>
      </aside>
      <main className="content">
        {view === "devices" && <Devices shell={shell} />}
        {view === "chat" && <Chat shell={shell} peer={chatPeer} setPeer={setChatPeer} />}
        {view === "browse" && <Browse shell={shell} peer={browsePeer} setPeer={setBrowsePeer} />}
        {view === "transfers" && <Transfers shell={shell} />}
        {view === "settings" && <SettingsView shell={shell} />}
      </main>

      {sending && (
        <SendDialog
          shell={shell}
          paths={sending.paths}
          target={sending.target}
          pickFirst={sending.pick}
          setPaths={(paths) => setSending((s) => (s ? { ...s, paths } : s))}
          close={() => setSending(null)}
          started={() => { setSending(null); setView("transfers"); }}
        />
      )}
      {snap.prompts[0] && <PromptDialog key={snap.prompts[0].id} prompt={snap.prompts[0]} />}
      <Toasts toasts={toasts} open={(t) => {
        setToasts((all) => all.filter((x) => x.id !== t.id));
        if (t.chat) openChat(t.chat);
      }} />
      {dragging && (
        <div className="dropzone"><div>
          {view === "chat" && chatPeer ? "Drop to send in this chat" : "Drop to send"}
        </div></div>
      )}
    </div>
  );
}
