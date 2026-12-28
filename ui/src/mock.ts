// In-browser stand-in for the backend, used outside Tauri: lets the UI be
// developed and screenshotted (see scripts/ui-screenshots.mjs) without the
// network stack. URL query parameters pick scenarios, e.g. `?prompt=offer`.

import type { CallChoice, CallDevices, CameraFailed, DirEntry, Guest, Message, Snapshot, Transfer } from "./types";

const params = new URLSearchParams(typeof location !== "undefined" ? location.search : "");
const now = Date.now();
const MB = 1024 * 1024;

const BRAVO = "fbdd86d55e9db6e6f35f9f68faa20cf1470de921dd0b5c18c41e070d2192aa64";
const ATLAS = "a17c42e09b3d5f61c8e2a4b7d9f0c1e3a5b7d9f1c3e5a7b9d1f3c5e7a9b1d3f5";
// A command-line device signed in as "you" through GitHub (no key, no capabilities).
const BUILD = "9b3e".padEnd(64, "c");
const MAYA = "c0a17e22" + "0".repeat(56);
const MAYA_PHONE = "77e3b0c1" + "0".repeat(56);

const transfers: Transfer[] = [
  {
    id: 4, startedMs: Date.now() - 0.2 * 3600e3, direction: "outgoing", peer: "bravo", peerId: BRAVO, label: "Thesis drafts", state: "running", message: null,
    transport: "QUIC", fraction: 0.62, doneBytes: 1.24e9, totalBytes: 2.0e9, doneFiles: 31, totalFiles: 48,
    rate: 86.4 * MB, etaSecs: 9.2, current: "Thesis drafts/figures/fig-07.pdf", elapsedSecs: 14.1,
    averageRate: null, summary: null, canResume: false, canDiscard: false, canShow: true,
  },
  {
    id: 3, startedMs: Date.now() - 3 * 3600e3, direction: "incoming", peer: "bravo", peerId: BRAVO, label: "Vacation 2026", state: "done", message: null,
    transport: "QUIC", fraction: 1, doneBytes: 3.1e9, totalBytes: 3.1e9, doneFiles: 214, totalFiles: 214,
    rate: null, etaSecs: null, current: "", elapsedSecs: 31.4, averageRate: 98.7 * MB,
    summary: { filesTotal: 214, filesTransferred: 214, filesFailed: 0, bytesSent: 3.1e9, bytesLogical: 3.1e9, deleted: 0 },
    canResume: false, canDiscard: false, canShow: true,
  },
  {
    id: 2, startedMs: Date.now() - 26 * 3600e3, direction: "outgoing", peer: "atlas", peerId: ATLAS, label: "dataset.tar", state: "failed", message: "Cancelled",
    transport: "TCP", fraction: 0.41, doneBytes: 420 * MB, totalBytes: 1024 * MB, doneFiles: 0, totalFiles: 1,
    rate: null, etaSecs: null, current: "", elapsedSecs: 6.2, averageRate: null, summary: null,
    canResume: true, canDiscard: false, canShow: true,
  },
  {
    id: 1, startedMs: Date.now() - 50 * 3600e3, direction: "incoming", peer: "ignify", peerId: null, label: "Scans", state: "failed", message: "Connection to ignify lost",
    transport: "QUIC", fraction: 0.2, doneBytes: 40 * MB, totalBytes: 200 * MB, doneFiles: 3, totalFiles: 12,
    rate: null, etaSecs: null, current: "", elapsedSecs: 3.0, averageRate: null, summary: null,
    canResume: false, canDiscard: true, canShow: true,
  },
];

const raw: Record<string, Omit<Message, "device">[]> = {
  [BRAVO]: [
    { id: "m1", ts: now - 26 * 3600e3, outgoing: false, text: "Did the backup finish last night?", file: null, status: "received", error: null, progress: null, rate: null },
    { id: "m2", ts: now - 25.9 * 3600e3, outgoing: true, text: "Yes, all 214 files. Details: https://example.com/backups/2026-12-04", file: null, status: "read", error: null, progress: null, rate: null },
    { id: "m3", ts: now - 3600e3, outgoing: false, text: null, file: { name: "harbor.png", size: 2.4 * MB, kind: "image", available: true }, status: "received", error: null, progress: null, rate: null },
    { id: "m4", ts: now - 3500e3, outgoing: false, text: "From the walk this morning 🌅", file: null, status: "received", error: null, progress: null, rate: null },
    { id: "m5", ts: now - 600e3, outgoing: true, text: null, file: { name: "demo-recording.mp4", size: 48 * MB, kind: "video", available: true }, status: "delivered", error: null, progress: null, rate: null },
    { id: "m6", ts: now - 120e3, outgoing: true, text: null, file: { name: "Q3-report.pdf", size: 1.2 * MB, kind: "document", available: true }, status: "sending", error: null, progress: 0.45, rate: 12.5 * MB },
    { id: "m7", ts: now - 60e3, outgoing: true, text: "Sending the report now — let me know if the numbers on page 4 look off.", file: null, status: "waiting", error: null, progress: null, rate: null },
  ],
  [ATLAS]: [],
  [MAYA_PHONE]: [
    { id: "p1", ts: now - 9000e3, outgoing: false, text: "On my way, sending from my phone", file: null, status: "received", error: null, progress: null, rate: null },
  ],
  [MAYA]: [
    { id: "c1", ts: now - 7200e3, outgoing: false, text: "Here are the raw clips from Saturday", file: null, status: "received", error: null, progress: null, rate: null },
    { id: "c2", ts: now - 7190e3, outgoing: false, text: null, file: { name: "saturday-raw.mov", size: 1.8 * 1024 * MB, kind: "video", available: false }, status: "offered", error: null, progress: null, rate: null },
    { id: "c3", ts: now - 3000e3, outgoing: true, text: null, file: { name: "edit-notes.pdf", size: 24 * MB, kind: "document", available: true }, status: "awaiting", error: null, progress: null, rate: null },
    { id: "c4", ts: now - 2000e3, outgoing: false, text: null, file: { name: "old-cut.zip", size: 640 * MB, kind: "document", available: false }, status: "declined", error: null, progress: null, rate: null },
  ],
};

let messages: Record<string, Message[]> = Object.fromEntries(
  Object.entries(raw).map(([device, list]) => [device, list.map((m) => ({ ...m, device }))]),
);
// This account ("My devices") and one collaborator.
const people = [
  { id: "7", name: "you", devices: [BRAVO, ATLAS] },
  // `?many`: more collaborators, without devices online.
  ...(params.has("many") ? [{ id: "43", name: "noor", devices: [] }, { id: "44", name: "theo", devices: [] }] : []),
  { id: "42", name: "maya", displayName: "Maya Chen", devices: [MAYA, MAYA_PHONE],
    // `?maya`: busy, with a reason.
    ...(params.get("maya") !== null ? { busyUntilMs: Date.now() + 3 * 3600e3, busyReason: "In a meeting" } : {}) },
];

/** The devices of a conversation key (a device ID, or person:<id>). */
function devicesOf(key: string): string[] {
  return key.startsWith("person:") ? people.find((p) => `person:${p.id}` === key)?.devices ?? [] : [key];
}

function snapshot(): Snapshot {
  const prompts: Snapshot["prompts"] = [];
  if (params.get("prompt") === "offer")
    prompts.push({ kind: "offer", id: 9, peerName: "maya-laptop (@maya)", shortId: "C0A1-7E22", items: ["Scans", "invoice-1182.pdf"], totalFiles: 14, totalBytes: 212 * MB, defaultDest: "/Users/you/Downloads" });
  const signedOut = params.get("account") === "signedOut";
  // ?account=signIn: waiting for the browser (for screenshots).
  const signingIn = params.get("account") === "signIn";
  return {
    me: { name: "studio", id: "3484".padEnd(64, "a"), shortId: "3484-3BF9", port: 47831, role: "both", system: "linux-wayland" },
    muted: { ...muted },
    settings: {
      name: "studio", port: 47831, downloadDir: "/Users/you/Downloads",
      closeToTray: true, readReceipts: true, chatKeepDays: 0, transport: "auto", respectGitignore: true,
      notifications: { enabled: true, showText: true, sound: true, inFront: false, people: true, myDevices: true, ring: true, transfers: true,
        collaboratorRequests: true, invitationsToApprove: true, invitationDecisions: true },
      shares: [
        { name: "Home", path: "/Users/you", writable: true },
        { name: "Projects", path: "/Users/you/Projects", writable: false },
      ],
    },
    peers: [
      { id: BRAVO, shortId: "FBDD-86D5", name: "bravo", online: true, lan: true, contact: false, person: "7", key: "bb".repeat(32), role: "both" },
      { id: ATLAS, shortId: "A17C-42E0", name: "atlas", online: true, lan: false, cli: true, path: "relay", contact: false, person: "7", key: "dd".repeat(32), role: "receiver",
        caps: { receive: true, tunnel: [[8080, 8080]], accept: { selection: [{ who: { person: 7 }, gets: { receive: true } }] }, ssh_in: [42] }, capsEditable: true },
      { id: BUILD, shortId: "9B3E-11D0", name: "build-box", online: true, lan: false, cli: true, path: "internet", contact: false, person: "7", key: "9c".repeat(32), role: "both" },
      { id: MAYA, shortId: "C0A1-7E22", name: "maya-laptop", online: true, away: true, lan: false, path: "internet", contact: true, person: "42", key: "ee".repeat(32), role: "both" },
      { id: MAYA_PHONE, shortId: "77E3-B0C1", name: "maya-phone", online: false, lan: false, contact: true, person: "42", key: "ff".repeat(32), role: "both" },
    ],
    transfers,
    prompts,
    // `?chats=none`: no messages yet; `?chats=held`: another process has them.
    chatsUnavailable: params.get("chats") === "held",
    chats: params.get("chats") ? [] : [
      { peer: BRAVO, unread: params.get("view") === "chat" || !messages[BRAVO].length ? 0 : 2,
        last: messages[BRAVO].length ? { preview: "Sending the report now — let me know…", ts: now - 60e3, outgoing: true } : null },
      { peer: ATLAS, unread: 0, last: null },
      { peer: MAYA, unread: 1, last: { preview: "old-cut.zip", ts: now - 2000e3, outgoing: false } },
      { peer: MAYA_PHONE, unread: 1, last: { preview: "On my way, sending from my phone", ts: now - 9000e3, outgoing: false } },
    ],
    people,
    log: ["studio (3484-3BF9) listening on port 47831", "Received Vacation 2026 (214 of 214 files updated)"],
    integrationInstalled: true,
    autostart: false,
    tunnel: { allow: tunnelAllow, connect: [...tunnelConnect], listen: [...tunnelListen] },
    remoteDesktop: { ...remoteDesktop },
    calls: callChoice,
    keyboardMouse: {
      allowControl: km.allowControl,
      naturalScrollingMouse: km.naturalMouse,
      naturalScrollingTrackpad: km.naturalTrackpad,
      keepScreensOn: km.keepScreensOn,
      screens: km.screens,
      desks: km.screens.length || km.desks.length > 1
        ? km.desks.map((d) => {
          const screens = d.active ? km.screens : d.screens;
          // `?session`: a remote desktop session with each desk's first device.
          const session = params.has("session") ? screens[0]?.device ?? null : null;
          return { id: d.id, name: d.name, active: d.active, available: d.available && !session, session, devices: screens.map((s) => s.device), screens };
        })
        : [],
      desksDisconnected: km.disconnected,
      status: {
        unavailable: null, canInject: true, canCapture: !params.has("noaccess"),
        // A wide display and a portrait one to its right.
        displays: [{ x: 0, y: 0, width: 2560, height: 1440 }, { x: 2560, y: 0, width: 1080, height: 1920 }],
        links: Object.fromEntries(km.screens.map((s) => [s.device, { state: "connected", path: "QUIC" } as const])),
        controlling: null, controlledBy: null,
      },
    },
    account: {
      status: signingIn ? "signIn" : signedOut ? "signedOut" : "online",
      detail: signingIn ? "https://sync.example.org/v1/login?state=4f9c2a7e1b8d3c6f0a5e9b2d7c4f1a8e" : null,
      server: "https://sync.example.org",
      serverBuild: signedOut || signingIn ? null : { version: "0.1.1", commit: "e149b2b", protocol: "1.1" },
      login: signedOut || signingIn ? null : "you", name: displayName ?? "You Example", displayName, githubName: "You Example", names: true, id: signedOut || signingIn ? null : "7", org: "my-lab",
      devices: [
        { key: "aa".repeat(32), shortId: "3484-3BF9", name: "studio", platform: "macos aarch64", online: true, lastSeenMs: Date.now(), isMe: true, pending: false, role: "both" },
        { key: "bb".repeat(32), shortId: "FBDD-86D5", name: "bravo", platform: "linux x86_64", online: true, lastSeenMs: Date.now(), isMe: false, pending: false, role: "both" },
        { key: "dd".repeat(32), shortId: "A17C-42E0", name: "atlas", platform: "linux aarch64", online: false, lastSeenMs: Date.now() - 3600e3, isMe: false, pending: false, role: "receiver" },
        { key: "ee".repeat(32), shortId: "5C2B-9E14", name: "laptop", platform: "linux x86_64", online: true, lastSeenMs: Date.now(), isMe: false, pending: true, role: "both" },
      ],
      contacts: [{ accountId: 42, login: "maya", devices: 2, online: 1, org: "space-lab", admin: true },
        ...(params.has("many") ? [{ accountId: 43, login: "noor", devices: 1, online: 0 }, { accountId: 44, login: "theo", devices: 1, online: 0 }] : [])],
      managed: [
        { key: "dd".repeat(32), shortId: "A17C-42E0", name: "atlas", sponsor: "you", sponsorId: 7, online: true, caps: { receive: true, tunnel: [[8080, 8080]] } },
        { key: "ab".repeat(32), shortId: "5D1F-0C2A", name: "lab-nas", sponsor: "maya", sponsorId: 42, online: false, caps: { receive: true, browse: true, accept: { selection: [{ who: { person: 42 }, gets: { receive: true } }] }, ssh_in: [99] } },
      ],
      invitesIn: [{ accountId: 77, login: "sam" }],
      invitesOut: [],
      blocked: [{ accountId: 666, login: "spammer" }],
      owners: [{ accountId: 4242, login: "lab-it" }],
      orgs,
      requests: {
        toDecide: [{ id: 3, orgId: 1, org: "space-lab", from: { accountId: 92, login: "lena" }, invitee: "new-student", createdMs: Date.now() - 3600e3, state: "pending", by: null, why: null }],
        mine: [{ id: 2, orgId: 2, org: "physics-dept", from: { accountId: 7, login: "you" }, invitee: "colleague@example.org", createdMs: Date.now() - 86400e3, state: "pending", by: null, why: null }],
      },
      awayMinutes,
      dnd: true,
      busyUntilMs: busy?.until ?? null,
      busyReason: busy?.reason ?? null,
      keys: [
        { id: "1f2e3d4c", fingerprint: "1F2E-3D4C", label: "lab-nas01", expiresMs: Date.now() + 20 * 3600e3, createdMs: Date.now() - 4 * 3600e3, role: "receiver" },
        { id: "8a7b6c5d", fingerprint: "8A7B-6C5D", label: "render-box", expiresMs: Date.now() + 6 * 86400e3, createdMs: Date.now() - 86400e3, role: "both" },
        { id: "0c9d8e7f", fingerprint: "0C9D-8E7F", label: "pi-garage", expiresMs: 0, createdMs: Date.now() - 3 * 86400e3, role: "sender" },
        { id: "4e3f2a1b", fingerprint: "4E3F-2A1B", label: "ci-runner-2", expiresMs: Date.now() + 40 * 60e3, createdMs: Date.now() - 20 * 60e3, role: "both" },
      ],
      newKey: null,
    },
  };
}

function listing(path: string): DirEntry[] {
  const d = (name: string, isDir: boolean, size: number, hoursAgo: number, hidden = false): DirEntry =>
    ({ name, isDir, size, mtime: Math.floor((now - hoursAgo * 3600e3) / 1000), hidden });
  if (path === "") return [d("Home", true, 0, 0), d("Projects", true, 0, 0)];
  return [
    d("Documents", true, 0, 5), d("Photos", true, 0, 30), d("Projects", true, 0, 2), d(".config", true, 0, 1, true),
    d("Q3-report.pdf", false, 1.2 * MB, 3), d("harbor.png", false, 2.4 * MB, 26), d("demo-recording.mp4", false, 48 * MB, 0.2),
    d("backup.zip", false, 310 * MB, 72), d("notes.md", false, 4200, 400), d("main.rs", false, 12_000, 1),
    d(".DS_Store", false, 6148, 1, true),
  ];
}

type MockRect = { x: number; y: number; width: number; height: number };
/** The mock speed test: when it started (0: none), and whether it was cancelled. */
let speedStart = 0;
/** The account's away time (minutes). */
let awayMinutes = 5;
/** The organizations, and their members (the mock's directory). */
const orgs = [
  { id: 1, login: "space-lab", admin: true, inviter: false, invites: true, settings: { directMessages: true, everyoneGroup: false, groupsByAdmins: false, directoryForAdmins: false, vetted: true },
    staff: [{ accountId: 7, login: "you", name: "You", admin: true, inviter: false }, { accountId: 42, login: "maya", name: "Maya Chen", admin: true, inviter: false }, { accountId: 91, login: "ravi", name: "Ravi Patel", admin: false, inviter: true }] },
  { id: 2, login: "physics-dept", admin: false, inviter: false, invites: true, settings: { directMessages: true, everyoneGroup: false, groupsByAdmins: false, directoryForAdmins: false, vetted: true }, staff: [] },
];
const members: Record<number, { accountId: number; login: string; name: string | null; admin: boolean; inviter: boolean }[]> = {
  1: [
    { accountId: 7, login: "you", name: "You", admin: true, inviter: false },
    { accountId: 42, login: "maya", name: "Maya Chen", admin: true, inviter: false },
    { accountId: 91, login: "ravi", name: "Ravi Patel", admin: false, inviter: true },
    { accountId: 92, login: "lena", name: null, admin: false, inviter: false },
  ],
  2: Array.from({ length: 60 }, (_, i) => ({ accountId: 200 + i, login: `student${i + 1}`, name: `Student ${i + 1}`, admin: i === 0, inviter: false })),
};
/** Do not disturb (`?busy` to start with it on). */
let busy: { until: number; reason: string | null } | null =
  params.get("busy") !== null ? { until: Date.now() + 75 * 60e3, reason: params.get("busy") || null } : null;
let speedCancelled = false;
/** Keyboard and mouse sharing (`?km`: bravo, a laptop, already to the left). */
let tunnelAllow = false;
const callDevices: CallDevices = {
  microphones: [{ id: "mic-1", name: "Built-in Microphone" }, { id: "mic-2", name: "USB Headset" }],
  speakers: [{ id: "spk-1", name: "Built-in Speakers" }, { id: "spk-2", name: "USB Headset" }],
  cameras: [{ id: "cam-1", name: "Integrated Camera" }],
  microphone: "mic-1", speaker: "spk-1",
};
let callChoice: CallChoice = { speakers: { id: "gone", name: "Conference Speaker" } };
let testing: ReturnType<typeof setInterval> | undefined;
const remoteDesktop = { allow: true, lockOnDisconnect: true, permitted: !params.has("noaccess"), videoKbps: 20000, audioKbps: 128, fps: 30 };
const tunnelConnect: string[] = ["22"];
const tunnelListen: string[] = [];
/** Who may connect to each user device. */
const guests: Record<string, Guest[]> = {};
const km: {
  disconnected: boolean; allowControl: boolean; naturalMouse: boolean; naturalTrackpad: boolean; keepScreensOn: boolean;
  screens: { device: string; x: number; y: number; displays: MockRect[] }[];
  desks: { id: string; name: string; active: boolean; available: boolean; screens: { device: string; x: number; y: number; displays: MockRect[] }[] }[];
} = {
  disconnected: false, allowControl: false, naturalMouse: false, naturalTrackpad: true, keepScreensOn: true,
  desks: [
    { id: "desk-1", name: "", active: true, available: true, screens: [] },
    { id: "desk-2", name: "Office", active: false, available: false, screens: [{ device: BRAVO, x: 2560, y: -200, displays: [{ x: 0, y: 0, width: 1512, height: 982 }] }] },
  ],
  screens: params.has("km") ? [{ device: BRAVO, x: -1512, y: 300, displays: [{ x: 0, y: 0, width: 1512, height: 982 }] }] : [],
};

const listeners: Record<string, ((p: unknown) => void)[]> = {};
const muted: Record<string, number> = {};
let displayName: string | null = null;
const push = () => listeners["state"]?.forEach((cb) => cb(snapshot()));
/** `?fail`: every action fails, to see how errors are shown. */
const READS = ["get_state", "chat_messages", "list_dir", "update_state", "chat_storage", "list_local", "paths_info", "ui_ready", "search"];

export const mock = {
  testMicrophone(onLevel: (level: number) => void) {
    clearInterval(testing);
    testing = setInterval(() => onLevel(0.05 + Math.random() * 0.4), 50);
  },
  /** `?calls=declined`: the camera was declined to RemoteSync. */
  testCamera(onFailed: (f: CameraFailed) => void) {
    if (params.get("calls") === "declined") setTimeout(() => onFailed({ why: "The camera was declined", declined: true }), 50);
  },
  async call<T>(cmd: string, args: Record<string, unknown>): Promise<T> {
    await new Promise((r) => setTimeout(r, 30));
    if (params.has("fail") && !READS.includes(cmd)) throw new Error("The server didn't respond. Try again in a moment.");
    switch (cmd) {
      case "get_state": return snapshot() as T;
      case "cli_tool_state": return { available: true, installed: false, stale: false } as T;
      case "set_cli_tool": return "remotesync is ready in Terminal (open a new window)" as T;
      case "service_state": return { available: true, enabled: false, stale: false, label: "Keep running when logged out", hint: "Requires administrator privileges." } as T;
      case "update_service": return "RemoteSync's service is up to date" as T;
      case "set_service": return "Runs when logged out" as T;
      case "login_screen_state": return { available: true, on: false, mine: false, owner: null } as T;
      case "set_login_screen": return "Your other devices can now type at the login screen" as T;
      case "chat_messages":
        return devicesOf(args.peer as string).flatMap((d) => messages[d] ?? []).sort((a, b) => a.ts - b.ts) as T;
      case "list_dir": return listing(args.path as string) as T;
      case "search": {
        const q = (args.query as string).toLowerCase();
        const hits = listing("Home").filter((e) => e.name.toLowerCase().includes(q))
          .map((entry) => ({ path: `Home/Documents/${entry.name}`, entry }));
        return { hits, truncated: false } as T;
      }
      case "chat_send_text": {
        // Like the backend: one message, sent to every device of the conversation.
        const id = `x${Date.now()}`;
        const first = devicesOf(args.peer as string)[0];
        messages = { ...messages, [first]: [...(messages[first] ?? []), {
          id, device: first, ts: Date.now(), outgoing: true, text: args.text as string, file: null,
          status: "sending", error: null, progress: null, rate: null,
        }] };
        push();
        // Like the backend: sending, then delivered once the device has it.
        setTimeout(() => {
          messages = { ...messages, [first]: messages[first].map((m) => (m.id === id ? { ...m, status: "delivered" } : m)) };
          push();
        }, 900);
        return undefined as T;
      }
      case "account_sign_in": case "account_sign_out": case "account_open_sign_in":
      case "account_remove": case "account_approve": case "account_rename": case "account_invite": case "account_answer":
        return undefined as T;
      case "speed_test": {
        speedStart = Date.now();
        speedCancelled = false;
        while (Date.now() - speedStart < 6000) {
          await new Promise((r) => setTimeout(r, 100));
          if (speedCancelled) { speedStart = 0; throw "cancelled"; }
        }
        speedStart = 0;
        const l = (m: number) => ({ minMs: m * 0.8, medianMs: m, samples: 10 });
        return { device: "bravo", path: "punched", bytes: 10 << 20, idle: l(12.4), upMbps: 231.4, upLoaded: l(38), downMbps: 198.7, downLoaded: l(44) } as T;
      }
      case "speed_progress": {
        if (!speedStart) return null as T;
        const t = (Date.now() - speedStart) / 1000;
        const step = t < 1 ? "latency" : t < 3.5 ? "upload" : "download";
        const f = step === "latency" ? t : step === "upload" ? (t - 1) / 2.5 : (t - 3.5) / 2.5;
        const total = step === "latency" ? 10 : 10 << 20;
        return { step, done: Math.floor(Math.min(f, 1) * total), total, mbps: step === "latency" ? 0 : 212.5, latencyMs: step === "latency" ? 12.4 : 38 } as T;
      }
      case "set_busy": {
        const minutes = args.minutes as number | null;
        busy = minutes ? { until: Date.now() + minutes * 60e3, reason: (args.reason as string | null) ?? null } : null;
        push();
        return undefined as T;
      }
      case "org_directory": {
        const q = (args.query as string).toLowerCase();
        const page = args.page as number;
        const all = (members[args.org as number] ?? []).filter((m) => m.login.toLowerCase().includes(q) || (m.name ?? "").toLowerCase().includes(q));
        return { members: all.slice(page * 50, page * 50 + 50), more: all.length > page * 50 + 50 } as T;
      }
      case "org_converse": case "org_set_role": case "org_decide": return undefined as T;
      case "call_place": case "call_answer": case "call_decline": case "call_mute": case "call_hang_up": return undefined as T;
      // `?window=call&calls=share|request|video|none|declined`: the call window with a call to look at.
      case "call_state": {
        if (params.get("window") !== "call") return null as T;
        const look = params.get("calls");
        return { peer: "Ann's MacBook", stage: "connected", since: Date.now() - 754e3, muted: look === "share",
          peerSound: { muted: look !== null && look !== "declined", noMicrophone: look === "none", noSpeakers: look === "none" },
          devices: look === "none" ? { microphones: [], speakers: [], cameras: [], microphone: null, speaker: null } : callDevices,
          sharing: look === "share" || look === "request", controlled: false, controlRequested: look === "request",
          camera: look === "video", peerVideo: look === "video" } as T;
      }
      case "call_show": case "call_share": case "call_stop_sharing": case "call_answer_control": case "call_take_back":
      case "call_devices": return callDevices as T;
      case "set_call_device":
        callChoice = { ...callChoice, [args.kind as string]: args.id === null ? undefined : { id: args.id, name: args.name } };
        push();
        return undefined as T;
      case "call_stop_test": clearInterval(testing); return undefined as T;
      case "call_stop_camera_test": case "call_camera_settings": return undefined as T;
      case "call_camera":
        if (params.get("calls") === "declined") listeners["call-camera-failed"]?.forEach((cb) => cb({ why: "The camera was declined", declined: true }));
        return undefined as T;
      case "call_keyframes": case "call_video": return undefined as T;
      case "account_set_name": {
        displayName = (args.name as string | null) ?? null;
        push();
        return undefined as T;
      }
      case "chat_mute": {
        if (args.until === null) delete muted[args.convo as string];
        else muted[args.convo as string] = args.until as number;
        push();
        return undefined as T;
      }
      case "org_invite": return true as T;
      case "set_org_settings": {
        const o = orgs.find((x) => x.id === args.org);
        if (o) o.settings = args.settings as typeof o.settings;
        push();
        return undefined as T;
      }
      case "set_away_minutes":
        awayMinutes = args.minutes as number;
        push();
        return undefined as T;
      case "speed_cancel":
        speedCancelled = true;
        return undefined as T;
      case "test_connection": {
        // After a while, like the real test: bravo on this network, atlas
        // (away) through the relay only.
        await new Promise((r) => setTimeout(r, 2500));
        const lan = args.deviceId === BRAVO;
        return (lan
          ? {
              device: "bravo", best: "lanUdp", steps: [
                { way: "lanUdp", outcome: "works", ms: 4, detail: "192.168.1.23:47831" },
                { way: "lanTcp", outcome: "notNeeded", ms: null, detail: "" },
                { way: "direct", outcome: "notNeeded", ms: null, detail: "" },
                { way: "relay", outcome: "notNeeded", ms: null, detail: "" },
              ],
            }
          : {
              device: "atlas", best: "relay", steps: [
                { way: "lanUdp", outcome: "unavailable", ms: null, detail: "not seen on this network" },
                { way: "lanTcp", outcome: "unavailable", ms: null, detail: "not seen on this network" },
                { way: "direct", outcome: "failed", ms: null, detail: "the networks didn't allow it" },
                { way: "relay", outcome: "works", ms: 420, detail: "https://sync.example.org" },
              ],
            }) as T;
      }
      case "account_uncontact": case "account_block": case "account_unblock": case "account_create_key": case "set_device_caps": case "account_revoke_key": case "account_clear_new_key":
        return undefined as T;
      case "paths_info": return (args.paths as string[]).map((p) => !/\.[a-z0-9]+$/i.test(p)) as T;
      case "chat_send_files": return 0 as T;
      case "chat_send_pasted": return undefined as T;
      case "view_screen": return undefined as T;
      case "viewing": return [] as T;
      case "sync_now": return [2, 3] as T;
      case "list_local": {
        const path = (args.path as string | null) ?? "/Users/you";
        const parent = path === "/" ? null : path.split("/").slice(0, -1).join("/") || "/";
        const places = [["Home", "/Users/you"], ["Desktop", "/Users/you/Desktop"], ["Documents", "/Users/you/Documents"], ["Downloads", "/Users/you/Downloads"], ["Computer", "/"]]
          .map(([name, p]) => ({ name, path: p }));
        return { path, parent, entries: listing("Home"), places } as T;
      }
      case "chat_delete_chat": {
        for (const d of devicesOf(args.peer as string)) messages = { ...messages, [d]: [] };
        push();
        return undefined as T;
      }
      case "discard_transfer": return 3 as T;
      case "chat_storage": return { messages: 1_843_200, attachments: 389_120_000 } as T;
      case "update_state": case "update_check": return {
        current: "0.1.0", commit: "bafbfeb", deviceProtocol: "1.0", serverProtocol: "1.1", available: cmd === "update_check" ? "0.2.0" : null,
        notes: cmd === "update_check" ? "Self-update, and an .rpm for Fedora." : null,
        busy: null, progress: null, error: null, checkedMs: cmd === "update_check" ? Date.now() : null,
      } as T;
      case "place_screen": {
        const { device, x, y, desk } = args as { device: string; x: number | null; y: number | null; desk: string | null };
        // A desk not in use keeps its arrangement; the one in use is km.screens.
        const other = km.desks.find((d) => d.id === desk && !d.active);
        const list = other ? other.screens : km.screens;
        const s = list.find((s) => s.device === device);
        const rest = list.filter((s) => s.device !== device);
        if (x === null || y === null) { if (other) other.screens = rest; else km.screens = rest; }
        else if (s) { s.x = x; s.y = y; }
        else list.push({ device, x, y, displays: [{ x: 0, y: 0, width: 1920, height: 1080 }] });
        push();
        return undefined as T;
      }
      case "save_desk_as": {
        const name = String(args.name).trim();
        if (km.desks.some((d) => d.name.toLowerCase() === name.toLowerCase())) throw new Error(`A desk named ${name} exists`);
        const id = `desk-${Date.now()}`;
        km.desks.forEach((d) => { if (d.active) d.screens = km.screens.map((x) => ({ ...x })); d.active = false; });
        km.desks.push({ id, name, active: true, available: true, screens: [] });
        push();
        return id as T;
      }
      case "new_desk": {
        const name = String(args.name).trim();
        if (km.desks.some((d) => d.name.toLowerCase() === name.toLowerCase())) throw new Error(`A desk named ${name} exists`);
        const id = `desk-${Date.now()}`;
        km.desks.push({ id, name, active: false, available: false, screens: [] });
        push();
        return id as T;
      }
      case "rename_desk": {
        const d = km.desks.find((d) => d.id === args.id);
        if (d) d.name = String(args.name).trim();
        push();
        return undefined as T;
      }
      case "use_desk": {
        const from = km.desks.find((d) => d.active), to = km.desks.find((d) => d.id === args.id);
        if (from && from !== to) from.screens = km.screens;
        if (to && from !== to) km.screens = to.screens;
        km.disconnected = false;
        km.desks.forEach((d) => { d.active = d.id === args.id; });
        push();
        return undefined as T;
      }
      case "disconnect_desks": {
        km.desks.forEach((d) => { if (d.active) { d.screens = km.screens; d.active = false; } });
        km.screens = [];
        km.disconnected = true;
        push();
        return undefined as T;
      }
      case "delete_desk": {
        km.desks = km.desks.filter((d) => d.id !== args.id);
        if (!km.desks.some((d) => d.active) && km.desks[0]) km.desks[0].active = true;
        push();
        return undefined as T;
      }
      case "write_ssh_config": return "Added studio.rs, maya-phone.rs. Try: ssh studio.rs" as T;
      case "device_guests": return (guests[args.device as string] ?? []) as T;
      case "give_access": case "remove_access": {
        const { device, accountId, ssh, ports } = args as { device: string; accountId: number; ssh: boolean; ports: string };
        const rest = (guests[device] ?? []).filter((g) => g.account !== accountId);
        const login = people.find((p) => p.id === String(accountId))?.name ?? "";
        guests[device] = cmd === "remove_access" ? rest
          : [...rest, { account: accountId, login, ssh, ports: ports.split(",").map((x) => x.trim()).filter(Boolean) }];
        return guests[device] as T;
      }
      case "show_transfer": console.info(`show_transfer ${args.id}`); return undefined as T;
      case "set_tunnel_allow": tunnelAllow = args.allow as boolean; push(); return undefined as T;
      case "set_tunnel_ports": {
        const list = args.listen ? tunnelListen : tunnelConnect;
        const t = String(args.ports).trim().toLowerCase();
        list.splice(0, list.length, ...(t === "none" || t === "" ? [] : t === "any" ? ["any"] : t.split(",").map((x) => x.trim()).filter(Boolean)));
        push();
        return undefined as T;
      }
      case "set_keep_screens_on":
        km.keepScreensOn = args.on as boolean;
        push();
        return undefined as T;
      case "set_remote_desktop_frame_rate":
        remoteDesktop.fps = args.fps as number;
        push();
        return undefined as T;
      case "set_remote_desktop_bitrates":
        remoteDesktop.videoKbps = args.videoKbps as number;
        remoteDesktop.audioKbps = args.audioKbps as number;
        push();
        return undefined as T;
      case "request_remote_desktop_access": return undefined as T;
      case "set_remote_desktop":
        remoteDesktop.allow = args.allow as boolean;
        remoteDesktop.lockOnDisconnect = args.lockOnDisconnect as boolean;
        push();
        return undefined as T;
      case "set_keyboard_mouse":
        km.allowControl = args.allowControl as boolean;
        km.naturalMouse = args.naturalMouse as boolean;
        km.naturalTrackpad = args.naturalTrackpad as boolean;
        push();
        return undefined as T;
      default: return undefined as T;
    }
  },
  on(event: string, cb: (p: unknown) => void): () => void {
    // Wrap so unsubscribing removes this registration only, even when the
    // same callback is registered twice (React StrictMode).
    const entry = (p: unknown) => cb(p);
    (listeners[event] ??= []).push(entry);
    return () => { listeners[event] = listeners[event].filter((c) => c !== entry); };
  },
  mediaUrl(_peer: string, id: string): string {
    return id === "m5" ? "" : "/mock/harbor.png";
  },
  async pick(_dirs: boolean): Promise<string[]> {
    return ["/Users/you/Documents/Q3-report.pdf"];
  },
};
