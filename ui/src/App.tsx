import { useCallback, useEffect, useRef, useState } from "react";
import {
  ArrowsDownUpIcon, CaretDoubleLeftIcon, CaretDoubleRightIcon, ChatCircleIcon, DevicesIcon, FolderOpenIcon,
  GearSixIcon, PaperPlaneTiltIcon,
} from "@phosphor-icons/react";
import { api, inTauri, isMac } from "./api";
import { convoOf } from "./lib/convos";
import { useStored } from "./lib/prefs";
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
import { Avatar } from "./components/Avatar";

export type View = "devices" | "chat" | "browse" | "transfers" | "settings";

/** What views can ask the shell to do. */
export interface Shell {
  snap: Snapshot;
  toast: (text: string, ok?: boolean) => void;
  /** Reports a failed action (its error, as a toast that stays). */
  fail: (e: unknown) => void;
  send: (paths: string[], target?: Target) => void;
  pickAndSend: (target?: Target) => void;
  openChat: (peer: string) => void;
  browse: (peer: string) => void;
  go: (view: View) => void;
  /** Asked before leaving the view (unsaved changes); `null` clears it. */
  setLeaveGuard: (guard: (() => Promise<boolean>) | null) => void;
  /** Shows an incoming offer that was put off with "Later". */
  reviewPrompt: (id: number) => void;
  /** Offers put off with "Later". */
  later: Set<number>;
}

const params = new URLSearchParams(location.search);

/** An error as a sentence ("Error: …" prefixes dropped). */
export const errorText = (e: unknown) => String(e).replace(/^Error:\s*/, "");

export default function App() {
  const [snap, setSnap] = useState<Snapshot | null>(null);
  const [loadError, setLoadError] = useState<string | null>(null);
  const [view, setView] = useState<View>((params.get("view") as View) ?? "devices");
  const [chatPeer, setChatPeer] = useState<string | null>(null);
  const [browsePeer, setBrowsePeer] = useState<string | null>(null);
  const [sending, setSending] = useState<{ paths: string[]; target?: Target; pick?: boolean } | null>(
    params.get("dialog") === "send" ? { paths: ["/Users/you/Documents/Q3-report.pdf", "/Users/you/Photos/Vacation 2026"] } : null,
  );
  const [toasts, setToasts] = useState<Toast[]>([]);
  const [dragging, setDragging] = useState(false);
  const [collapsed, setCollapsed] = useStored("ui.sidebarCollapsed", false);
  const [later, setLater] = useState<Set<number>>(new Set());
  const leaveGuard = useRef<(() => Promise<boolean>) | null>(null);

  // Listeners are registered once; they read current state through refs.
  const viewRef = useRef(view);
  const chatRef = useRef(chatPeer);
  const snapRef = useRef(snap);
  /** The update already announced (one toast per version). */
  const offeredRef = useRef<string | null>(null);
  viewRef.current = view;
  chatRef.current = chatPeer;
  snapRef.current = snap;

  const dismiss = useCallback((id: number) => setToasts((t) => t.filter((x) => x.id !== id)), []);
  const toast = useCallback((text: string, ok = true, chat?: string) => {
    const id = Math.random();
    setToasts((t) => [...t.slice(-4), { id, text, ok, chat }]);
    // Errors stay until dismissed: they may need reading.
    if (ok) setTimeout(() => dismiss(id), chat ? 8000 : 5000);
  }, [dismiss]);
  const fail = useCallback((e: unknown) => toast(errorText(e), false), [toast]);

  /** Changes view, unless the current one has unsaved changes the user keeps. */
  const go = useCallback(async (next: View) => {
    if (next === viewRef.current) return;
    if (leaveGuard.current && !(await leaveGuard.current())) return;
    leaveGuard.current = null;
    setView(next);
  }, []);

  const send = useCallback((paths: string[], target?: Target) => {
    setSending((cur) => (cur ? { ...cur, paths: [...new Set([...cur.paths, ...paths])], target: target ?? cur.target } : { paths, target }));
  }, []);

  /** "Send Files…": choose files and folders, then the Send dialog. Uses
   *  the OS panel where it can mix both (macOS); elsewhere the Send dialog
   *  opens with the built-in picker. */
  const pickAndSend = useCallback(async (target?: Target) => {
    try {
      const paths = await api.pickItems();
      if (paths === null) setSending({ paths: [], target, pick: true });
      else if (paths.length) send(paths, target);
    } catch (e) {
      fail(e);
    }
  }, [send, fail]);

  /** Opens the conversation of a device (or person:<id>): a device that's
   *  grouped under a person opens the person's conversation. */
  const openChat = useCallback((peer: string) => {
    setChatPeer(peer.startsWith("person:") ? peer : convoOf(snapRef.current, peer));
    go("chat");
  }, [go]);

  const load = useCallback(() => {
    setLoadError(null);
    api.state().then(setSnap).catch((e) => setLoadError(errorText(e)));
  }, []);

  useEffect(() => {
    load();
    const signedIn = () => {
      const a = snapRef.current?.account;
      return !!a?.login && a.status !== "signedOut" && a.status !== "denied";
    };
    const subs = [
      api.onState((s) => { setSnap(s); setLoadError(null); }),
      // Explorer/Finder "Send with RemoteSync" (and a second launch with paths).
      api.onSendFiles((paths) => send(paths)),
      api.onPickAndSend(() => pickAndSend()),
      api.onNavigate(({ view, peer }) => {
        if (view === "chat" && peer) openChat(peer);
        else go(view as View);
      }),
      api.onNotice((n) => {
        const id = Math.random();
        const close = () => dismiss(id);
        const actions = n.kind === "newDevice" && n.key
          ? [{ label: "Remove", run: () => { close(); api.account.remove(n.key!).catch(fail); } }]
          : [{ label: "Show", run: () => { close(); go("devices"); } }];
        setToasts((t) => [...t, { id, text: `${n.title}. ${n.body}`, ok: true, actions }]);
        setTimeout(close, 30000);
      }),
      api.onUpdate((u) => {
        // Once per version, when found (not on every check).
        if (!u.available || u.busy || offeredRef.current === u.available) return;
        offeredRef.current = u.available;
        const id = Math.random();
        const close = () => dismiss(id);
        setToasts((t) => [...t, {
          id, text: `RemoteSync ${u.available} is available.`, ok: true,
          actions: [{ label: "Update", run: () => { close(); go("settings"); } }],
        }]);
        setTimeout(close, 30000);
      }),
      api.onChatMessage(({ peer, name, preview }) => {
        const convo = convoOf(snapRef.current, peer);
        if (!(viewRef.current === "chat" && chatRef.current === convo)) toast(`${name}: ${preview}`, true, convo);
      }),
      api.onDragDrop((e) => {
        // Before signing in there's nowhere to send to.
        if (!signedIn()) return setDragging(false);
        if (e.type === "over") setDragging(true);
        else if (e.type === "leave") setDragging(false);
        else {
          setDragging(false);
          // In a conversation, dropped files become attachments.
          if (viewRef.current === "chat" && chatRef.current) {
            api.sendAttachments(chatRef.current, e.paths).then((skipped) => {
              if (skipped > 0) toast(`${skipped === 1 ? "A folder wasn't" : `${skipped} folders weren't`} attached: use Send for folders`, false);
            }).catch(fail);
          } else send(e.paths);
        }
      }),
    ];
    // Deliver queued events (e.g. the Send that launched the app) now.
    Promise.all(subs).then(() => api.ready()).catch(fail);
    return () => { subs.forEach((s) => s.then((un) => un())); };
  }, [send, pickAndSend, openChat, toast, fail, dismiss, go, load]);

  if (!snap) {
    return (
      <div className="app">
        {loadError && (
          <div className="signin"><div className="signin-card">
            <div style={{ fontWeight: 600, marginBottom: 6 }}>RemoteSync couldn't start</div>
            <div className="error" style={{ marginBottom: 14 }}>{loadError}</div>
            <button className="btn primary" onClick={load}>Try Again</button>
          </div></div>
        )}
      </div>
    );
  }

  const shell: Shell = {
    snap, toast, fail, send, pickAndSend, openChat, go, later,
    browse: (peer) => { setBrowsePeer(peer); go("browse"); },
    setLeaveGuard: (g) => { leaveGuard.current = g; },
    reviewPrompt: (id) => setLater((s) => { const n = new Set(s); n.delete(id); return n; }),
  };
  const toastsEl = (
    <Toasts toasts={toasts} dismiss={(t) => dismiss(t.id)} open={(t) => { dismiss(t.id); if (t.chat) openChat(t.chat); }} />
  );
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
        {toastsEl}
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
  const prompt = snap.prompts.find((p) => !later.has(p.id));
  const online = a.status === "online";

  return (
    <div className={`app ${isMac && inTauri ? "mac" : ""}`}>
      {isMac && inTauri && <div className="drag-strip" data-tauri-drag-region />}
      <aside className={`sidebar ${collapsed ? "collapsed" : ""}`}>
        <div className="brand"><PaperPlaneTiltIcon size={18} weight="bold" /><span className="brand-name">RemoteSync</span></div>
        {nav.map(([id, label, Icon, badge]) => (
          <button key={id} className={`nav ${view === id ? "active" : ""}`} onClick={() => go(id)}
            title={collapsed ? (badge > 0 ? `${label} (${badge})` : label) : undefined} aria-label={label}>
            <Icon size={16} />
            <span className="label">{label}</span>
            {badge > 0 && <span className="badge">{badge}</span>}
          </button>
        ))}
        <div className="me">
          <button className="btn ghost icon sidebar-toggle" onClick={() => setCollapsed(!collapsed)}
            title={collapsed ? "Expand sidebar" : "Collapse sidebar"} aria-label={collapsed ? "Expand sidebar" : "Collapse sidebar"}>
            {collapsed ? <CaretDoubleRightIcon size={14} /> : <CaretDoubleLeftIcon size={14} />}
          </button>
          <div className="me-card" title={`${snap.me.name} · @${a.login} · ${online ? "online" : "offline"}`}>
            <Avatar id={a.id} login={a.login} online={online} size={30} />
            <div className="vstack me-text" style={{ minWidth: 0 }}>
              <span className="me-name">{snap.me.name}</span>
              <span className="faint me-login">@{a.login}{online ? "" : " · offline"}</span>
            </div>
          </div>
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
          started={() => { setSending(null); go("transfers"); }}
        />
      )}
      {prompt && (
        <PromptDialog key={prompt.id} prompt={prompt} fail={fail}
          later={() => setLater((s) => new Set(s).add(prompt.id))} />
      )}
      {toastsEl}
      {dragging && (
        <div className="dropzone"><div>
          {view === "chat" && chatPeer ? "Drop to send in this chat" : "Drop to send"}
        </div></div>
      )}
    </div>
  );
}
