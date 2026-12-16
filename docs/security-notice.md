# Privacy & Security notice

The text of the app's Privacy & Security notice: a banner on the chat list
until it's accepted, and a sheet: the general points, then "Platform-specific"
with each system, this computer's first and open, the others folded. Also under
*Settings → About*. The app's copy is `ui/src/lib/notice.ts`: change both,
and raise `NOTICE_VERSION` there so the banner shows again.

Open questions are at the end.

---

## Bubble

Privacy & Security

(The sheet it opens has the same title.)

---

## General

- With *Allow control from my devices* on, other devices associated with your account can move the pointer, click and type on this machine. Devices belonging to a collaborator never gets input control. Remote control only works on devices in the same local network.
- Bidirectional clipboard sharing is implemented, meaning text in clipboard can be read by multiple devices associated with your account.
- Other devices associated with your account can browse and copy only the folders this device shares. Collaborators can only send you files and messages. Messages reach all online devices associated with your account. Files only reach one device that accepts the file transfer request.
- SSH and tunnels stay off until you turn them on.
- Connections are end-to-end encrypted. In most instances, a direct connection exists between the devices, with the relay server only participating in connection orchestration. In the rare case a direct connection is not possible, the relay server only passes messages, and cannot decrypt them.

## macOS

- **Accessibility:** RemoteSync can click and type in any app. Required for
  your other devices to control this Mac.
- **Input Monitoring:** RemoteSync monitors keyboard and mouse input. Required to
  forward them to another computer when the pointer crosses an edge (remote device control).
- macOS allows interaction with the lock screen, but does not allow reading password from the entered password field.

## Windows

- Input Monitoring:** RemoteSync monitors keyboard and mouse input. Required to
  forward them to another computer when the pointer crosses an edge (remote device control).
- With *Keep running when signed out* on, a RemoteSync helper runs as `SYSTEM`
  on this computer's screen. Your other devices can then type into the lock
  screen and into administrator prompts, and approve them.
- A firewall rule lets your devices on this network reach RemoteSync.

## Linux (X11)

- X11 lets any program see and fake keyboard and mouse input, and read the
  clipboard. RemoteSync does not need extra permission for that, and other
  programs do not require extra permission either.
- Input from your other devices reaches the lock screen, so you can type the
  password from there.

## Linux (Wayland)

- **Virtual keyboard and pointer:** the package lets whoever is signed in
  create virtual input devices (similar to Sunshine, a low-latency remote desktop host). Any program you run can use them to type and click, the lock screen included. RemoteSync implements this to allow your other devices to unlock this computer.
- **Clipboard:** RemoteSync reads and writes the clipboard of every app, and is not limited to the application in the foreground.
- **Sharing keyboard and mouse from the client:**
  - On GNOME and KDE, the desktop asks you each time RemoteSync starts.
  - On COSMIC and other desktops without that prompt, RemoteSync keeps a thin, invisible strip at the screen edges that other devices sit beyond. Touching a strip hands it the keyboard and pointer until they come back.
- **Receiving control without the virtual devices:** the desktop asks for permission once, and records it.

---

## Open questions

1. **Windows wording.** "Watches the keyboard and mouse" means a system-wide
   keyboard hook. It's there whenever sharing is set up, not only while the
   pointer is away. A plainer version would be "sees every key you press".
2. **When the bubble returns.** Proposed: only when this text changes, with
   the bubble saying "Updated" then. The alternative is after every update.
