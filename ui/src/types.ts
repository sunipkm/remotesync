// Mirrors src-tauri/src/dto.rs.

export type Transport = "auto" | "quic" | "tcp";

export interface Snapshot {
  /** `role`: what this device may do with files (its enrollment key's). */
  me: { name: string; id: string; shortId: string; port: number; role: Role; system?: "macos" | "windows" | "linux-x11" | "linux-wayland" };
  settings: Settings;
  /** Muted conversations (by key): until when (ms; 0: until unmuted). */
  muted?: Record<string, number>;
  peers: Peer[];
  transfers: Transfer[];
  prompts: Prompt[];
  chats: ChatSummary[];
  /** The chat history cannot be read now: another RemoteSync process has it
   *  (absent from an older daemon). */
  chatsUnavailable?: boolean;
  /** This account ("My devices") and each collaborator, with their devices. */
  people: Person[];
  log: string[];
  integrationInstalled: boolean;
  autostart: boolean;
  account: AccountState;
  keyboardMouse: KeyboardMouse;
  /** Absent from an older daemon. */
  remoteDesktop?: RemoteDesktop;
  /** What calls use here (none from an older service). */
  calls?: CallChoice;
  /** Tunnels to this device (ssh, port forwards from your other devices). */
  tunnel: { allow: boolean; connect: string[]; listen: string[] };
}

/** A neighbour's link: `path` as transfers report it (QUIC, TCP, direct). */
export type KmLink = { state: "offline" } | { state: "connected"; path: string } | { state: "relayOnly" } | { state: "notLocal" } | { state: "refused"; why: string };

/** A desk: devices used together in one place. Named desks are profiles,
 *  several of which may hold the same devices. */
export interface Desk {
  id: string;
  /** Empty for a desk that was never named. */
  name: string;
  /** Its devices besides this computer. */
  devices: string[];
  /** The desk in use. */
  active: boolean;
  /** Its devices are all reachable directly now, and `session` is not set. */
  available: boolean;
  /** Its device that this computer has a remote desktop session with: the
   *  desk cannot be used until the session ends (absent from an older daemon). */
  session?: string | null;
  /** Its arrangement (this computer's desktop box at 0, 0). */
  screens: Screen[];
}

/** Remote desktop to this computer. */
export interface RemoteDesktop {
  /** Your other devices may view and control this screen. */
  allow: boolean;
  /** The screen locks when the last session that controlled it ends. */
  lockOnDisconnect: boolean;
  /** The system lets RemoteSync share the screen (macOS asks). */
  permitted?: boolean;
  /** Asked of the devices this one controls, in kbit/s (absent from an
   *  older daemon). */
  videoKbps?: number;
  audioKbps?: number;
  /** Frames per second asked of them (absent from an older daemon). */
  fps?: number;
}

/** Keyboard and mouse sharing: settings and what's going on. */
export interface KeyboardMouse {
  allowControl: boolean;
  naturalScrollingMouse: boolean;
  naturalScrollingTrackpad: boolean;
  /** This screen stays on while another device at the desk is used. */
  keepScreensOn?: boolean;
  /** The arranged devices (this computer's desktop box is at 0, 0). */
  screens: Screen[];
  /** The desks this computer is in. */
  desks: Desk[];
  /** Disconnected from all desks, until a device of another desk connects,
   *  the network changes or a desk is chosen (absent from an older daemon). */
  desksDisconnected?: boolean;
  status: {
    /** Why this computer can't take part at all (e.g. a Wayland session). */
    unavailable: string | null;
    canInject: boolean;
    canCapture: boolean;
    /** This computer's displays (monitors), relative to its desktop box. */
    displays: Rect[];
    links: Record<string, KmLink>;
    /** The device this computer's keyboard and mouse are on now. */
    controlling: string | null;
    /** The device whose keyboard and mouse are on this computer now. */
    controlledBy: string | null;
  };
}

export type AccountStatus = "signedOut" | "connecting" | "signIn" | "online" | "offline" | "unverified" | "denied";

export interface AccountState {
  status: AccountStatus;
  /** The sign-in URL, or why it's offline / denied. */
  detail: string | null;
  server: string | null;
  /** What the server said about itself when this device last connected
   *  (version and commit are empty from servers older than protocol 1.1). */
  serverBuild: { version: string; commit: string; protocol: string } | null;
  /** Known once signed in (also while the server is unreachable). */
  login: string | null;
  /** The name others see: the display name set, else the GitHub profile name (null: the login). */
  name?: string | null;
  /** The display name as set, and the GitHub profile name; `names`: the server keeps display names. */
  displayName?: string | null;
  githubName?: string | null;
  names?: boolean;
  /** The account's ID: the person in `people` that is "My devices". */
  id: string | null;
  org: string | null;
  devices: AccountDevice[];
  contacts: AccountContact[];
  /** To an admin: every managed device on the server. */
  managed: ManagedDevice[];
  invitesIn: AccountRef[];
  invitesOut: AccountRef[];
  /** Accounts blocked: their requests are dropped. */
  blocked: AccountRef[];
  /** The server's Owners (whom to reach out to; Admins of every organization). */
  owners: AccountRef[];
  /** The GitHub organizations this account belongs to on the server. */
  orgs: Org[];
  /** Invitation requests: to decide (pending), and asked for. */
  requests: { toDecide: InviteRequest[]; mine: InviteRequest[] };
  /** Minutes unused before devices count as away (none: the server doesn't keep it). */
  awayMinutes?: number | null;
  /** Do not disturb: until when (Unix ms) and why; whether the server keeps it. */
  busyUntilMs?: number | null;
  busyReason?: string | null;
  dnd?: boolean;
  keys: EnrollKey[];
  /** An enrollment key just created here; shown once, for ten minutes. */
  newKey: NewKey | null;
}

export interface AccountDevice {
  key: string;
  shortId: string;
  name: string;
  platform: string;
  online: boolean;
  lastSeenMs: number;
  isMe: boolean;
  /** Waits for approval: signed in with a GitHub code or token. */
  pending: boolean;
  role: Role;
}

/** A managed device, as an admin sees it: its sponsor and whole
 *  capabilities (none if they don't check). */
export interface ManagedDevice { key: string; shortId: string; name: string; sponsor: string; sponsorId: number; online: boolean; caps: Caps | null }
/** A collaborator who may connect to a user device: over SSH, and to the
 *  ports and ranges (`5432`, `8000-8100`, `udp/53`). */
export interface Guest { account: number; login: string; ssh: boolean; ports: string[] }
/** A collaborator; `org`: begun through that organization without an
 *  invitation, so it ends when the two no longer share one. */
export interface AccountContact { accountId: number; login: string; name?: string | null; devices: number; online: number; org?: string | null; admin?: boolean }
export interface AccountRef { accountId: number; login: string }
/** An organization's settings; its owners change them. */
export interface OrgSettings { directMessages: boolean; everyoneGroup: boolean; groupsByAdmins: boolean; directoryForAdmins: boolean; vetted: boolean }
/** A GitHub organization of the account; `owner`: this account is one of its owners. */
export interface Org {
  id: number; login: string;
  /** One of its Admins: changes its settings and roles. */
  admin: boolean;
  /** One of its Inviters: invitations without vetting. */
  inviter: boolean;
  /** Members can invite others from the app (the server has a token for it). */
  invites: boolean;
  settings: OrgSettings;
  /** To an Admin: its Admins and Inviters. */
  staff: Member[];
}
/** A member listed in an organization's directory. */
export interface Member { accountId: number; login: string; name: string | null; admin: boolean; inviter: boolean }
/** An invitation a member asked for, in an organization that vets them. */
export interface InviteRequest {
  id: number; orgId: number; org: string; from: AccountRef; invitee: string; createdMs: number;
  state: "pending" | "sent" | "declined" | "failed" | "expired";
  /** Who decided it. */
  by: string | null;
  /** Why GitHub refused it. */
  why: string | null;
}
export type OrgRole = "admin" | "inviter";
/** A page of an organization's directory; `more`: further pages follow. */
export interface DirectoryPage { members: Member[]; more: boolean }
/** The ways of reaching a device, in the order the test tries them. */
export type ConnWay = "lanUdp" | "lanTcp" | "punched" | "direct" | "relay";
export type ConnOutcome = "works" | "failed" | "notNeeded" | "unavailable";
export interface ConnStep { way: ConnWay; outcome: ConnOutcome; ms: number | null; detail: string }
/** "Test": the ways tried in order, stopping at the first that works. */
export interface ConnTest { device: string; steps: ConnStep[]; best: ConnWay | null }

/** Round trips, in milliseconds. */
export interface Latency { minMs: number; medianMs: number; samples: number }
/** A speed test: `bytes` each way; latency idle, and while each direction runs. */
export interface SpeedTest {
  device: string; path: string; bytes: number;
  idle: Latency; upMbps: number; upLoaded: Latency; downMbps: number; downLoaded: Latency;
}

/** A running speed test: `done` of `total` pings (latency) or bytes. */
export interface SpeedProgress { step: "latency" | "upload" | "download"; done: number; total: number; mbps: number; latencyMs: number | null }

/** What a device may do with files (from its enrollment key). */
export type Role = "both" | "sender" | "receiver";
/** A live enrollment key (each signs in one device). `expiresMs` 0: never. */
export interface EnrollKey { id: string; fingerprint: string; label: string; expiresMs: number; createdMs: number; role: Role; caps?: Caps | null }

/** Ports, both ends included. */
export type Ports = [number, number];
/** Which devices: none, any, or these (device IDs). */
export type Devices = "none" | "any" | { only: string[] };
/** Who an Accept entry is: a person (their user devices), or one of the
 *  sponsor's managed devices. */
export type Who = { person: number } | { device: string };
/** Names, or prefixes of names: none, all, or these (topics and commands
 *  match by prefix, services by whole name). */
export type Names = "none" | "any" | { only: string[] };
/** Remote Desktop: nothing, the picture only, or the picture and input. */
export type Desktop = "none" | "view" | "control";
/** What an entry gets; nothing set: a hello and the tests only. */
export interface Gets {
  receive?: boolean; send?: boolean; browse?: boolean; tunnel?: Ports[]; listen?: Ports[];
  stream_in?: boolean; services?: Names; topics?: Names; commands?: Names; desktop?: Desktop;
}
export interface Entry { who: Who; gets: Gets }
/** The sponsor's user devices with everything, or these entries only. */
export type Accept = "any" | { selection: Entry[] };
/** What may be done with a managed device (docs/CAPABILITIES.md).
 *  Missing fields are off or empty. */
export interface Caps {
  receive?: boolean;
  send?: boolean;
  browse?: boolean;
  tunnel?: Ports[];
  listen?: Ports[];
  ssh_out?: Devices;
  accept?: Accept;
  /** Collaborators (accounts) who may SSH in, besides the sponsor. */
  ssh_in?: number[];
  /** Streams may be opened to it. */
  stream_in?: boolean;
  /** Application services others may open streams to. */
  services?: Names;
  /** Bus topics others may subscribe to, by prefix. */
  topics?: Names;
  /** Bus commands others may call, by prefix. */
  commands?: Names;
  /** It enrolls and configures a fleet of devices: a manager. */
  manage?: boolean;
  /** Its screen may be viewed, or controlled (a host device); the
   *  sponsor's own devices control it whatever this says. */
  desktop?: Desktop;
}
export interface NewKey { key: string; fingerprint: string; name: string }

export interface Settings {
  name: string;
  port: number;
  downloadDir: string;
  closeToTray: boolean;
  /** Tell senders when their messages were read here. */
  readReceipts: boolean;
  /** Days of chat history kept on this device (0: all). */
  chatKeepDays: number;
  transport: Transport;
  respectGitignore: boolean;
  shares: Share[];
  notifications: NotificationSettings;
}

/** Settings → Notifications, on this device. Calls, file offers and new
 *  devices on the account always notify. */
export interface NotificationSettings {
  enabled: boolean;
  showText: boolean;
  /** System notifications make the system's notification sound. */
  sound: boolean;
  /** System notifications also while the window is in front. */
  inFront: boolean;
  people: boolean;
  myDevices: boolean;
  /** Calls ring this device. */
  ring: boolean;
  transfers: boolean;
  collaboratorRequests: boolean;
  invitationsToApprove: boolean;
  invitationDecisions: boolean;
}

export interface Share {
  name: string;
  path: string;
  writable: boolean;
}

export interface Peer {
  id: string;
  shortId: string;
  name: string;
  online: boolean;
  /** It said it's asleep: not reachable until it wakes. */
  asleep?: boolean;
  /** Online, but no one has used it for the away time. */
  away?: boolean;
  /** Headless: no one at it to be away. */
  cli?: boolean;
  /** A host device: its screen is viewed and controlled, with no app on it. */
  host?: boolean;
  /** How it's reached (the relay is slower); none until it has been. */
  path?: "local" | "internet" | "relay" | null;
  /** On this network: connections go straight over the LAN. */
  lan: boolean;
  /** A collaborator's device: chat and file offers only, no browsing. */
  contact: boolean;
  /** The person (account ID) it belongs to. */
  person: string | null;
  /** Its key on the account (to rename or remove it). */
  key: string | null;
  /** What it may do with files (its enrollment key's). */
  role: Role;
  /** A managed device's capabilities, checked. */
  caps?: Caps | null;
  /** This device may change them (their sponsor, or an admin). */
  capsEditable?: boolean;
  /** Listed, but not signed by this server's key: never edited. */
  capsUnverified?: boolean;
  /** The name of the manager whose fleet it is in, if any. */
  manager?: string | null;
}

/** A folder on this computer, for the built-in picker. */
export interface LocalListing {
  path: string;
  parent: string | null;
  entries: DirEntry[];
  places: { name: string; path: string }[];
}

/** An account and its devices: this one ("My devices"), or a collaborator. */
export interface Person {
  /** Account ID. */
  id: string;
  /** GitHub login. */
  name: string;
  /** The name to show: their display name, or GitHub profile name. */
  displayName?: string | null;
  devices: string[];
  /** Busy (Do not disturb) until then (Unix ms), and why. */
  busyUntilMs?: number | null;
  busyReason?: string | null;
}

export interface Transfer {
  id: number;
  /** When it started (ms since 1970). */
  startedMs: number;
  direction: "outgoing" | "incoming";
  /** The other device's name, as shown. */
  peer: string;
  /** The other device's ID, once connected. */
  peerId: string | null;
  label: string;
  state: "waiting" | "running" | "done" | "failed";
  message: string | null;
  transport: string | null;
  fraction: number;
  doneBytes: number;
  totalBytes: number;
  doneFiles: number;
  totalFiles: number;
  rate: number | null;
  etaSecs: number | null;
  current: string;
  elapsedSecs: number | null;
  averageRate: number | null;
  summary: Summary | null;
  canResume: boolean;
  /** Its item (received, downloaded or sent) can be shown in the file manager. */
  canShow: boolean;
  canDiscard: boolean;
}

export interface Summary {
  filesTotal: number;
  filesTransferred: number;
  filesFailed: number;
  bytesSent: number;
  bytesLogical: number;
  deleted: number;
}

/** A collaborator offers files (shown on all of this account's devices;
 *  the first to accept takes them). */
export type Prompt = {
      kind: "offer";
      id: number;
      peerName: string;
      shortId: string;
      items: string[];
      totalFiles: number;
      totalBytes: number;
      defaultDest: string;
    };

export interface ChatSummary {
  peer: string;
  unread: number;
  last: { preview: string; ts: number; outgoing: boolean } | null;
}

export interface Message {
  id: string;
  /** The device this copy is with (where an incoming one came from). */
  device: string;
  ts: number;
  outgoing: boolean;
  text: string | null;
  file: FileInfo | null;
  /** Outgoing: sending → waiting (recipient offline, "Sent") → delivered →
   *  read; or failed. Incoming: received → read (seen here). */
  status: "sending" | "waiting" | "delivered" | "read" | "failed" | "received" | "awaiting" | "offered" | "receiving" | "declined";
  error: string | null;
  progress: number | null;
  rate: number | null;
}

export interface FileInfo {
  name: string;
  size: number;
  kind: "image" | "video" | "audio" | "document";
  available: boolean;
}

export interface DirEntry {
  name: string;
  isDir: boolean;
  size: number;
  mtime: number;
  hidden: boolean;
}

export interface SearchResult {
  hits: { path: string; entry: DirEntry }[];
  truncated: boolean;
}

/** One device, or a person (account ID): all their devices are offered
 *  it, and the first to accept takes it. */
export type Target = { device: string } | { person: string };

/** Something to tell the user, with what they can do about it. */
/** News of a call: with whom, and what became of it. */
export type CallUpdate =
  | { peer: string; state: "ringing" }
  | { peer: string; state: "connected" }
  | { peer: string; state: "peerSound" | "devices" }
  | { peer: string; state: "ended"; why: string }
  /** This side shares a screen or a window, or no longer does (`why`: empty when stopped here). */
  | { peer: string; state: "sharing"; on: boolean; why: string }
  /** The other device asks to control this side's shared screen. */
  | { peer: string; state: "controlRequested" }
  /** The other device controls this side's shared screen, or no longer. */
  | { peer: string; state: "controlled"; on: boolean };

/** A microphone, speakers or a camera: the system's ID of it, and its name. */
export interface CallDevice {
  id: string;
  name: string;
}

export type CallDeviceKind = "microphone" | "speakers" | "camera";

/** The devices calls use on this computer, where one was chosen (else the
 *  system's default). */
export type CallChoice = Partial<Record<CallDeviceKind, CallDevice>>;

/** Why the camera stopped; `declined`: the user declined it to RemoteSync, and
 *  only the system's settings permit it. */
export interface CameraFailed {
  why: string;
  declined: boolean;
}

/** This computer's devices for calls, and the ones in use (IDs). */
export interface CallDevices {
  microphones: CallDevice[];
  speakers: CallDevice[];
  cameras: CallDevice[];
  microphone: string | null;
  speaker: string | null;
}

/** The call in progress, as the app keeps it (`call_state`, `call-state`). */
export interface CallState {
  peer: string;
  /** Ringing the other side, the other side rings, answered here, or talking. */
  stage: "calling" | "ringing" | "connecting" | "connected";
  /** When it connected (Unix time in milliseconds). */
  since: number | null;
  muted: boolean;
  /** The other side muted, or has no microphone or no speakers. */
  peerSound: { muted: boolean; noMicrophone: boolean; noSpeakers: boolean };
  /** This side's devices, and the ones in use; null until they were opened. */
  devices: CallDevices | null;
  /** This side shares a screen or a window. */
  sharing: boolean;
  /** The other device controls the shared screen. */
  controlled: boolean;
  /** The other device asks to control the shared screen. */
  controlRequested: boolean;
  /** This side's camera is sent. */
  camera: boolean;
  /** The other device's video comes. */
  peerVideo: boolean;
}

export interface Notice {
  kind: "newDevice" | "deviceWaiting" | "collaborator" | "inviteRequest" | "inviteDecided" | "call";
  title: string;
  body: string;
  /** For a new device: its key, to remove it. */
  key: string | null;
}

/** Self-update (Settings → Updates). */
export interface UpdateInfo {
  current: string;
  /** The commit this build is from (short ID; "-dirty" with local changes). */
  commit: string;
  /** The protocols this build speaks: with other devices, with the server. */
  deviceProtocol: string;
  serverProtocol: string;
  /** A newer release on offer. */
  available: string | null;
  notes: string | null;
  busy: "checking" | "downloading" | "installing" | null;
  /** 0–1 while downloading, when the size is known. */
  progress: number | null;
  error: string | null;
  checkedMs: number | null;
}

/** A display's top-left corner and size, in pointer units. */
export interface Rect { x: number; y: number; width: number; height: number }

/** A device in the keyboard and mouse arrangement: where its desktop box
 *  (the box around its displays) is, and its displays relative to it. */
export interface Screen { device: string; x: number; y: number; displays: Rect[] }

/** Linux and Windows: input at the login screen, through one administrator's RemoteSync. */
export interface LoginScreenState {
  /** Offered to this user: an administrator whose RemoteSync runs from boot. */
  available: boolean;
  on: boolean;
  /** This user turned it on: only they turn it off. */
  mine: boolean;
  owner: string | null;
}

/** RemoteSync as a system service (Linux and Windows). */
export interface ServiceState {
  available: boolean;
  enabled: boolean;
  /** Runs an older build than this app (Windows): updating asks for an administrator. */
  stale: boolean;
  /** The setting's name and hint, in this system's terms. */
  label: string;
  hint: string;
}

/** macOS: the `remotesync` command in Terminal (links under /usr/local). */
export interface CliToolState {
  available: boolean;
  installed: boolean;
  /** Installed, but this version's man pages or completions aren't all linked. */
  stale: boolean;
}
