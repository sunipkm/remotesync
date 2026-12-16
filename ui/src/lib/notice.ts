// The Privacy & Security notice's text (from docs/security-notice.md). Its
// version: raise it when the text changes, and the bubble shows again.

export const NOTICE_VERSION = 2;

export type System = "macos" | "windows" | "linux-x11" | "linux-wayland";
/** A point, or a point with sub-points. `*italic*`, `**bold**`. */
export type Item = string | [string, string[]];

export const GENERAL: Item[] = [
  "Other devices of your account can browse, copy and write the folders this device shares, and can delete files in writable folders when mirroring. By default, the home folder is shared and writable. Sharing only the folders other devices need, under *Settings → Shared Folders*, is recommended.",
  "Collaborators can send messages and offer files and folders. Each transfer, which may contain several files and folders, must be accepted, and is saved to a folder you choose. Chat attachments of up to 10 MB are received without confirmation, and stored with the chat history. Collaborators have no access to your files.",
  "Messages reach every online device of your account. A file offered to you is delivered to the first of your devices that accepts it.",
  "With *Allow control from my devices* enabled, other devices of your account on the same local network can move the pointer, click and type on this computer. Collaborators' devices never receive input control.",
  "When control passes between devices, the text on the clipboard (up to 1 MB) is transferred to the device receiving control.",
  "SSH and tunnels are disabled until enabled under *Settings → Remote Access*.",
  "All connections are end-to-end encrypted. Devices connect directly when possible; otherwise the relay forwards traffic it cannot decrypt. The server coordinates connections and stores account data, but cannot read files or messages.",
];

export const SYSTEMS: { system: System; title: string; items: Item[] }[] = [
  { system: "macos", title: "macOS", items: [
    "**Accessibility:** permits RemoteSync to click and type in any application. Required for other devices to control this Mac.",
    "**Input Monitoring:** permits RemoteSync to receive all keyboard and mouse input. Required to forward input to another computer when the pointer crosses a screen edge.",
    "Input from other devices reaches the lock screen, but macOS prevents RemoteSync from reading text typed into password fields.",
  ] },
  { system: "windows", title: "Windows", items: [
    "**Keyboard and mouse hook:** while input sharing is configured, RemoteSync receives all keyboard and mouse input on this computer. Required to forward input to another computer when the pointer crosses a screen edge.",
    "With *Keep running when signed out* enabled, a RemoteSync helper runs as SYSTEM on this computer's screen. Other devices of your account can then type into the lock screen and into administrator prompts, and approve them.",
    "With *Keep running when signed out* enabled, a firewall rule allows incoming connections to RemoteSync on every network profile. RemoteSync accepts connections only from authenticated devices of your account and of your collaborators.",
  ] },
  { system: "linux-x11", title: "Linux (X11)", items: [
    "X11 permits any program to observe and simulate keyboard and mouse input, and to read the clipboard, without additional permission. RemoteSync uses this access; other programs have it as well.",
    "Input from other devices reaches the lock screen, so the password can be typed from another computer.",
  ] },
  { system: "linux-wayland", title: "Linux (Wayland)", items: [
    "**Virtual keyboard and pointer:** the package permits the signed-in user to create virtual input devices (a udev rule for /dev/uinput). Any program run by that user can use them to type and click, including on the lock screen. RemoteSync uses them so that other devices can unlock this computer. The login screen, shown before a user signs in, does not accept input from other devices.",
    "**Clipboard:** RemoteSync reads and writes the clipboard of every application, not only the application in the foreground.",
    ["**Sharing this keyboard and mouse:**", [
      "On GNOME and KDE, the desktop requests permission each time RemoteSync starts.",
      "On COSMIC and other desktops without that request, RemoteSync places a thin, invisible strip at each screen edge that has a device beyond it. Moving the pointer onto a strip transfers the keyboard and pointer to that device until they return.",
    ]],
    "**Receiving control without virtual devices:** the desktop requests permission once, and records it.",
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
