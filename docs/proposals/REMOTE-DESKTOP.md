# Remote desktop plan

Status: plan, nothing built. Phase 1 also brings keyboard and mouse sharing with Windows
administrator windows, and a TUI for headless devices.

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
boot, with the app, the CLI and (later) a TUI as front ends. It also lets Windows use the
keyboard and mouse with administrator windows, which a program running as the user can't.

### Layers

| Layer | Runs as | Does | Holds keys | Faces the network |
|---|---|---|---|---|
| **Supervisor** (the service) | root / LocalSystem, one per machine | starts, restarts and enrolls each user's node; on Windows, starts the console agent | no | no |
| **Console agent** (Windows) | LocalSystem, in the active console session | input for the user's node (later also capture, for remote desktop) | no | no: talks only to the supervisor |
| **Node** (the engine as it is) | the user, one per OS user | identity, account, networking, files, chat, tunnels, keyboard and mouse sharing, policy | that user's | yes |
| **Clients**: app, CLI, TUI | the user | the UI, over the node's local socket | no | no |

Networking stays in each user's node. A device's network identity *is* the user's device key:
it's the TLS certificate peers check and the iroh endpoint ID. A machine-wide network process
would have to hold every user's keys (the process facing the internet, holding everyone's
keys) or route encrypted connections to users by key before decrypting them (iroh has one key
per endpoint: in effect a local relay). The process that faces the internet runs with one
user's rights and holds only that user's keys; the privileged parts never touch the network or
anyone's keys.

### Sessions per user

- **One session per OS user** who signs in to RemoteSync: their own GitHub account, device
  identity and keys, collaborators, chats, folders and transfers. Two users of one computer are
  two devices, in their own accounts. Each listens on a port of its own and announces it.
- **A session is the existing per-home node**, run for that user. The supervisor only starts,
  supervises and enrolls them; the engine doesn't change.
  - **Linux**: a systemd template unit, `remotesync@<user>.service`, runs `remotesync daemon`
    as that user (`User=%i`) from boot. Files it writes are the user's, with their permissions,
    and a fault in one session can't touch another user's files. No root process is needed for
    this part.
  - **Windows**: the service (LocalSystem) runs each user's node as that user (a primary token
    for the user, from their stored logon or, while they're signed in, their session's), with
    their home. Files are the user's as if they made them.
  - **macOS**: no system service. A per-user launchd agent in the app bundle (registered with
    `SMAppService`, "Keep running in the background") runs the node from login, the app open
    or not; or the app runs it. macOS's permissions (Accessibility, Input Monitoring) are
    granted per user anyway.
- **Sessions stay online at boot** (Linux, Windows): syncing, chat and incoming transfers work
  before the user signs in. Each session's keys and token stay in that user's RemoteSync home
  (`0700` on Linux; on Windows, an ACL for the user and SYSTEM). An administrator can read them,
  as they can the user's files.

### The console agent (Windows)

A service runs in session 0 and can't reach anyone's desktop, so the supervisor starts a small
agent in the active console session, as LocalSystem (Deskflow does the same). From there it can
read and inject input in administrator windows, and on the secure desktop (UAC prompts, lock
screen), which `SendInput` from the user's own process can't.

- It does input for **the user whose session is on the console**, for that user's node, and
  only while that node has *Allow control from my devices* on (receiving), or is sharing its own
  keyboard and mouse. It follows the console as users switch, sign out and lock.
- It **listens to nothing**: no network, no socket a user's process can open. The supervisor
  starts it with a pipe to itself (only SYSTEM can open it), and relays between it and the
  console user's node.
- The lock screen and UAC prompts: input there only while that user's own session is on the
  console and they've allowed control. Input at the **login screen** (nobody signed in) waits
  for remote desktop's unattended access, an administrator's setting (Phase 2).
- In Phase 2 the same agent gains capture (Desktop Duplication): it's the "capture helper" in
  *Host* below.

Without the service (in-process mode), Windows keeps today's limit: no input with
administrator windows.

### Front ends

- **The app becomes a client of its user's session.** The engine's operations the app uses
  (today `commands.rs` calling `Node` directly) become one interface in `core`, implemented by
  `Node` in-process and by an IPC client that forwards to the session. UI events (`UiEvent`)
  stream over the same channel. Sign-in already goes through `UiEvent::OpenUrl`, so the session
  can sign in through the app's browser.
- **The in-process mode stays**: no daemon installed (macOS, or a user who declines) means the
  app runs the node itself, as now. The daemon is opt-in, which also keeps the plain install
  free of admin prompts.
- **The CLI** talks to the session the same way instead of opening the home directly (it
  already does for `tunnel` and `forward`).
- **A TUI** (`remotesync tui`) for headless devices: another client of the same interface, for
  what the app shows (devices, transfers, prompts, chat, settings). Later.

### Security

- **The local socket is full control of that user's RemoteSync**: sending files, accepting
  offers, tunnels, settings. It admits only that user, and its clients check they reached that
  user's RemoteSync:
  - Unix: a socket in their `0700` home (other users can't reach it, nor put another in its
    place); the server also checks each connection's user (peer credentials).
  - Windows: a named pipe whose ACL admits their SID and SYSTEM, owned by their SID. Its name
    is predictable, so another user could put up a pipe of that name first: clients check the
    owner and won't talk to (or run beside) one that isn't theirs.
- **Trust boundary: the user.** Any program running as the user can use the socket, as it can
  read the user's keys from their RemoteSync folder: the socket doesn't widen what it can do
  (the usual model for a per-user agent, like ssh-agent). Root, administrators and SYSTEM can do
  anything anyway.
- **Nothing runs privileged that doesn't need to.** Files, tunnels, ssh entries and the
  account are the user's node's, with the user's rights, as now. A tunnel reaches the device's
  localhost services as today; the service doesn't widen that. The supervisor holds no keys and
  doesn't parse anything from the network.
- **The console agent is the most sensitive part**: it can type into administrator windows and
  UAC prompts, which Windows keeps a user's own programs away from. So it must not become a way
  for a program of the user's to approve its own elevation:
  - the service gives an agent only to the user's node that runs from startup: a process in
    session 0 (started by the service's task, not from a desktop) whose image is the service's
    copy of the program in `Program Files`, which only administrators can change; and only
    while that user is on the console;
  - the users' tasks run that copy too (not the one in their AppData, which they can change);
  - the agent listens to nothing; nodes check the console pipe's server is the service.
  What remains: a program running as the user could still tamper with that user's running
  node process (Windows lets a user's processes open each other) or use the user's device key
  from their folder. Closing that needs the service to start nodes as protected processes it
  owns (`LsaLogonUser`, a process security descriptor the user can't change), later.
- **Compromise of one user's node** gives that user's RemoteSync (as today), not another
  user's: it can't ask the agent for input outside its own console session.

### Enrolling

- The app offers "Keep RemoteSync running when signed out" (wording to settle). Turning it on
  asks for admin once, installs the service if needed, and enrolls the current user; turning it
  off unenrolls them, and the last one out removes the service.
- Linux packages ship the template unit; enrolling enables `remotesync@<user>`. Windows: the
  installer's hooks (`packaging/windows/hooks.nsh`) remove the service on uninstall.

On Linux the service's session has no desktop until the user signs in: the app, attaching as
they do, hands over its session's display variables (`DISPLAY`, `XAUTHORITY`, the Wayland
display, the session bus), and the node starts itself again with them (`exec`, so a fresh
environment rather than a running process's changed). That's what keyboard and mouse sharing
and the clipboard use. Switching on: the app enables the unit and restarts; the service waits
for the app to let go of the socket, and the app waits for the service. Switching off (or the
daemon stopping for good): the app runs RemoteSync itself again.

On Windows (core's `winservice.rs`; the desktop crate's `console/`):

- **Each user's node** runs from startup as a scheduled task, `\RemoteSync\<user>`, with an
  S4U logon: as the user, with no password stored (and no network credentials, which it doesn't
  need), restarted if it fails. It runs in session 0, with no desktop.
- **The service** (`RemoteSync`, LocalSystem) runs a copy of the program in
  `Program Files\RemoteSync`, made when enrolling, so SYSTEM never runs a file the user could
  replace. It listens on `\\.\pipe\remotesync-console` (signed-in users may connect; only
  SYSTEM may create it) and, for a node whose user is the console's, starts the agent in the
  console session (SYSTEM's token, moved to that session) and relays. Anyone else's node is
  turned away. The console changing hands ends the agent; the node connects again.
- **The agent** serves the input layer's `Desktop` over its stdin and stdout (the desktop crate's `console/`):
  the node's keyboard and mouse sharing uses it like the local one. Injecting follows the input
  desktop, onto UAC prompts and the lock screen. Taking this computer's keyboard and mouse
  (sharing it) works on the normal desktop, administrator windows included, not on the secure
  desktop.
- The service's copy records its build. The first time the app runs a new build (just
  updated), if the service's copy is older, it asks for an administrator and brings it up to
  date (enrolling again). Declined, Settings offers *Update*; meanwhile the older service keeps
  working unless the console protocol changed (the node and the agent check its version).
- Uninstalling the app takes the user out (it asks for an administrator); the last user out
  removes the service.

### Installing on headless devices

The desktop app keeps its `.deb` and `.rpm` (`install.sh` installs them with apt, dnf or
zypper): it links against the system's WebKitGTK, GTK, tray library and GStreamer, which the
packages declare for each distro, and the package manager tracks its files and menu entries.

A device with no desktop needs none of that, so `install.sh --cli` installs without a package:

- the standalone `remotesync` CLI binary (no GUI libraries; the one CI already builds), to
  `/usr/local/bin`, checked against its published SHA-256 as the packages are;
- the systemd template unit, `remotesync@.service`, to `/etc/systemd/system`, enabled for the
  user who ran it (`remotesync@<user>`), so the node runs from boot;
- the TUI, once it exists, as part of the same binary (`remotesync tui`).

It works on any systemd distro, apt/dnf/zypper or not (Arch, Alpine with OpenRC later if asked),
and on ARM once the CLI is built for it. Signing in afterwards: `remotesync login --key …` with
an enrollment key, as headless devices do now. `install.sh --cli --uninstall` disables the unit
and removes both files; the user's RemoteSync home stays unless they delete it. Updating: run it
again (or `remotesync update`, later).

### Milestones

1. **Engine interface + IPC client** (done): the app runs against a `remotesync daemon` of the
   same user, started by hand. Proves the split with no system parts and no new privileges.
   The engine's commands are `remotesync_core::api::call` (name and JSON arguments), its state
   `api::dto::snapshot`, its events `api::events`; over the control socket they are the
   `engine` and `subscribe` requests. An app that finds a daemon runs as its window: its own
   node isn't started, and it holds a socket of its own (`<home>/app`) for second launches.
2. **Windows service and console agent** (built; to be tried on Windows): per-user nodes in a LocalSystem service, pipe ACLs,
   enrollment with one admin prompt; keyboard and mouse sharing with administrator windows and
   UAC prompts.
3. **Linux service** (done): template unit, enrollment from the app, `.deb`/`.rpm` packaging, and
   `install.sh --cli` for headless devices (no package).
4. **CLI through the session** (done) for the rest of its commands: the running app or daemon
   runs the command (`cli` on the control socket), its output streamed back; relative paths
   are the CLI's, and the CLI going away cancels. With nothing running, it runs on its own.
5. **TUI** (first version done: Devices, Transfers, Offers, Chats; `core/src/tui.rs`, the
   `tui` feature). Settings and the account to follow.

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
