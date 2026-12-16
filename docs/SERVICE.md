# Background Service

This document is intended for developers working on how RemoteSync runs in the background.
It describes the process layers, the per-user nodes on each platform, the interface between the engine and its front ends, and the security boundaries.
User-facing settings are described in [GUIDE.md](GUIDE.md#background-operation).

## Layers

| Layer                               | Runs as                                    | Function                                                                            | Keys Accessed             | Network Access                            |
| ----------------------------------- | ------------------------------------------ | ----------------------------------------------------------------------------------- | ------------------------- | ----------------------------------------- |
| **Supervisor** (the service)        | root or LocalSystem, one per machine       | Starts, restarts and enrolls each user's node; on Windows, starts the console agent | None                      | No                                        |
| **Console agent** (Windows)         | LocalSystem, in the active console session | Input for the console user's node                                                   | None                      | No; communicates only with the supervisor |
| **Node** (the engine)               | The user, without elevation                | Identity, account, networking, files, chat, tunnels, input sharing, policy          | Device key, session token | Yes                                       |
| **Clients**: app, command line, TUI | The user, without elevation                | The user interface, over the node's local socket                                    | None                      | No                                        |

Only the node accesses the network.
The network identity of a device is the device key in the user's RemoteSync home: it is both the TLS certificate peers verify and the iroh endpoint ID.
A machine-wide network process would have to hold every user's keys, or route encrypted connections to users by key before decrypting them.
Instead, the process that accesses the network runs with the privileges of a single user and holds only that user's keys.
The privileged components never access the network or hold any keys.

## Nodes per User

- Each OS user who signs in to RemoteSync runs a separate node, with a separate GitHub account, device identity and keys, collaborators, chats, folders and transfers.
  One computer with two users is treated as two independent devices in RemoteSync.
  Each node listens on a separate port and announces it.
- Each node is the RemoteSync engine, run as `remotesync daemon` for that user from the user's RemoteSync home.
  The app runs the same engine itself when no node is running.
  The supervisor only starts, restarts and enrolls nodes.
- On Linux and Windows, nodes start at boot, so synchronization, chat and incoming transfers work before the user signs in.
- Each node's keys and session token stay in that user's RemoteSync home: mode `0700` on Linux; on Windows, an ACL for the user and SYSTEM.
  An administrator can read them, as with any of the user's files.

| Platform | Daemon Manager and Privilege Level                                                                                                                                                                                         |
| -------- | -------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| Linux    | The systemd template unit `remotesync@<user>.service` runs `remotesync daemon` as the user (`User=%i`) on boot; no root process is involved                                                                                |
| Windows  | A scheduled task, `\RemoteSync\<user>`, runs `remotesync daemon --service` at startup as the user, with an S4U logon (without a stored password or network credentials), in session 0; the service restarts it if it exits |
| macOS    | A launchd agent in the app bundle (`com.sunipkm.remotesync.agent`, registered with `SMAppService`) runs the node as the user on login; the node continues after the app quits, and launchd restarts it if it exits         |

### Linux

- The package ships the template unit (`packaging/linux/remotesync@.service`); enrolling enables `remotesync@<user>`.
- A node started at boot has no desktop session.
  The app, attaching as the user signs in, hands over its session's variables (`DISPLAY`, `XAUTHORITY`, the Wayland display, the session bus), and the node restarts itself with them (`exec`), for input sharing and the clipboard (`core/src/desktop.rs`).
- Enabling: the app enables the unit and restarts; the service waits for the app to release the socket, and the app waits for the service.
  Disabling, or the service stopping permanently: the app runs the node itself again.

### Windows

`core/src/winservice.rs` and `desktop/src/console/`.

- **The service** (`RemoteSync`, LocalSystem) runs a copy of the program in `Program Files\RemoteSync`, installed at each enrollment, so that SYSTEM never runs a file the user could replace.
- It listens on `\\.\pipe\remotesync-console` (signed-in users may connect; only SYSTEM may create it).
  For a node whose user is on the console, it starts the console agent in the console session (SYSTEM's token, moved to that session) and relays between them; other nodes are refused.
  When the console changes hands, the agent ends, and the node reconnects.
- **The console agent** serves the input layer's `Desktop` interface over its standard input and output, so the node's input sharing uses it like a local desktop.
  Injected input follows the input desktop onto UAC prompts and the lock screen.
  Capturing local input works on the normal desktop, including administrator windows, but not on the secure desktop.
- **Updates.** The service's copy records its build.
  The first time the app runs a newer build, it requests administrator approval and updates the copy (enrolling again); if declined, *Settings* offers *Update*.
  An older service continues to work unless the console protocol changed; the node and the agent verify its version.
- Uninstalling the app unenrolls the user, with administrator approval; the last user to leave removes the service (`packaging/windows/hooks.nsh`).
- Without the service, input cannot reach administrator windows.

## Front Ends

- **The app is a client of its user's node.**
  The engine's operations are `remotesync_core::api::call` (a name and JSON arguments), its state is `api::dto::snapshot`, and its events are `api::events`.
  Over the control socket they are the `engine` and `subscribe` requests.
- **In-process mode.**
  When no node is running, because the service is not enabled or the user declined it, the app runs the node itself.
  The service is optional, so a plain installation requires no administrator approval.
- **The command line** sends each command to the running app or daemon (the `cli` request), which runs it and streams the output back.
  Relative paths are resolved against the command's working directory, and closing the command cancels the operation.
  With nothing running, the command runs standalone.
- **The TUI** (`remotesync tui`, `core/src/tui.rs`, the `tui` feature) is another client of the same interface: devices, transfers, offers and chats.

## Security

- **The local socket exposes full control of that user's RemoteSync**: sending files, accepting offers, tunnels, settings.
  It admits only that user, and its clients verify that they reached that user's node:
  - Unix: a socket (`ipc.sock`) in the user's `0700` RemoteSync home, which other users cannot reach or replace; the node also checks each connection's user (peer credentials).
  - Windows: a named pipe whose ACL admits the user's SID and SYSTEM, owned by the user's SID.
    The pipe name is predictable, so another user could create a pipe with that name first; clients therefore verify the owner, and refuse to use or run alongside a pipe they do not own.
- **The trust boundary is the user.**
  Any program running as the user can use the socket, as it can read the user's keys from the RemoteSync home; the socket does not extend what such a program can do.
  Root, administrators and SYSTEM have full access regardless.
- **Nothing runs privileged unless required.**
  Files, tunnels, SSH entries and the account belong to the user's node, with the user's rights.
  The supervisor holds no keys and parses nothing from the network.
- **The console agent is the most sensitive component**: it can type into administrator windows and UAC prompts, which Windows keeps from a user's programs.
  It must not allow a program run by the user to approve an elevation that program requested:
  - the service provides an agent only to the user's node that runs from startup (a process in session 0, started by the service's task, whose image is the service's copy in `Program Files`, which only administrators can change), and only while that user is on the console;
  - the users' tasks run that copy, not the copy in their AppData, which they can change;
  - the agent listens on nothing, and nodes verify that the console pipe's server is the service.
- **Remaining exposure.**
  A program running as the user can still tamper with that user's running node, since Windows lets a user's processes open each other, or use the device key from the user's RemoteSync home.
  Closing this requires the service to start nodes as protected processes it owns (`LsaLogonUser`, with a process security descriptor the user cannot change), which is not implemented.
- **A compromised node** exposes that user's RemoteSync, not another user's: it cannot request input outside its user's console session.

## Installation on Headless Linux Devices

The desktop app's `.deb` and `.rpm` packages depend on WebKitGTK, GTK, a tray library and GStreamer.
A device without a desktop does not require these packages, and has two options:

- **The `remotesync-cli` package** (`.deb`, for Debian 12 and later and Ubuntu 22.04 and later), which installs the program as `remotesync`, `rss`, the template unit, manual pages and completions.
  RPM-based distributions must use `install.sh --cli`.
- **`install.sh --cli`** (`curl -fsSL https://<server>/install | sh -s -- --cli`), which installs without a package on any systemd distribution:
  - the `remotesync-cli` binary to `/usr/local/bin/remotesync`, verified against its published SHA-256;
  - the template unit to `/etc/systemd/system`, enabled for the user who ran it.

  `install.sh --cli --uninstall` disables the unit and removes the files; the user's RemoteSync home is kept.
  Running it again updates the installation.

Both sign in afterwards with an enrollment key: `remotesync login <server> --key rsk_…`.
