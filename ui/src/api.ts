// The backend: Tauri commands and events, or (in a plain browser, for UI
// work and screenshots) the in-memory mock in ./mock.ts.

import type { DirEntry, IdentityPreview, LocalListing, Message, SearchResult, Settings, Snapshot, Target } from "./types";
import { mock } from "./mock";

export const inTauri = typeof window !== "undefined" && "__TAURI_INTERNALS__" in window;
export const isMac = /Mac/.test(navigator.platform) || /Mac OS X/.test(navigator.userAgent);
const isWindows = /Win/.test(navigator.platform);

async function call<T>(cmd: string, args?: Record<string, unknown>): Promise<T> {
  if (!inTauri) return mock.call<T>(cmd, args ?? {});
  const { invoke } = await import("@tauri-apps/api/core");
  return invoke<T>(cmd, args);
}

type Unlisten = () => void;

async function on<T>(event: string, cb: (payload: T) => void): Promise<Unlisten> {
  if (!inTauri) return mock.on(event, cb as (p: unknown) => void);
  const { listen } = await import("@tauri-apps/api/event");
  return listen<T>(event, (e) => cb(e.payload));
}

const IDENTITY_FILTER = { name: "RemoteSync identity", extensions: ["remotesync-identity"] };

const targetArg = (t: Target) => ("device" in t ? { device: t.device } : { addr: t.addr });

export const api = {
  state: () => call<Snapshot>("get_state"),
  ready: () => call<void>("ui_ready"),

  /** Pair as one of this user's devices, or add as a contact (another person's). */
  pair: (target: Target, contact: boolean) => call<string>("pair", { target: targetArg(target), contact }),
  /** Treat a paired device as a contact from now on (no access to files here). */
  makeContact: (id: string) => call<void>("make_contact", { id }),
  /** Checks every paired device now (also syncs contacts); [reachable, paired]. */
  syncNow: () => call<[number, number]>("sync_now"),
  /** Group a contact under a person (by name; created if new), or ungroup it (null). */
  setPerson: (device: string, person: string | null) => call<void>("set_person", { device, person }),
  renamePerson: (id: string, name: string) => call<void>("rename_person", { id, name }),
  unpair: (id: string) => call<void>("unpair", { id }),

  account: {
    signIn: (server: string) => call<void>("account_sign_in", { server }),
    signOut: () => call<void>("account_sign_out"),
    openSignIn: () => call<void>("account_open_sign_in"),
    /** Pairs with the new device (codes on both screens), then vouches for it. */
    approve: (key: string) => call<void>("account_approve", { key }),
    remove: (key: string) => call<void>("account_remove", { key }),
    rename: (key: string, name: string) => call<void>("account_rename", { key, name }),
    invite: (login: string) => call<void>("account_invite", { login }),
    answer: (accountId: number, accept: boolean) => call<void>("account_answer", { accountId, accept }),
    uncontact: (accountId: number) => call<void>("account_uncontact", { accountId }),
    createKey: (label: string, uses: number, hours: number) => call<void>("account_create_key", { label, uses, hours }),
    revokeKey: (id: string) => call<void>("account_revoke_key", { id }),
    clearNewKey: () => call<void>("account_clear_new_key"),
  },
  setAddress: (id: string, address: string) => call<void>("set_address", { id, address }),

  sendFiles: (target: Target, paths: string[], dest: string | null, del: boolean, includeIgnored: boolean) =>
    call<number>("send_files", { target: targetArg(target), paths, dest, delete: del, includeIgnored }),
  pull: (peer: string, paths: string[], dest: string, del: boolean, includeIgnored: boolean) =>
    call<number>("pull", { peer, paths, dest, delete: del, includeIgnored }),
  cancel: (id: number) => call<void>("cancel_transfer", { id }),
  resume: (id: number) => call<void>("resume_transfer", { id }),
  /** Reveals a transfer's item in Finder/Explorer. */
  showTransfer: (id: number) => call<void>("show_transfer", { id }),
  discard: (id: number) => call<number>("discard_transfer", { id }),
  clearFinished: () => call<void>("clear_finished"),
  answer: (id: number, accept: boolean, dest: string | null = null, asContact = false) =>
    call<void>("answer_prompt", { id, accept, dest, asContact }),

  listDir: (peer: string, path: string) => call<DirEntry[]>("list_dir", { peer, path }),
  search: (peer: string, path: string, query: string, hidden: boolean) =>
    call<SearchResult>("search", { peer, path, query, hidden }),

  messages: (peer: string) => call<Message[]>("chat_messages", { peer }),
  sendText: (peer: string, text: string) => call<void>("chat_send_text", { peer, text }),
  sendAttachments: (peer: string, paths: string[]) => call<number>("chat_send_files", { peer, paths }),
  retry: (peer: string, id: string) => call<void>("chat_retry", { peer, id }),
  deleteMessage: (peer: string, id: string) => call<void>("chat_delete", { peer, id }),
  deleteChat: (peer: string) => call<void>("chat_delete_chat", { peer }),
  markRead: (peer: string) => call<void>("chat_mark_read", { peer }),
  openFile: (peer: string, id: string) => call<void>("chat_open_file", { peer, id }),
  /** Download / turn down a file a contact offered in chat. */
  acceptFile: (peer: string, id: string) => call<void>("chat_accept_file", { peer, id }),
  declineFile: (peer: string, id: string) => call<void>("chat_decline_file", { peer, id }),
  revealFile: (peer: string, id: string) => call<void>("chat_reveal_file", { peer, id }),

  /** Which local paths are folders. */
  pathsInfo: (paths: string[]) => call<boolean[]>("paths_info", { paths }),
  saveSettings: (settings: Settings) => call<void>("save_settings", { settings }),
  setIntegration: (install: boolean) => call<string>("set_integration", { install }),
  setAutostart: (enabled: boolean) => call<string>("set_autostart", { enabled }),

  exportIdentity: (path: string, passphrase: string) => call<void>("export_identity", { path, passphrase }),
  inspectIdentity: (path: string, passphrase: string) => call<IdentityPreview>("inspect_identity", { path, passphrase }),
  /** Replaces this device's identity; the app restarts shortly after. */
  importIdentity: (path: string, passphrase: string) => call<void>("import_identity", { path, passphrase }),

  /** URL the webview loads a chat attachment from (images, video, audio). */
  mediaUrl(peer: string, id: string): string {
    if (!inTauri) return mock.mediaUrl(peer, id);
    return isWindows ? `http://fsmedia.localhost/${peer}/${id}` : `fsmedia://localhost/${peer}/${id}`;
  },

  async openUrl(url: string) {
    if (!inTauri) return void window.open(url, "_blank");
    const { openUrl } = await import("@tauri-apps/plugin-opener");
    await openUrl(url);
  },

  /** Native yes/no confirmation for destructive actions. */
  async confirm(message: string, title: string, okLabel: string): Promise<boolean> {
    if (!inTauri) return window.confirm(message);
    const { ask } = await import("@tauri-apps/plugin-dialog");
    return ask(message, { title, kind: "warning", okLabel, cancelLabel: "Cancel" });
  },

  async saveIdentityPath(defaultName: string): Promise<string | null> {
    if (!inTauri) return `/Users/you/Desktop/${defaultName}`;
    const { save } = await import("@tauri-apps/plugin-dialog");
    return save({ defaultPath: defaultName, filters: [IDENTITY_FILTER] });
  },
  async pickIdentityFile(): Promise<string | null> {
    if (!inTauri) return "/Users/you/Desktop/studio.remotesync-identity";
    const { open } = await import("@tauri-apps/plugin-dialog");
    const r = await open({ filters: [IDENTITY_FILTER] });
    return typeof r === "string" ? r : null;
  },

  /** Files and folders together (any number of each) from the OS's own
   *  panel where it can mix them (macOS); `null` elsewhere, where the
   *  built-in picker (LocalPicker) is used instead. */
  async pickItems(): Promise<string[] | null> {
    if (!inTauri) return null;
    return call<string[] | null>("pick_items");
  },
  /** A folder on this computer (`null`: home), for the built-in picker. */
  listLocal: (path: string | null) => call<LocalListing>("list_local", { path }),

  async pickFiles(): Promise<string[]> {
    if (!inTauri) return mock.pick(false);
    const { open } = await import("@tauri-apps/plugin-dialog");
    const r = await open({ multiple: true });
    return r ? (Array.isArray(r) ? r : [r]) : [];
  },
  async pickFolders(): Promise<string[]> {
    if (!inTauri) return mock.pick(true);
    const { open } = await import("@tauri-apps/plugin-dialog");
    const r = await open({ multiple: true, directory: true });
    return r ? (Array.isArray(r) ? r : [r]) : [];
  },
  async pickFolder(defaultPath?: string): Promise<string | null> {
    if (!inTauri) return (await mock.pick(true))[0] ?? null;
    const { open } = await import("@tauri-apps/plugin-dialog");
    const r = await open({ directory: true, defaultPath });
    return typeof r === "string" ? r : null;
  },

  // Backend events.
  onState: (cb: (s: Snapshot) => void) => on<Snapshot>("state", cb),
  onSendFiles: (cb: (paths: string[]) => void) => on<string[]>("send-files", cb),
  onPickAndSend: (cb: () => void) => on<null>("pick-and-send", () => cb()),
  onNavigate: (cb: (n: { view: string; peer: string | null }) => void) => on("navigate", cb),
  onChatMessage: (cb: (m: { peer: string; name: string; preview: string }) => void) =>
    on("chat-message", cb),

  /** Files dragged over / dropped on the window (real paths). */
  async onDragDrop(cb: (e: { type: "over" | "drop" | "leave"; paths: string[] }) => void): Promise<Unlisten> {
    if (!inTauri) return () => {};
    const { getCurrentWebview } = await import("@tauri-apps/api/webview");
    return getCurrentWebview().onDragDropEvent((e) => {
      const p = e.payload;
      if (p.type === "enter" || p.type === "over") cb({ type: "over", paths: "paths" in p ? p.paths : [] });
      else if (p.type === "drop") cb({ type: "drop", paths: p.paths });
      else cb({ type: "leave", paths: [] });
    });
  },
};
