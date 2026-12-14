# Remote desktop plan

Status: plan, nothing built. Follows v0.1.1.

RemoteSync gets remote desktop: see and, if allowed, control another computer's screen, over
the same connections that carry files and chat. It is for working on a remote machine, not
gaming: at most 1080p at 30 fps, within 10 Mbit/s and aiming for 5. Windows and Linux can be
hosts; macOS, Windows and Linux can be viewers.

It needs RemoteSync to run before anyone signs in to the computer (to reach a machine at its
lock or login screen), so it comes in two phases: first RemoteSync becomes a system daemon
with one session per user, then remote desktop is built on it.

## What we use, and what we don't

- **No Sunshine/Moonlight or GameStream protocol.** We own both ends, and RemoteSync's
  connections are already encrypted, authenticated per device and routed (LAN, hole-punched,
  relay). A protocol of our own needs no pairing, no second encryption layer and no extra ports,
  and keeps our code MIT. (Considered: bundling Sunshine and Moonlight, GPL; Moonshine, BSD but
  Linux-only and built around isolated game sessions rather than the existing desktop.)
- **The OS's own capture, codecs and input**, through permissively licensed crates:

  | | Windows (host) | Linux (host and viewer) | macOS (viewer) |
  |---|---|---|---|
  | Capture | DXGI Desktop Duplication (sees the lock screen and UAC prompts) | xdg-desktop-portal + PipeWire in a session; KMS at the login screen | — |
  | Encode | Media Foundation (vendor hardware encoders; Microsoft's software one as fallback) | GStreamer (VA-API, NVIDIA; openh264 as fallback) | — |
  | Decode | Media Foundation / D3D11 | GStreamer | VideoToolbox |
  | Input | `SendInput` | portal RemoteDesktop in a session; `uinput` at the login screen | — |

  GStreamer is already on every Linux desktop that runs the app (WebKitGTK uses it) and keeps a
  stable ABI, unlike FFmpeg; nothing is vendored. Ubuntu and Debian first; Fedora (which strips
  codecs from its default packages) waits for a user.
- **H.264** first: hardware encoders everywhere have it. AV1 later where the hardware has it.

## Phase 1: RemoteSync as a system daemon

Today the node runs inside the app (or a per-user `remotesync daemon`), from when the user
signs in to the computer until they quit. Phase 1 moves it into a system service, started at
boot, with the app and the CLI as front ends.

### Sessions per user

- **One session per OS user** who signs in to RemoteSync: their own GitHub account, device
  identity and keys, collaborators, chats, folders and transfers. Two users of one computer are
  two devices, in their own accounts.
- **A session is the existing per-home node**, run for that user. The system part only starts,
  supervises and enrolls them; the engine doesn't change.
  - **Linux**: a systemd template unit, `remotesync@<user>.service`, runs `remotesync daemon`
    as that user (`User=%i`) from boot. Files it writes are the user's, with their permissions,
    and a fault in one session can't touch another user's files. No root process is needed for
    this part.
  - **Windows**: a service (LocalSystem) runs each user's node with that user's home. Files it
    creates get the user as owner and the user's permissions (LocalSystem may set an owner), so
    they look as if the user made them. While the user is signed in, it may work under their
    token instead.
- **Sessions stay online at boot**: syncing, chat and incoming transfers work before the user
  signs in. Each session's keys and token stay in that user's RemoteSync home (`0700` on Linux;
  on Windows, an ACL for the user and SYSTEM). An administrator can read them, as they can the
  user's files.
- **Who is asking** is known from the OS: on Linux the session's socket is in the user's home,
  as today; on Windows the named pipe's ACL admits only that user's SID. There is no login to
  the daemon itself.

### Front ends

- **The app becomes a client of its user's session.** The engine's operations the app uses
  (today `commands.rs` calling `Node` directly) become one interface in `core`, implemented by
  `Node` in-process and by an IPC client that forwards to the session. UI events (`UiEvent`)
  stream over the same channel. Sign-in already goes through `UiEvent::OpenUrl`, so the session
  can sign in through the app's browser.
- **The in-process mode stays**: no daemon installed (macOS, or a user who declines) means the
  app runs the node itself, as now. The daemon is opt-in, which also keeps the plain install
  free of admin prompts.
- **The CLI** talks to the session the same way instead of opening the home directly.

### Enrolling

- The app offers "Keep RemoteSync running when signed out" (wording to settle). Turning it on
  asks for admin once, installs the service if needed, and enrolls the current user; turning it
  off unenrolls them, and the last one out removes the service.
- Linux packages ship the template unit; enrolling enables `remotesync@<user>`. Windows: the
  installer's hooks (`packaging/windows/hooks.nsh`) remove the service on uninstall.

### Milestones

1. **Engine interface + IPC client**: the app runs against a `remotesync daemon` of the same
   user, started by hand. Proves the split with no system parts.
2. **Linux service**: template unit, enrollment from the app, `.deb`/`.rpm` packaging.
3. **Windows service**: per-user nodes in a LocalSystem service, file ownership, pipe ACLs,
   enrollment with one admin prompt.
4. **CLI through the session.**

## Phase 2: remote desktop

### On the wire

- **A RemoteSync service**, `remotesync.desktop/1`, over the existing service mechanism
  (`core/src/service.rs`): authentication, roles and every path come with it.
- **One stream per session**, reliable, so it works over TCP fallback and the relay too:
  1. The viewer sends what it can decode and its limits (codecs, resolution, frame rate,
     bitrate).
  2. The host answers with what's granted (view, input, until when) or a refusal.
  3. Then frames (host to viewer): encoded video with a timestamp and a keyframe flag; the
     cursor's shape and position separately, so the viewer draws the cursor itself and it
     feels immediate. Input and requests (viewer to host): keyboard, mouse, "send a keyframe",
     "end".
- **Keeping latency down on a reliable stream**: the host encodes at the target bitrate; when
  what's queued to send passes a threshold, it drops frames until the next keyframe and lowers
  the bitrate, raising it again as the queue stays short. QUIC datagrams for video are a later
  option on QUIC paths if this isn't good enough.

### Host

- **In a user's session** (signed in): the user's node captures through the portal (Linux;
  approved once at the machine, then remembered with the portal's restore token) or Desktop
  Duplication (Windows), encodes, and injects input through the portal or `SendInput`.
- **Unattended** (lock or login screen, nobody at the machine):
  - **Windows**: the service starts a capture helper as LocalSystem in the active console
    session; it follows the switch to the lock screen, sign-in screen and UAC prompts, captures
    with Desktop Duplication and injects with `SendInput`.
  - **Linux**: a small helper with `cap_sys_admin` (for KMS capture) and access to
    `/dev/uinput`, granted to the helper alone by the package, started by a system unit when a
    session asks for it. KMS sees whatever is on the display, login screen included.
- **One console, so one rule**: a viewer may see
  - the console when it shows **their own session** (locked or not): them, from their own
    devices, and whoever they've granted;
  - the **login screen**: accounts the machine's administrator allowed unattended access;
  - **someone else's session**: never.

  Separate virtual desktops per remote user would avoid sharing the console; later, if ever.

### Viewer

- **A native window**, drawing decoded frames with `wgpu`; frames copied to the GPU each time
  are fine at 1080p/30. Keyboard and mouse go back over the stream; the cursor is drawn locally.
- Decoding with the OS's decoder (table above).
- Started from a device's page: **View** and, where allowed, **Control** (buttons, as everywhere
  in the app).

### Who may connect

Enforced by the host, never by the viewer:

| Who | Access | Input | With nobody at the host |
|---|---|---|---|
| The user, from their own devices | always | on | yes |
| A collaborator with a standing grant | until revoked | per grant | yes |
| A collaborator, per session | when the host's user approves, for a set time (15 min, 1 h, …) | chosen at approval | no (nobody to approve) |

- Grants live on the host, in that user's session; only the user, from one of their own
  devices, changes them.
- While anyone is connected, the host shows who and an **End session** button; a timed session
  ends by itself.
- Unattended access at the login screen is a machine setting, made by an administrator.

### Milestones

1. **Linux host in a session, Linux viewer**: portal capture, GStreamer, own devices, LAN.
   Proves the stream, the latency handling and the viewer window.
2. **Windows host in a session** (no service yet).
3. **macOS viewer.**
4. **Grants**: collaborators, standing and per session, input on/off, indicator and End.
5. **Unattended Windows**: the service's capture helper, lock screen and UAC.
6. **Unattended Linux**: the KMS and `uinput` helper, login screen.
7. **Polish**: adaptive bitrate tuning, datagrams if needed, more monitors, clipboard text.

## Open questions

- **Viewer window**: whether Tauri gives a window without a webview that `wgpu` can draw in,
  or the viewer needs its own window outside Tauri's event loop.
- **Wayland after a reboot**: whether portal restore tokens let a signed-in session be captured
  with no one at the machine, on GNOME and KDE; and the RemoteDesktop portal's approval for
  input.
- **KMS on a machine with no monitor**: whether a virtual display is needed, and how the KMS
  helper and VA-API encoding behave on it.
- **Windows without a GPU encoder** (VMs): the software Media Foundation encoder's cost at
  1080p/30.
- **Audio**: not in the first version.
- **Multiple monitors**: one at a time to start; which one by default.
