// Mirrors src-tauri/src/dto.rs.

export type Transport = "auto" | "quic" | "tcp";

export interface Snapshot {
  me: { name: string; id: string; shortId: string; port: number };
  settings: Settings;
  peers: Peer[];
  nearby: Nearby[];
  transfers: Transfer[];
  prompts: Prompt[];
  chats: ChatSummary[];
  /** Contacts grouped under one name. */
  people: Person[];
  log: string[];
  integrationInstalled: boolean;
  autostart: boolean;
  account: AccountState;
}

export type AccountStatus = "signedOut" | "connecting" | "signIn" | "online" | "offline" | "denied";

export interface AccountState {
  status: AccountStatus;
  /** The sign-in URL, or why it's offline / denied. */
  detail: string | null;
  server: string | null;
  login: string | null;
  org: string | null;
  /** This device waits for approval from another of the account's. */
  pending: boolean;
  devices: AccountDevice[];
  contacts: AccountContact[];
  invitesIn: AccountRef[];
  invitesOut: AccountRef[];
  keys: EnrollKey[];
  /** An enrollment key just created; shown once. */
  newKey: string | null;
}

export interface AccountDevice {
  key: string;
  shortId: string;
  name: string;
  platform: string;
  pending: boolean;
  /** Approved through a chain this device verifies (or this device). */
  trusted: boolean;
  online: boolean;
  lastSeenMs: number;
  isMe: boolean;
}

export interface AccountContact { accountId: number; login: string; devices: number; online: number }
export interface AccountRef { accountId: number; login: string }
export interface EnrollKey { id: string; label: string; usesLeft: number; expiresMs: number }

export interface Settings {
  name: string;
  port: number;
  downloadDir: string;
  acceptUnpaired: boolean;
  closeToTray: boolean;
  transport: Transport;
  respectGitignore: boolean;
  shares: Share[];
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
  address: string | null;
  manualAddr: string | null;
  /** Someone else's device: chat and file offers only, no browsing. */
  contact: boolean;
  /** Reachable through the account, anywhere. */
  viaAccount: boolean;
  /** A contact the server introduced whose code nobody compared yet. */
  unverified: boolean;
}

/** A folder on this computer, for the built-in picker. */
export interface LocalListing {
  path: string;
  parent: string | null;
  entries: DirEntry[];
  places: { name: string; path: string }[];
}

/** Contact devices grouped under one name (one conversation). */
export interface Person {
  id: string;
  name: string;
  devices: string[];
}

export interface Nearby {
  id: string;
  shortId: string;
  name: string;
  address: string;
}

export interface Transfer {
  id: number;
  direction: "outgoing" | "incoming";
  peer: string;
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

export type Prompt =
  | { kind: "pairIn"; id: number; peerName: string; shortId: string; code: string; contact: boolean }
  | { kind: "pairOut"; id: number; peerName: string; shortId: string; code: string; contact: boolean }
  | {
      kind: "offer";
      id: number;
      peerName: string;
      shortId: string;
      /** From a contact (else an unpaired device). */
      contact: boolean;
      code: string;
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
  status: "sending" | "sent" | "failed" | "received" | "awaiting" | "offered" | "receiving" | "declined";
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

export type Target = { device: string } | { addr: string };

/** What an identity file holds, shown before importing it. */
export interface IdentityPreview {
  name: string;
  shortId: string;
  peers: number;
  current: boolean;
}
