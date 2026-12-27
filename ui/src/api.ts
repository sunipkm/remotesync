// The backend: Tauri commands and events, or (in a plain browser, for UI
// work and screenshots) the in-memory mock in ./mock.ts.

import type { CallDevice, CallDeviceKind, CameraFailed, CallDevices, CallState, CallUpdate, Caps, CliToolState, ConnTest, DirectoryPage, Guest, OrgRole, OrgSettings, LoginScreenState, ServiceState, DirEntry, LocalListing, Message, Notice, SearchResult, Settings, Snapshot, Target, UpdateInfo, SpeedTest, SpeedProgress } from "./types";
import { mock } from "./mock";

export const inTauri = typeof window !== "undefined" && "__TAURI_INTERNALS__" in window;
export const isMac = /Mac/.test(navigator.platform) || /Mac OS X/.test(navigator.userAgent);
export const isWindows = /Win/.test(navigator.platform);

/** The app's own commands; every other one is the engine's, run by this
 *  app or by the user's RemoteSync daemon (`engine`). */
export const APP_COMMANDS = new Set([
  "ui_ready",
  "view_screen",
  "viewing",
  "call_place",
  "call_answer",
  "call_decline",
  "call_mute",
  "call_hang_up",
  "call_share",
  "call_stop_sharing",
  "call_answer_control",
  "call_take_back",
  "call_state",
  "call_show",
  "call_video",
  "call_keyframes",
  "call_camera",
  "call_devices",
  "call_test_microphone",
  "call_stop_test",
  "call_test_camera",
  "call_stop_camera_test",
  "call_camera_settings",
  "paths_info",
  "account_open_sign_in",
  "pick_items",
  "list_local",
  "show_transfer",
  "set_autostart",
  "chat_open_file",
  "chat_reveal_file",
  "set_integration",
  "login_screen_state",
  "set_login_screen",
  "update_state",
  "update_check",
  "update_install",
  "set_app_icons",
  "open_arrange_window",
  "service_state",
  "set_service",
  "update_service",
  "cli_tool_state",
  "set_cli_tool",
]);

async function call<T>(cmd: string, args?: Record<string, unknown>): Promise<T> {
  if (!inTauri) return mock.call<T>(cmd, args ?? {});
  const { invoke } = await import("@tauri-apps/api/core");
  if (APP_COMMANDS.has(cmd)) return invoke<T>(cmd, args);
  return invoke<T>("engine", { cmd, args: args ?? {} });
}

type Unlisten = () => void;

async function on<T>(event: string, cb: (payload: T) => void): Promise<Unlisten> {
  if (!inTauri) return mock.on(event, cb as (p: unknown) => void);
  const { listen } = await import("@tauri-apps/api/event");
  return listen<T>(event, (e) => cb(e.payload));
}

const targetArg = (t: Target) => ("device" in t ? { device: t.device } : { person: t.person });

export const api = {
  state: () => call<Snapshot>("get_state"),
  ready: () => call<void>("ui_ready"),

  update: {
    state: () => call<UpdateInfo>("update_state"),
    check: () => call<UpdateInfo>("update_check"),
    /** Downloads, verifies and installs the update, then restarts. */
    install: () => call<void>("update_install"),
  },

  /** Checks every known device now; [reachable, known]. */
  syncNow: () => call<[number, number]>("sync_now"),

  account: {
    signIn: (server: string) => call<void>("account_sign_in", { server }),
    signOut: () => call<void>("account_sign_out"),
    /** Do not disturb for `minutes` with an optional reason; `null`: no longer. */
    setBusy: (minutes: number | null, reason: string | null) => call<void>("set_busy", { minutes, reason }),
    /** The account's away time, in minutes (all its devices). */
    setAwayMinutes: (minutes: number) => call<void>("set_away_minutes", { minutes }),
    /** Sets the display name, or clears it (null). */
    setName: (name: string | null) => call<void>("account_set_name", { name }),
    /** A page (from 0) of an organization's members matching `query`. */
    directory: (org: number, query: string, page: number) => call<DirectoryPage>("org_directory", { org, query, page }),
    /** Invites someone to an organization (GitHub username or email); `true`: waits for vetting. */
    inviteMember: (org: number, invitee: string) => call<boolean>("org_invite", { org, invitee }),
    /** Approves or declines an invitation request. */
    decide: (request: number, approve: boolean) => call<void>("org_decide", { request, approve }),
    /** An Admin gives a member a role in the organization, or none. */
    setRole: (org: number, account: number, role: OrgRole | null) => call<void>("org_set_role", { org, account, role }),
    /** Begins a conversation with a member, without an invitation; resolves once they're a collaborator. */
    converse: (account: number, org: number) => call<void>("org_converse", { account, org }),
    /** An owner's change to the organization's settings. */
    setOrgSettings: (org: number, settings: OrgSettings) => call<void>("set_org_settings", { org, settings }),
    openSignIn: () => call<void>("account_open_sign_in"),
    /** Removes a device from the account (it loses access everywhere). */
    remove: (key: string) => call<void>("account_remove", { key }),
    /** Lets a device waiting to join the account in. */
    approve: (key: string) => call<void>("account_approve", { key }),
    rename: (key: string, name: string) => call<void>("account_rename", { key, name }),
    /** Asks a GitHub user to collaborate; they have to accept. */
    addCollaborator: (login: string) => call<void>("account_invite", { login }),
    answer: (accountId: number, accept: boolean) => call<void>("account_answer", { accountId, accept }),
    /** Every way of reaching one of the devices (about 20 s at most). */
    testConnection: (deviceId: string) => call<ConnTest>("test_connection", { deviceId }),
    /** Speed and latency to one of your devices, `mb` each way. */
    speedTest: (deviceId: string, mb: number) => call<SpeedTest>("speed_test", { deviceId, mb }),
    speedProgress: (deviceId: string) => call<SpeedProgress | null>("speed_progress", { deviceId }),
    speedCancel: (deviceId: string) => call<void>("speed_cancel", { deviceId }),
    removeCollaborator: (accountId: number) => call<void>("account_uncontact", { accountId }),
    block: (accountId: number) => call<void>("account_block", { accountId }),
    unblock: (accountId: number) => call<void>("account_unblock", { accountId }),
    /** A key for one device, valid `hours` (0: until used or revoked). */
    createKey: (name: string, hours: number, caps: Caps) => call<void>("account_create_key", { name, hours, caps }),
    setCaps: (key: string, caps: Caps) => call<void>("set_device_caps", { key, caps }),
    takeOver: (key: string) => call<void>("take_over_device", { key }),
    revokeKey: (id: string) => call<void>("account_revoke_key", { id }),
    clearNewKey: () => call<void>("account_clear_new_key"),
  },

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
  answer: (id: number, accept: boolean, dest: string | null = null) =>
    call<void>("answer_prompt", { id, accept, dest }),

  listDir: (peer: string, path: string) => call<DirEntry[]>("list_dir", { peer, path }),
  search: (peer: string, path: string, query: string, hidden: boolean) =>
    call<SearchResult>("search", { peer, path, query, hidden }),

  messages: (peer: string) => call<Message[]>("chat_messages", { peer }),
  sendText: (peer: string, text: string) => call<void>("chat_send_text", { peer, text }),
  sendAttachments: (peer: string, paths: string[]) => call<number>("chat_send_files", { peer, paths }),
  /** Pasted media, which has no file of its own: `data` is its bytes in base64. */
  sendPasted: (peer: string, name: string, data: string) => call<void>("chat_send_pasted", { peer, name, data }),
  retry: (peer: string, id: string) => call<void>("chat_retry", { peer, id }),
  deleteMessage: (peer: string, id: string) => call<void>("chat_delete", { peer, id }),
  deleteChat: (peer: string) => call<void>("chat_delete_chat", { peer }),
  /** Space chat takes on this device (bytes). */
  chatStorage: () => call<{ messages: number; attachments: number }>("chat_storage"),
  /** Deletes the messages sent from `from` up to `to` (ms), on all your devices. */
  deleteRange: (peer: string, from: number, to: number) => call<void>("chat_delete_range", { peer, from, to }),
  markRead: (peer: string) => call<void>("chat_mark_read", { peer }),
  /** Mutes conversation `convo` until `until` (ms; 0: until unmuted), or unmutes it (null). */
  mute: (convo: string, until: number | null) => call<void>("chat_mute", { convo, until }),
  openFile: (peer: string, id: string) => call<void>("chat_open_file", { peer, id }),
  /** Download / turn down a file a contact offered in chat. */
  acceptFile: (peer: string, id: string) => call<void>("chat_accept_file", { peer, id }),
  declineFile: (peer: string, id: string) => call<void>("chat_decline_file", { peer, id }),
  revealFile: (peer: string, id: string) => call<void>("chat_reveal_file", { peer, id }),
  /** Gets an attachment copied from another of your devices, from one that has it. */
  fetchCopy: (peer: string, id: string) => call<void>("chat_fetch_copy", { peer, id }),

  /** Remote desktop: the viewer's window for `device` (its ID), titled `name`. */
  viewScreen: (device: string, name: string) => call<void>("view_screen", { device, name }),
  /** The devices whose viewer's window is open or opening (by ID). */
  viewing: () => call<string[]>("viewing"),
  /** Voice calls: this app plays them (see the desktop crate's `call`). */
  calls: {
    /** Rings `devices` (a person's online ones); the first to answer takes the call. */
    place: (devices: string[], name: string, video = false) => call<void>("call_place", { devices, name, video }),
    answer: (id: number, from: string) => call<void>("call_answer", { id, from }),
    decline: (id: number) => call<void>("call_decline", { id }),
    mute: (muted: boolean) => call<void>("call_mute", { muted }),
    hangUp: () => call<void>("call_hang_up"),
    /** Shares a screen or a window with the call's other device (the system's picker first). */
    share: () => call<void>("call_share"),
    stopSharing: () => call<void>("call_stop_sharing"),
    /** Answers the other device's request to control the shared screen. */
    answerControl: (allow: boolean) => call<void>("call_answer_control", { allow }),
    takeBack: () => call<void>("call_take_back"),
    /** The call in progress, if any. */
    state: () => call<CallState | null>("call_state"),
    /** Brings the call window to the front. */
    show: () => call<void>("call_show"),
    /** Turns this side's camera on (sent to the other device) or off. */
    camera: (on: boolean) => call<void>("call_camera", { on }),
    /** This computer's microphones, speakers and cameras. */
    devices: () => call<CallDevices>("call_devices"),
    /** What calls use here (null: the system's default); a call in progress follows. */
    setDevice: (kind: CallDeviceKind, device: CallDevice | null) =>
      call<void>("set_call_device", { kind, id: device?.id ?? null, name: device?.name ?? null }),
    /** Tests the microphone calls use: its level (0 to 1), until `stopTest`. */
    testMicrophone: async (onLevel: (level: number) => void) => {
      if (!inTauri) return mock.testMicrophone(onLevel);
      const { Channel, invoke } = await import("@tauri-apps/api/core");
      const channel = new Channel<number>();
      channel.onmessage = onLevel;
      await invoke("call_test_microphone", { channel });
    },
    stopTest: () => call<void>("call_stop_test"),
    /** Tests the camera calls use: its frames (as `video` gives them), until
     *  `stopCameraTest` or `onFailed`. */
    testCamera: async (onFrame: (message: ArrayBuffer) => void, onFailed: (f: CameraFailed) => void) => {
      if (!inTauri) return mock.testCamera(onFailed);
      const { Channel, invoke } = await import("@tauri-apps/api/core");
      const channel = new Channel<ArrayBuffer | number[] | CameraFailed>();
      channel.onmessage = (m) => {
        if (m instanceof ArrayBuffer) onFrame(m);
        else if (Array.isArray(m)) onFrame(new Uint8Array(m).buffer);
        else onFailed(m);
      };
      await invoke("call_test_camera", { channel });
    },
    stopCameraTest: () => call<void>("call_stop_camera_test"),
    /** Opens System Settings where the camera is permitted to apps (macOS). */
    cameraSettings: () => call<void>("call_camera_settings"),
    /** Asks both sides for a keyframe (a decoder restarting). */
    keyframes: () => call<void>("call_keyframes"),
    /** The call's video frames, to `onFrame` (see lib/video.ts's `parseFrame`). */
    video: async (onFrame: (message: ArrayBuffer) => void) => {
      if (!inTauri) return;
      const { Channel, invoke } = await import("@tauri-apps/api/core");
      const channel = new Channel<ArrayBuffer | number[]>();
      channel.onmessage = (m) => onFrame(m instanceof ArrayBuffer ? m : new Uint8Array(m).buffer);
      await invoke("call_video", { channel });
    },
  },
  /** Which local paths are folders. */
  pathsInfo: (paths: string[]) => call<boolean[]>("paths_info", { paths }),
  saveSettings: (settings: Settings) => call<void>("save_settings", { settings }),
  /** The tray icon (Windows, Linux), as PNG bytes. */
  setAppIcons: (accent: string, tray: number[], window: number[], appIcon: number[][]) =>
    call<void>("set_app_icons", { accent, tray, window, appIcon }),
  setIntegration: (install: boolean) => call<string>("set_integration", { install }),
  setAutostart: (enabled: boolean) => call<string>("set_autostart", { enabled }),
  /** RemoteSync as a system service, running when the user is logged out. */
  serviceState: () => call<ServiceState>("service_state"),
  setService: (enabled: boolean) => call<string>("set_service", { enabled }),
  updateService: () => call<string>("update_service"),
  loginScreenState: () => call<LoginScreenState>("login_screen_state"),
  setLoginScreen: (on: boolean) => call<string>("set_login_screen", { on }),
  /** macOS: the `remotesync` command in Terminal, with completions and man pages. */
  cliToolState: () => call<CliToolState>("cli_tool_state"),
  setCliTool: (on: boolean) => call<string>("set_cli_tool", { on }),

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
  /** The Arrange window, open already, is asked to show another desk. */
  onArrangeDesk: (cb: (desk: string | null) => void) => on<string | null>("arrange-desk", cb),
  onSendFiles: (cb: (paths: string[]) => void) => on<string[]>("send-files", cb),
  onPickAndSend: (cb: () => void) => on<null>("pick-and-send", () => cb()),
  onNavigate: (cb: (n: { view: string; peer: string | null }) => void) => on("navigate", cb),
  onChatMessage: (cb: (m: { peer: string; name: string; preview: string }) => void) =>
    on("chat-message", cb),
  onNotice: (cb: (n: Notice) => void) => on<Notice>("notice", cb),
  onCall: (cb: (c: CallUpdate) => void) => on<CallUpdate>("call", cb),
  /** This side's camera stopped: why. */
  onCameraFailed: (cb: (f: CameraFailed) => void) => on<CameraFailed>("call-camera-failed", cb),
  /** The call in progress changed (null: none). */
  onCallState: (cb: (c: CallState | null) => void) => on<CallState | null>("call-state", cb),
  /** The devices whose viewer runs changed. */
  onViewing: (cb: (ids: string[]) => void) => on<string[]>("viewing", cb),
  /** A call that rang here no longer does (answered elsewhere, given up). */
  onCallGone: (cb: (id: number) => void) => on<number>("call-gone", cb),
  onUpdate: (cb: (u: UpdateInfo) => void) => on<UpdateInfo>("update", cb),

  /** Files dragged over / dropped on the window (real paths). */
  /** Places a device's screen with its top-left at (x, y), or takes it out
   *  (null): in the desk `desk`, or the desk in use. */
  placeScreen: (device: string, at: { x: number; y: number } | null, desk?: string) =>
    call<void>("place_screen", { device, x: at?.x ?? null, y: at?.y ?? null, desk: desk ?? null }),
  writeSshConfig: () => call<string>("write_ssh_config"),
  setTunnelAllow: (allow: boolean) => call<void>("set_tunnel_allow", { allow }),
  /** Sets the listening ports here (or, `listen`, the incoming ones): "none", "any", or "22, 5432, 8000-8100". */
  setTunnelPorts: (listen: boolean, ports: string) => call<void>("set_tunnel_ports", { listen, ports }),
  /** Collaborators who may connect to `device`, a user device of yours:
   *  this one, or another while it's online. */
  deviceGuests: (device: string) => call<Guest[]>("device_guests", { device }),
  /** Lets a collaborator in, instead of what they had: the list after. */
  giveAccess: (device: string, accountId: number, ssh: boolean, ports: string) =>
    call<Guest[]>("give_access", { device, accountId, ssh, ports }),
  removeAccess: (device: string, accountId: number) => call<Guest[]>("remove_access", { device, accountId }),
  /** Saves the desk in use as a new desk named `name`, and uses it: its ID. */
  saveDeskAs: (name: string) => call<string>("save_desk_as", { name }),
  /** Creates an empty desk named `name`, not in use: its ID. */
  newDesk: (name: string) => call<string>("new_desk", { name }),
  renameDesk: (id: string, name: string) => call<void>("rename_desk", { id, name }),
  /** Chooses the desk `id`, on all its devices. */
  useDesk: (id: string) => call<void>("use_desk", { id }),
  /** Disconnects this computer from all desks, until a device of another
   *  desk connects or a desk is chosen. */
  disconnectDesks: () => call<void>("disconnect_desks"),
  /** Deletes the desk `id`, on all its devices. */
  deleteDesk: (id: string) => call<void>("delete_desk", { id }),
  /** Keep this screen on while another device at the desk is used. */
  setKeepScreensOn: (on: boolean) => call<void>("set_keep_screens_on", { on }),
  setKeyboardMouse: (allowControl: boolean, naturalMouse: boolean, naturalTrackpad: boolean) =>
    call<void>("set_keyboard_mouse", { allowControl, naturalMouse, naturalTrackpad }),
  setRemoteDesktop: (allow: boolean, lockOnDisconnect: boolean) =>
    call<void>("set_remote_desktop", { allow, lockOnDisconnect }),
  /** Asked of the devices this one controls, in kbit/s. */
  setRemoteDesktopBitrates: (videoKbps: number, audioKbps: number) =>
    call<void>("set_remote_desktop_bitrates", { videoKbps, audioKbps }),
  /** Frames per second asked of the devices this one views. */
  setRemoteDesktopFrameRate: (fps: number) => call<void>("set_remote_desktop_frame_rate", { fps }),
  requestRemoteDesktopAccess: () => call<void>("request_remote_desktop_access"),
  requestInputAccess: () => call<void>("request_input_access"),
  /** The screen arrangement in a window of its own (a browser window here). */
  /** Opens the Arrange window on the desk `desk` (none: the desk in use). */
  openArrangeWindow: (desk?: string) => {
    if (inTauri) return call<void>("open_arrange_window", { desk: desk ?? null });
    const q = new URLSearchParams(location.search);
    q.set("window", "arrange");
    if (desk) q.set("desk", desk); else q.delete("desk");
    window.open(`${location.pathname}?${q}`, "arrange", "width=760,height=520");
    return Promise.resolve();
  },
  async setWindowTitle(title: string): Promise<void> {
    document.title = title;
    if (!inTauri) return;
    const { getCurrentWindow } = await import("@tauri-apps/api/window");
    await getCurrentWindow().setTitle(title);
  },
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
