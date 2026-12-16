// The Privacy & Security notice's text (from docs/security-notice.md). Its
// version: raise it when the text changes, and the bubble shows again.

export const NOTICE_VERSION = 1;

export type System = "macos" | "windows" | "linux-x11" | "linux-wayland";
/** A point, or a point with sub-points. `*italic*`, `**bold**`. */
export type Item = string | [string, string[]];

export const GENERAL: Item[] = [
  "With *Allow control from my devices* on, other devices associated with your account can move the pointer, click and type on this machine. Devices belonging to a collaborator never get input control. Remote control only works on devices in the same local network.",
  "Bidirectional clipboard sharing is implemented, meaning text in clipboard can be read by multiple devices associated with your account.",
  "Other devices associated with your account can browse and copy only the folders this device shares. Collaborators can only send you files and messages. Messages reach all online devices associated with your account. Files only reach one device that accepts the file transfer request.",
  "SSH and tunnels stay off until you turn them on.",
  "Connections are end-to-end encrypted. In most instances, a direct connection exists between the devices, with the relay server only participating in connection orchestration. In the rare case a direct connection is not possible, the relay server only passes messages, and cannot decrypt them.",
];

export const SYSTEMS: { system: System; title: string; items: Item[] }[] = [
  { system: "macos", title: "macOS", items: [
    "**Accessibility:** RemoteSync can click and type in any app. Required for your other devices to control this Mac.",
    "**Input Monitoring:** RemoteSync monitors keyboard and mouse input. Required to forward them to another computer when the pointer crosses an edge (remote device control).",
    "macOS allows interaction with the lock screen, but does not allow reading password from the entered password field.",
  ] },
  { system: "windows", title: "Windows", items: [
    "**Input Monitoring:** RemoteSync monitors keyboard and mouse input. Required to forward them to another computer when the pointer crosses an edge (remote device control).",
    "With *Keep running when signed out* on, a RemoteSync helper runs as SYSTEM on this computer's screen. Your other devices can then type into the lock screen and into administrator prompts, and approve them.",
    "A firewall rule lets your devices on this network reach RemoteSync.",
  ] },
  { system: "linux-x11", title: "Linux (X11)", items: [
    "X11 lets any program see and fake keyboard and mouse input, and read the clipboard. RemoteSync does not need extra permission for that, and other programs do not require extra permission either.",
    "Input from your other devices reaches the lock screen, so you can type the password from there.",
  ] },
  { system: "linux-wayland", title: "Linux (Wayland)", items: [
    "**Virtual keyboard and pointer:** the package lets whoever is signed in create virtual input devices (similar to Sunshine, a low-latency remote desktop host). Any program you run can use them to type and click, the lock screen included. RemoteSync implements this to allow your other devices to unlock this computer.",
    "**Clipboard:** RemoteSync reads and writes the clipboard of every app, and is not limited to the application in the foreground.",
    ["**Sharing keyboard and mouse from the client:**", [
      "On GNOME and KDE, the desktop asks you each time RemoteSync starts.",
      "On COSMIC and other desktops without that prompt, RemoteSync keeps a thin, invisible strip at the screen edges that other devices sit beyond. Touching a strip hands it the keyboard and pointer until they come back.",
    ]],
    "**Receiving control without the virtual devices:** the desktop asks for permission once, and records it.",
  ] },
];

const SEEN = "remotesync.noticeSeen";

/** The notice was accepted here, at this version. */
export function noticeSeen(): boolean {
  try {
    return Number(localStorage.getItem(SEEN)) >= NOTICE_VERSION;
  } catch {
    return false;
  }
}

export function setNoticeSeen() {
  try {
    localStorage.setItem(SEEN, String(NOTICE_VERSION));
  } catch {
    // Shown again next time: no harm.
  }
}
