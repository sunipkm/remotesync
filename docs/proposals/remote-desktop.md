# Remote Desktop

This document is a proposal intended for developers working on RemoteSync.
It builds on the background service ([SERVICE.md](../SERVICE.md)), which allows RemoteSync to run before a user logs in to the computer.

Remote desktop permits a device to view and, if permitted, control another computer's screen, over the connections that carry files and chat.
It is intended for working on a remote computer, not for gaming: at most 1080p at 30 frames per second, within 10 Mbit/s and aiming for 5 Mbit/s.
Windows and Linux are supported as hosts, and macOS, Windows and Linux as viewers.

## Technology

- **A protocol designed for RemoteSync.**
  RemoteSync controls both ends, and its connections are already encrypted, authenticated per device and routed (local, punched, relay).
  A dedicated protocol reuses those connections, without separate pairing, a second encryption layer or additional ports, and keeps the code under the MIT license.
  Existing GameStream-based hosts and clients were considered and rejected: the established implementations are GPL-licensed, and the permissively licensed one is Linux-only and built around isolated game sessions rather than the signed-in desktop.
- **The operating system's capture, codecs and input**, through permissively licensed crates:

  | Function | Windows (host)                                                                          | Linux (host and viewer)                                               | macOS (viewer) |
  | -------- | --------------------------------------------------------------------------------------- | --------------------------------------------------------------------- | -------------- |
  | Capture  | DXGI Desktop Duplication, which includes the lock screen and UAC prompts                | xdg-desktop-portal and PipeWire in a session; KMS at the login screen | —              |
  | Encode   | Media Foundation (vendor hardware encoders; the Microsoft software encoder as fallback) | GStreamer (VA-API, NVIDIA; openh264 as fallback)                      | —              |
  | Decode   | Media Foundation and Direct3D 11                                                        | GStreamer                                                             | VideoToolbox   |
  | Input    | `SendInput`                                                                             | The remote desktop portal in a session; uinput at the login screen    | —              |

  GStreamer is installed on every Linux desktop that runs the app (WebKitGTK uses it), and keeps a stable ABI.
  Nothing is vendored.
  Ubuntu and Debian are supported first.
  Fedora, which removes codecs from its default packages, follows when a user requests it.
- **H.264** first, since hardware encoders support it everywhere.
  AV1 follows where the hardware supports it.

## Protocol

- A RemoteSync service, `remotesync.desktop/1`, over the service mechanism (`core/src/service.rs`), which provides authentication, permissions and every connection path.
- One reliable stream per session, so that it works over TCP fallback and the relay:
  1. The viewer sends what it can decode, and its limits (codecs, resolution, frame rate, bitrate).
  2. The host answers with what is granted (view, input, expiry) or a rejection.
  3. The host then sends encoded frames, each with a timestamp and a keyframe flag, and the cursor's shape and position separately, so that the viewer draws the cursor itself without delay.
     The viewer sends keyboard and mouse input, and requests ("send a keyframe", "end").
- **Latency on a reliable stream.**
  The host encodes at the target bitrate.
  When the send queue exceeds a threshold, it drops frames until the next keyframe and lowers the bitrate, and raises it again while the queue stays short.
  QUIC datagrams for video are a later option on QUIC paths, if this proves insufficient.

## Host

- **In a logged-in session**, the user's node captures through the portal on Linux (approved once at the computer, then remembered with the portal's restore token) or Desktop Duplication on Windows, encodes, and injects input through the portal or `SendInput`.
- **Unattended**, at the lock or login screen with nobody at the computer:
  - **Windows**: the service starts a capture helper as LocalSystem in the active console session.
    It follows the switch to the lock screen, the login screen and UAC prompts, captures with Desktop Duplication, and injects with `SendInput`.
    The console agent ([SERVICE.md](../SERVICE.md#windows)) gains this capture function.
  - **Linux**: a helper with `cap_sys_admin` (for KMS capture) and access to `/dev/uinput`, granted to the helper alone by the package, and started by a system unit when a node requests it.
    KMS captures whatever is on the display, including the login screen.
- **One console, one rule.**
  A viewer may see:
  - The console when it shows the viewer's session, locked or not: the user, from devices of the same account, and whoever the user has granted access.
  - The login screen: accounts the computer's administrator has allowed unattended access.
  - Another user's session: never.

  Separate virtual desktops per remote user would avoid sharing the console.
  They are not planned.

## Viewer

- A native window that draws decoded frames with `wgpu`.
  Copying frames to the GPU for each frame is sufficient at 1080p and 30 frames per second.
  Keyboard and mouse input return over the stream, and the cursor is drawn locally.
- Decoding uses the operating system's decoder (see [Technology](#technology)).
- Sessions start from a device's page: **View** and, where permitted, **Control**.

## Access

The host enforces access.
The viewer never decides it.

| Viewer                                     | Access                                                                    | Input              | With nobody at the host |
| ------------------------------------------ | ------------------------------------------------------------------------- | ------------------ | ----------------------- |
| The user, from devices of the same account | Always                                                                    | Enabled            | Yes                     |
| A collaborator with a standing grant       | Until revoked                                                             | As granted         | Yes                     |
| A collaborator, per session                | When the host's user approves, for a set duration (15 minutes, 1 hour, …) | Chosen at approval | No: nobody can approve  |

- Grants are stored on the host, in the user's node.
  Only the user, from a device of the same account, changes them.
- While anyone is connected, the host shows who is connected and an **End Session** button.
  A timed session ends automatically.
- Unattended access at the login screen is a computer-wide setting, made by an administrator.

## Implementation

1. **Linux host in a session, Linux viewer**: portal capture, GStreamer, devices of the same account, local network.
   This validates the stream, the latency handling and the viewer window.
2. **Windows host in a session**, without the service.
3. **macOS viewer.**
4. **Grants**: collaborators, standing and per session, input enabled or disabled, the connection indicator and *End Session*.
5. **Unattended Windows**: the service's capture helper, the lock screen and UAC prompts.
6. **Unattended Linux**: the KMS and uinput helper, the login screen.
7. **Refinement**: adaptive bitrate tuning, datagrams if needed, multiple monitors, clipboard text.

## Open Questions

- **Viewer window**: whether Tauri provides a window without a webview that `wgpu` can draw in, or the viewer requires a separate window outside Tauri's event loop.
- **Wayland after a reboot**: whether portal restore tokens allow capturing a logged-in session with nobody at the computer, on GNOME and KDE, and how the remote desktop portal approves input in that case.
- **KMS on a computer without a monitor**: whether a virtual display is required, and how the KMS helper and VA-API encoding behave on it.
- **Windows without a hardware encoder** (virtual machines): the cost of the Media Foundation software encoder at 1080p and 30 frames per second.
- **Audio**: not included in the first version.
- **Multiple monitors**: one at a time initially; which one by default.
