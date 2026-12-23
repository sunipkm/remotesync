import { useCallback, useEffect, useRef, useState } from "react";
import { ChatCircleIcon } from "@phosphor-icons/react";
import { api } from "./api";
import { conversations, convoOf } from "./lib/convos";
import { LIST_MAX, LIST_MIN, MAIN_MIN, SNAP_BELOW, THIRD_MIN, columnsFor, useWindowWidth, type Columns } from "./lib/layout";
import { useStored } from "./lib/prefs";
import type { Snapshot, Target } from "./types";
import { ChatList } from "./views/ChatList";
import { Conversation } from "./views/Conversation";
import { People } from "./views/People";
import { CapsPage, DevicePage, DevicesTab, ManagedCapsPage, NewKeyDialog, NewKeyPage } from "./views/DevicesTab";
import { TransferPage, TransfersList } from "./views/Transfers";
import { SettingsList, SettingsPageView, type SettingsPage } from "./views/Settings";
import { BrowsePage } from "./views/Browse";
import { SendDialog } from "./components/SendDialog";
import { PromptDialog } from "./components/PromptDialog";
import { CallBar, type CallView } from "./components/CallBar";
import { Toasts, type Toast } from "./components/Toasts";
import { SignIn } from "./components/SignIn";
import { TabBubble } from "./components/TabBubble";
import { InfoPanel } from "./components/InfoPanel";
import { Modal, TextDialog } from "./components/Modal";
import { useTrayAccent } from "./components/AppMark";

export type Tab = "chats" | "people" | "devices" | "transfers" | "settings";

/** What the main column shows. */
export type Route =
  | { kind: "chat"; key: string }
  | { kind: "device"; id: string }
  /** A managed device's capabilities, a level below its page. */
  | { kind: "caps"; id: string }
  /** A new managed device key: its capabilities first. */
  | { kind: "newKey"; name: string; hours: number }
  /** To an admin: a managed device's capabilities (any account's). */
  | { kind: "managedCaps"; key: string }
  | { kind: "transfer"; id: number }
  | { kind: "settings"; page: SettingsPage }
  | { kind: "browse"; peer: string | null };

/** What screens can ask the shell to do. */
export interface Shell {
  snap: Snapshot;
  columns: Columns;
  toast: (text: string, ok?: boolean) => void;
  /** Reports a failed action (its error, as a toast that stays). */
  fail: (e: unknown) => void;
  /** Calls `devices` (IDs, which all ring), shown as `name`. */
  startCall: (devices: string[], name: string) => void;
  /** A call is in progress (or ringing). */
  inCall: boolean;
  send: (paths: string[], target?: Target) => void;
  pickAndSend: (target?: Target) => void;
  /** A device's or a person's (`person:<id>`) conversation. */
  openChat: (peer: string) => void;
  open: (route: Route) => void;
  /** One column: back to the list (Browse: back to where it was opened). */
  back: () => void;
  browse: (peer: string) => void;
  go: (tab: Tab) => void;
  toggleInfo: () => void;
  addCollaborator: () => void;
  pinned: string[];
  isPinned: (key: string) => boolean;
  togglePin: (key: string) => void;
  /** Snaps the list to avatars, or back. */
  setNarrow: (v: boolean) => void;
  /** Asked before leaving a page (unsaved changes); `null` clears it. */
  setLeaveGuard: (guard: (() => Promise<boolean>) | null) => void;
  /** Shows an incoming offer that was put off with "Later". */
  reviewPrompt: (id: number) => void;
  /** Offers put off with "Later". */
  later: Set<number>;
}

const params = new URLSearchParams(location.search);
const TABS: Tab[] = ["chats", "people", "devices", "transfers", "settings"];

/** An error as a sentence ("Error: …" prefixes dropped). */
export const errorText = (e: unknown) => String(e).replace(/^Error:\s*/, "");

export default function App() {
  const [snap, setSnap] = useState<Snapshot | null>(null);
  const [loadError, setLoadError] = useState<string | null>(null);
  const [tab, setTab] = useState<Tab>(TABS.includes(params.get("tab") as Tab) ? (params.get("tab") as Tab) : "chats");
  const [route, setRoute] = useState<Route | null>(null);
  const [prevRoute, setPrevRoute] = useState<Route | null>(null);
  /** One column: the main column shows instead of the list. */
  const [detail, setDetail] = useState(false);
  const [info, setInfo] = useState(params.get("info") === "1");
  const [listWidth, setListWidth] = useStored("ui.listWidth", 300);
  const [narrow, setNarrowState] = useStored("ui.listNarrow", false);
  const [pinned, setPinned] = useStored<string[]>("chat.pinned", []);
  const [adding, setAdding] = useState(false);
  const [sending, setSending] = useState<{ paths: string[]; target?: Target; pick?: boolean } | null>(
    params.get("dialog") === "send" ? { paths: ["/Users/you/Documents/Q3-report.pdf", "/Users/you/Photos/Vacation 2026"] } : null,
  );
  const [toasts, setToasts] = useState<Toast[]>([]);
  const [call, setCall] = useState<CallView | null>(null);
  /** Calls ringing here: their toasts, to take away when they stop. */
  const ringing = useRef(new Map<number, number>());
  const [dragging, setDragging] = useState(false);
  const [resizing, setResizing] = useState(false);
  const [later, setLater] = useState<Set<number>>(new Set());
  const leaveGuard = useRef<(() => Promise<boolean>) | null>(null);
  const width = useWindowWidth();
  const columns = columnsFor(width);
  useTrayAccent();

  // The window's title says who's signed in: "RemoteSync @ <login>".
  const account = snap?.account;
  const titleLogin = account?.login && account.status !== "signedOut" && account.status !== "denied" ? account.login : null;
  useEffect(() => {
    api.setWindowTitle(titleLogin ? `RemoteSync @ ${titleLogin}` : "RemoteSync").catch(() => {});
  }, [titleLogin]);

  // Listeners are registered once; they read current state through refs.
  const routeRef = useRef(route);
  const snapRef = useRef(snap);
  const visibleRef = useRef(false);
  const offeredRef = useRef<string | null>(null);
  routeRef.current = route;
  snapRef.current = snap;

  const dismiss = useCallback((id: number) => setToasts((t) => t.filter((x) => x.id !== id)), []);
  const toast = useCallback((text: string, ok = true, chat?: string) => {
    const id = Math.random();
    setToasts((t) => [...t.slice(-4), { id, text, ok, chat }]);
    // Errors stay until dismissed: they may need reading.
    if (ok) setTimeout(() => dismiss(id), chat ? 8000 : 5000);
  }, [dismiss]);
  const fail = useCallback((e: unknown) => toast(errorText(e), false), [toast]);

  /** Runs `f` unless a page has unsaved changes the user keeps. */
  const guarded = useCallback(async (f: () => void) => {
    if (leaveGuard.current && !(await leaveGuard.current())) return;
    leaveGuard.current = null;
    f();
  }, []);

  const go = useCallback((next: Tab) => {
    guarded(() => {
      setTab(next);
      setDetail(false);
      // Settings shows a page beside its list (two columns).
      if (next === "settings" && routeRef.current?.kind !== "settings") setRoute({ kind: "settings", page: "general" });
    });
  }, [guarded]);

  const open = useCallback((r: Route) => {
    guarded(() => {
      if (r.kind === "browse") setPrevRoute(routeRef.current);
      setRoute(r);
      setDetail(true);
    });
  }, [guarded]);

  const back = useCallback(() => {
    guarded(() => {
      const r = routeRef.current;
      if (r?.kind === "browse") {
        setRoute(prevRoute);
        if (!prevRoute) setDetail(false);
      } else if (r?.kind === "caps") setRoute({ kind: "device", id: r.id });
      else if (r?.kind === "managedCaps") setRoute({ kind: "settings", page: "managed" });
      else setDetail(false);
    });
  }, [guarded, prevRoute]);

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

  /** A device grouped under a person opens the person's conversation. */
  const openChat = useCallback((peer: string) => {
    open({ kind: "chat", key: peer.startsWith("person:") ? peer : convoOf(snapRef.current, peer) });
  }, [open]);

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
        if (view === "chat" && peer) { setTab("chats"); openChat(peer); }
        else if (view === "devices") go("devices");
        else if (view === "transfers") go("transfers");
        else if (view === "settings") go("settings");
        else go("chats");
      }),
      api.onCallGone((callId) => {
        const toastId = ringing.current.get(callId);
        if (toastId !== undefined) dismiss(toastId);
        ringing.current.delete(callId);
      }),
      api.onCall((c) => {
        if (c.state === "ended") {
          setCall(null);
          if (c.why) toast(`Call with ${c.peer}: ${c.why}`, false);
          return;
        }
        if (c.state === "sharing" && !c.on && c.why) toast(c.why, false);
        if (c.state === "controlRequested") {
          const id = Math.random();
          const close = () => dismiss(id);
          setToasts((t) => [...t, {
            id, ok: true,
            text: `${c.peer} asks to control your shared screen. Take Back Control, in the call bar, ends it at any time.`,
            actions: [
              { label: "Allow", run: () => { close(); api.calls.answerControl(true).catch(fail); } },
              { label: "Decline", run: () => { close(); api.calls.answerControl(false).catch(fail); } },
            ],
          }]);
          return;
        }
        setCall((now) => {
          const base: CallView = now ?? { peer: c.peer, state: "calling", since: null, muted: false, peerMuted: false };
          if (c.state === "ringing") return { ...base, peer: c.peer, state: "ringing" };
          if (c.state === "connected") return { ...base, peer: c.peer, state: "connected", since: Date.now() };
          if (c.state === "sharing") return { ...base, sharing: c.on, controlled: c.on && base.controlled };
          if (c.state === "controlled") return { ...base, controlled: c.on };
          return { ...base, peerMuted: c.muted };
        });
      }),
      api.onNotice((n) => {
        const id = Math.random();
        const close = () => dismiss(id);
        const remove = { label: "Remove", run: () => { close(); api.account.remove(n.key!).catch(fail); } };
        if (n.kind === "call" && n.key) {
          const callId = Number(n.key);
          ringing.current.set(callId, id);
          const from = n.body;
          setToasts((t) => [...t, {
            id, text: n.title, ok: true, actions: [
              { label: "Accept", run: () => { close(); setCall({ peer: from, state: "connected", since: null, muted: false, peerMuted: false }); api.calls.answer(callId, from).catch(fail); } },
              { label: "Decline", run: () => { close(); api.calls.decline(callId).catch(fail); } },
            ],
          }]);
          setTimeout(close, 45000);
          return;
        }
        const actions = n.kind === "deviceWaiting" && n.key
          ? [{ label: "Approve", run: () => { close(); api.account.approve(n.key!).catch(fail); } }, remove]
          : n.kind === "newDevice" && n.key
            ? [remove]
            : [{ label: "Show", run: () => { close(); go(n.kind === "newDevice" || n.kind === "deviceWaiting" ? "devices" : "people"); } }];
        setToasts((t) => [...t, { id, text: n.body ? `${n.title}. ${n.body}` : n.title, ok: true, actions }]);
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
          actions: [{ label: "Update", run: () => { close(); setTab("settings"); open({ kind: "settings", page: "about" }); } }],
        }]);
        setTimeout(close, 30000);
      }),
      api.onChatMessage(({ peer, name, preview }) => {
        const convo = convoOf(snapRef.current, peer);
        const r = routeRef.current;
        if (!(visibleRef.current && r?.kind === "chat" && r.key === convo)) toast(`${name}: ${preview}`, true, convo);
      }),
      api.onDragDrop((e) => {
        // Before signing in there's nowhere to send to.
        if (!signedIn()) return setDragging(false);
        if (e.type === "over") setDragging(true);
        else if (e.type === "leave") setDragging(false);
        else {
          setDragging(false);
          // In a conversation, dropped files become attachments.
          const r = routeRef.current;
          if (visibleRef.current && r?.kind === "chat") {
            api.sendAttachments(r.key, e.paths).then((skipped) => {
              if (skipped > 0) toast(`${skipped === 1 ? "A folder was" : `${skipped} folders were`} not attached. Use Send for folders.`, false);
            }).catch(fail);
          } else send(e.paths);
        }
      }),
    ];
    // Deliver queued events (e.g. the Send that launched the app) now.
    Promise.all(subs).then(() => api.ready()).catch(fail);
    return () => { subs.forEach((s) => s.then((un) => un())); };
  }, [send, pickAndSend, openChat, toast, fail, dismiss, go, open, load]);

  // Dragging the list's edge: wider or narrower, or snapped to avatars.
  useEffect(() => {
    if (!resizing) return;
    const move = (e: MouseEvent) => {
      if (e.clientX < SNAP_BELOW) { setNarrowState(true); return; }
      setNarrowState(false);
      setListWidth(Math.round(Math.min(Math.max(e.clientX, LIST_MIN), Math.min(LIST_MAX, window.innerWidth - MAIN_MIN))));
    };
    const up = () => setResizing(false);
    window.addEventListener("mousemove", move);
    window.addEventListener("mouseup", up);
    document.body.style.cursor = "col-resize";
    return () => {
      window.removeEventListener("mousemove", move);
      window.removeEventListener("mouseup", up);
      document.body.style.cursor = "";
    };
  }, [resizing]); // eslint-disable-line react-hooks/exhaustive-deps

  if (!snap) {
    return (
      <div className="app">
        {loadError && (
          <div className="signin"><div className="signin-card">
            <h1>RemoteSync could not start</h1>
            <div className="error">{loadError}</div>
            <button className="btn primary" onClick={load}>Try Again</button>
          </div></div>
        )}
      </div>
    );
  }

  const isPinned = (k: string) => pinned.includes(k);
  const shell: Shell = {
    snap, columns, toast, fail, send, pickAndSend, openChat, open, back, go, later, pinned, isPinned,
    browse: (peer) => open({ kind: "browse", peer }),
    startCall: (devices, name) => {
      setCall({ peer: name, state: "calling", since: null, muted: false, peerMuted: false });
      api.calls.place(devices, name).catch((e) => { setCall(null); fail(e); });
    },
    inCall: call !== null,
    toggleInfo: () => setInfo((v) => !v),
    addCollaborator: () => setAdding(true),
    togglePin: (k) => setPinned(isPinned(k) ? pinned.filter((x) => x !== k) : [...pinned, k]),
    setNarrow: setNarrowState,
    setLeaveGuard: (g) => { leaveGuard.current = g; },
    reviewPrompt: (id) => setLater((s) => { const n = new Set(s); n.delete(id); return n; }),
  };
  const toastsEl = (
    <Toasts toasts={toasts} dismiss={(t) => dismiss(t.id)} open={(t) => { dismiss(t.id); if (t.chat) { setTab("chats"); openChat(t.chat); } }} />
  );
  // Signed in once (also while the server can't be reached): the app;
  // otherwise only the sign-in screen.
  const a = snap.account;
  if (!a.login || a.status === "signedOut" || a.status === "denied") {
    return (
      <div className="app">
        <SignIn shell={shell} />
        {toastsEl}
      </div>
    );
  }

  // What's open: the route, else (two columns) the first conversation.
  const all = conversations(snap);
  const mine = `person:${a.id}`;
  let shown: Route | null = route;
  if (shown?.kind === "chat" && !all.some((c) => c.key === (shown as { key: string }).key)) shown = null;
  if (!shown && columns === "two" && tab === "chats" && all.length) {
    shown = { kind: "chat", key: all.find((c) => c.key === mine)?.key ?? all[0].key };
  }
  const listVisible = columns === "two" || !detail || !shown;
  const mainVisible = columns === "two" || (detail && !!shown);
  visibleRef.current = mainVisible;
  const convo = shown?.kind === "chat" ? all.find((c) => c.key === shown.key) ?? null : null;
  const snapped = narrow && columns === "two" && tab === "chats";
  const listW = Math.min(Math.max(listWidth, LIST_MIN), Math.max(LIST_MIN, width - MAIN_MIN));
  const listPx = snapped ? 64 : listW;
  const third = columns === "two" && width >= listPx + MAIN_MIN + THIRD_MIN;
  const infoShown = info && !!convo && mainVisible;

  const putOff = snap.prompts.filter((p) => later.has(p.id)).length;
  const badges: Partial<Record<Tab, number>> = {
    chats: snap.chats.reduce((n, c) => n + c.unread, 0),
    people: a.invitesIn.length + putOff,
    transfers: snap.transfers.filter((t) => t.state === "waiting" || t.state === "running").length,
  };
  const prompt = snap.prompts.find((p) => !later.has(p.id));
  const current = {
    chat: shown?.kind === "chat" ? shown.key : null,
    device: shown?.kind === "device" || shown?.kind === "caps" ? shown.id : null,
    transfer: shown?.kind === "transfer" ? shown.id : null,
    settings: shown?.kind === "settings" ? shown.page : shown?.kind === "managedCaps" ? "managed" : null,
  };

  const main = !shown ? (
    <div className="main-col">
      <div className="placeholder" data-tauri-drag-region>
        <div className="big"><ChatCircleIcon size={30} /></div>
        <div>{tab === "devices" ? "Choose a device" : tab === "transfers" ? "Choose a transfer" : tab === "people" ? "Choose a person" : "Choose a conversation"}</div>
      </div>
    </div>
  ) : shown.kind === "chat" && convo ? (
    <Conversation key={convo.key} shell={shell} convo={convo} own={convo.key === mine} infoOpen={infoShown} />
  ) : shown.kind === "device" ? <DevicePage key={shown.id} shell={shell} id={shown.id} />
    : shown.kind === "caps" ? <CapsPage key={shown.id} shell={shell} id={shown.id} />
    : shown.kind === "newKey" ? <NewKeyPage key={shown.name} shell={shell} name={shown.name} hours={shown.hours} />
    : shown.kind === "managedCaps" ? <ManagedCapsPage key={shown.key} shell={shell} devKey={shown.key} />
    : shown.kind === "transfer" ? <TransferPage shell={shell} id={shown.id} />
    : shown.kind === "settings" ? <SettingsPageView key={shown.page} shell={shell} page={shown.page} />
    : shown.kind === "browse" ? <BrowsePage shell={shell} peer={shown.peer} />
    : null;

  return (
    <div className={`app ${columns}`}>
      {listVisible && (
        <aside className={`list-col ${columns === "one" ? "full" : ""} ${snapped ? "narrow" : ""}`} style={columns === "two" ? { width: listPx } : undefined}>
          {tab === "chats" && <ChatList shell={shell} current={current.chat} narrow={snapped} />}
          {tab === "people" && <People shell={shell} current={current.chat} />}
          {tab === "devices" && <DevicesTab shell={shell} current={current.device} />}
          {tab === "transfers" && <TransfersList shell={shell} current={current.transfer} />}
          {tab === "settings" && <SettingsList shell={shell} current={current.settings} />}
          <TabBubble tab={tab} go={go} badges={badges} narrow={snapped} compact={columns === "two" && listPx < 290} />
          {columns === "two" && (
            <div className={`resize-handle ${resizing ? "active" : ""}`} title="Drag to resize. Collapses to profile images only."
              onMouseDown={(e) => { e.preventDefault(); setResizing(true); }}
              onDoubleClick={() => { setNarrowState(false); setListWidth(300); }} />
          )}
        </aside>
      )}
      {mainVisible && main}
      {infoShown && convo && third && (
        <aside className="third-col"><InfoPanel shell={shell} convo={convo} close={() => setInfo(false)} /></aside>
      )}
      {infoShown && convo && !third && (
        <Modal onClose={() => setInfo(false)} width={360} height="min(620px, 92vh)" className="info-layer">
          <InfoPanel shell={shell} convo={convo} close={() => setInfo(false)} />
        </Modal>
      )}

      {call && <CallBar call={call} setMuted={(m) => setCall((c) => (c ? { ...c, muted: m } : c))} fail={fail} />}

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
        <PromptDialog key={prompt.id} prompt={prompt} fail={fail} later={() => setLater((s) => new Set(s).add(prompt.id))} />
      )}
      {adding && (
        <TextDialog title="Add a collaborator" label="GitHub username" initial="" okLabel="Send Request"
          validate={(t) => (/^@?[A-Za-z0-9-]{1,39}$/.test(t) ? null : "A GitHub username consists of letters, digits and dashes.")}
          onClose={() => setAdding(false)}
          onOk={(login) => {
            setAdding(false);
            const who = login.replace(/^@/, "");
            api.account.addCollaborator(who).then(() => toast(`Invitation sent to @${who}`), fail);
          }} />
      )}
      <NewKeyDialog shell={shell} />
      {toastsEl}
      {dragging && (
        <div className="dropzone"><div>{mainVisible && shown?.kind === "chat" ? "Drop to send in this chat" : "Drop to send"}</div></div>
      )}
    </div>
  );
}
