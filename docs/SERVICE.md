# Background Service

This document is intended for developers working on how RemoteSync runs in the background.
It describes the process layers, the per-user nodes on each platform, the interface between the engine and its front ends, and the security boundaries.
User-facing settings are described in [GUIDE.md](GUIDE.md#background-operation).

## Layers

| Layer                               | Runs as                                                           | Function                                                                                          | Keys Accessed                                 | Network Access                            |
| ----------------------------------- | ----------------------------------------------------------------- | ------------------------------------------------------------------------------------------------- | --------------------------------------------- | ----------------------------------------- |
| **Supervisor** (the service)        | root or LocalSystem, one per machine                              | Starts, restarts and enrolls each user's node; on Windows, starts the console agent               | Windows: enrolled users' device keys, at rest | No                                        |
| **Login-screen helper** (Linux)     | root, one per machine; disabled until an administrator enables it | Input at the login screen for that administrator's node, or a host device's console               | None                                          | No; communicates only with that node      |
| **Console agent** (Windows)         | LocalSystem, in the active console session                        | Input and screen for the console user's node, or at the login screen for one administrator's node | None                                          | No; communicates only with the supervisor |
| **Node** (the engine)               | The user, without elevation                                       | Identity, account, networking, files, chat, tunnels, input sharing, policy                        | Device key, session token                     | Yes                                       |
| **Clients**: app, command line, TUI | The user, without elevation                                       | The user interface, over the node's local socket                                                  | None                                          | No                                        |

Only the node accesses the network.
The network identity of a device is the device key in the user's RemoteSync home: it is both the TLS certificate peers verify and the iroh endpoint ID.
A machine-wide network process would have to hold every user's keys, or route encrypted connections to users by key before decrypting them.
Instead, the process that accesses the network runs with the privileges of a single user and holds only that user's keys.
The privileged components never access the network.
On Windows, the service holds the device keys of enrolled users at rest, and hands each key only to the node it starts for that user ([Windows](#windows)).

## Nodes per User

- Each OS user who signs in to RemoteSync runs a separate node, with a separate GitHub account, device identity and keys, collaborators, chats, folders and transfers.
  One computer with two users is treated as two independent devices in RemoteSync.
  Each node listens on a separate port and announces it.
- Each node is the RemoteSync engine, run as `remotesync daemon` for that user from the user's RemoteSync home.
  The app runs the same engine itself when no node is running.
  The supervisor only starts, restarts and enrolls nodes.
- On Linux and Windows, nodes start at boot, so synchronization, chat and incoming transfers work before the user logs in.
- Each node's keys and session token stay in that user's RemoteSync home.
  Access to the home is restricted by mode `0700` on Linux, and by an ACL for the user and SYSTEM on Windows.
  An administrator is able to read them, as with any of the user's files.
  On Windows with the service, the device key is held by the service instead, and the home keeps the certificate and a marker in its place.

| Platform | Daemon Manager and Privilege Level                                                                                                                                                                                                   |
| -------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------ |
| Linux    | The systemd template unit `remotesync@<user>.service` runs `remotesync daemon` as the user (`User=%i`) on boot; no root process is involved                                                                                          |
| Windows  | The service logs the user on without a password (S4U, `LsaLogonUser`) and starts `remotesync daemon --service --identity-stdin` as the user in session 0, protected from the user's other programs; it restarts the node if it exits |
| macOS    | A launchd agent in the app bundle (`com.sunipkm.remotesync.agent`, registered with `SMAppService`) runs the node as the user on login; the node continues after the app quits, and launchd restarts it if it exits                   |

### Linux

- The package ships the template unit (`packaging/linux/remotesync@.service`).
  Enrolling enables `remotesync@<user>`.
- A node started at boot has no desktop session.
  The app, attaching as the user logs in, hands over its session's variables (`DISPLAY`, `XAUTHORITY`, the Wayland display, the session bus), and the node restarts itself with them (`exec`), for input sharing and the clipboard (`core/src/desktop.rs`).
- Enabling: the app enables the unit and restarts.
  The service waits for the app to release the socket, and the app waits for the service.
  Disabling, or the service stopping permanently: the app runs the node itself again.

### Login Screen (Linux)

`core/src/loginscreen.rs`, `desktop/src/console/login.rs` and `input/src/login.rs`.

- **The setting** (*Type at the login screen*, or `remotesync login-screen on|off|status`) permits one node to control the login screen with input from the account's other devices, before anyone logs in, and to show it through remote desktop.
  It is offered to an administrator (a member of `sudo`, `wheel` or `admin`) whose node runs from boot, and is enabled and disabled through `pkexec`.
  The administrator who enables it owns it (`/etc/remotesync/login-screen.toml`).
  Only the owner disables it in RemoteSync, and other administrators see who owns it.
  It ends when the owner's account is deleted or their node no longer runs from boot.
- **The helper** (`remotesync login-screen helper`, the system unit `remotesync-login-screen.service`, root) listens on `/run/remotesync/login-screen.sock` and serves the console agent's protocol, so the owner's node uses it as a desktop.
  It creates a virtual keyboard and an absolute pointer (uinput) over the display that DRM shows (the one at the top left, with several).
  It serves each connection on a thread of its own, so keyboard and mouse sharing and a remote desktop session run at the same time.
- **Remote desktop at the login screen.**
  A connection that requests the screen becomes a session in a process of its own (`remotesync login-screen screen`).
  On an X11 login screen, the process captures the login screen's X display, encodes it and takes input through XTest, as for a user's session.
  It receives the display and its access file (GDM's `Xauthority`, in its user's runtime directory), and nothing else of the helper's environment.
  The display number is read from the access file, or, when GDM leaves it out, from the listening socket of the X server started with that file.
  On a Wayland login screen, the process captures through KMS (below), and takes input through the helper's virtual devices.
  The session wakes a display that power management turned off.
  When someone logs in, it ends without a message, and the owner's node, until it has started again for their session, answers no new session: the viewer connects again, and continues with that session.
- **Sound of the session on the display** (`desktop/src/remote/host/sound_user.rs`).
  The login screen has no sound.
  While a user's session is on the display (any user's on a host device, otherwise the owner's own Wayland session), the session's process starts another process as that user (`remotesync login-screen sound`), because the user's sound server rejects other users.
  That process captures the default output, mutes the speakers and passes the sound on.
  A virtual output, such as PipeWire's placeholder on a computer without an output, is not muted: muting it would also silence the captured sound.
  When the default output changes during a session, the new output is muted and the previous one is restored.
  An output that is unplugged while muted is restored when it is connected again during a session, or by the next session.
  The process ends when its line to the session's process closes, and restores the speakers, also when the helper is stopped or the session's process fails.
  With several sessions, the last one restores the speakers.
  Its files are in `/run/remotesync/sound-<user ID>`.
  The sound starts when a user logs in and stops when they log out.
  A failed start is repeated up to five times, and the reason is in the helper's log.
- **Clipboard of the session on the display** (`desktop/src/remote/host/clipboard.rs`).
  Another process of that user (`remotesync login-screen clipboard`) reads and writes the clipboard, in the same circumstances and only for a session that controls the computer.
  It takes the variables of the user's desktop (`DISPLAY`, `WAYLAND_DISPLAY`, `XAUTHORITY`) from the user's service manager.
  On GNOME under Wayland, it uses the clipboard through Xwayland, which requires no permission.
- **A display for a sleeping monitor** (`input/src/standin.rs`).
  Many monitors leave their port as they sleep: DRM shows no monitor, the desktop draws nothing, and a key press wakes nothing.
  Before a session starts, the node asks the helper for a display.
  Where none is lit and a key press lights none, the helper puts a stand-in on a free output, HDMI outputs first: it sets the output's status in sysfs to `on`, with the description (EDID) of a 1920×1080 monitor in debugfs.
  It then has the X server look at its outputs, because the kernel announces the change only seconds later, and taps a key, because a blanked desktop lights no display.
  The owner's node, in the owner's own X11 session, may also ask for a display, and for nothing else.
  The stand-in stays after the session, so that logging in does not remove it.
  A monitor that wakes on the same output replaces it where the graphics driver keeps the stand-in without the forced status, as AMD's does; a monitor on another output has the helper remove it.
  A kernel in lockdown, as with Secure Boot on some distributions, does not permit the description, and then no stand-in is made.
- **The owner's Wayland session.**
  X11 cannot capture a Wayland desktop, so the owner's node, running in a Wayland session, also requests its screen from the helper.
  The helper shows it, through KMS and with input through its virtual devices, while that session is the active one on `seat0`.
- **KMS capture** (`desktop/src/remote/capture_kms/`).
  The process reads the monitor's scanout framebuffer from DRM, which requires root, and exports its planes as DMA-BUFs.
  It imports them through EGL (Mesa's surfaceless platform) with their layout (format modifier), including the compressed layouts of AMD (DCC) and Intel (CCS), which GStreamer's own import does not handle.
  It draws the picture, scaled to the session's size, with the cursor plane over it, straight into the VA-API encoder's own NV12 frames, so nothing passes through the CPU.
  Without a VA-API encoder that holds a bitrate, it draws an RGB picture, reads it back, and encodes it with x264.
  Intel's low-power encoder holds a bitrate only with its HuC firmware loaded (the kernel option `i915.enable_guc=2`).
  A sleeping display is woken by a Shift key tap through the virtual keyboard.
- **The unit's sandbox.**
  Unix sockets only, no network.
  A read-only file system except `/etc/remotesync` and the runtime directory, homes hidden, the users' runtime directories readable, a private `/tmp` with the X servers' sockets (`/tmp/.X11-unix`), and access to `/dev/uinput`, to DRM, read and write for KMS capture, EGL and the GPU's encoder, and to NVIDIA's devices for its encoder (NVENC, through CUDA).
  `PrivateNetwork` is not set, because the X server's abstract Unix socket belongs to the network namespace.
- **The helper serves a connection only** when the peer's user ID is the owner's, the peer process belongs to the owner's `remotesync@<owner>.service` (its cgroup, which only root and systemd assign), and logind's active session on `seat0` is the greeter's or the owner's own Wayland session.
  Another user's session is never shown.
- **Logging in**: the helper releases every key and button, removes its virtual devices and ends the connection.
  The owner's node takes the user's session over when the app hands it over, as after any boot.
- The node uses the helper while the login screen is active, or before its user's session exists (`console::at_login_screen`), and only as a daemon: the helper serves no other process.
- Removing the package disables the setting.

### Host Devices (Linux)

`host/`, `packaging/host/`, `core/src/loginscreen.rs` and `desktop/src/console/login.rs`.

A host device is a managed device that other devices view and control through remote desktop, with no app on it.
It shows the physical console: the login screen, or whichever session is on the display.

- **The package** (`remotesync-host`, `scripts/build-host.sh`) installs the program as `remotesync`, built from the `host` crate: the command line, and the desktop crate without its `viewer` feature, which has the viewer, calls, and the GTK they use.
  It installs no keyboard and mouse sharing.
  It conflicts with the app's package and with `remotesync-cli`.
- **The node** runs as the system user `remotesync`, which the package creates, from the unit `remotesync-host.service`, with the RemoteSync home `/var/lib/remotesync-host` (mode `0700`).
  It states `host` to the account server each time it connects.
- **Enrolling**: `sudo remotesync host login <server> --key rsk_…`.
  `remotesync host <command>`, run as root, runs any command as the system user and with that home.
- **The helper** serves the host node: the package writes `/etc/remotesync/login-screen.toml` with that user as the owner and `host = true`, and enables both units.
  The helper accepts the node by its user ID and by its unit's cgroup (`remotesync-host.service`), and serves it while logind reports any session on `seat0` as active, the greeter's or a user's.
  The rule that another user's session is never shown does not apply to a host device: an administrator installed the package for that purpose.
- **Capture**: the host node always hosts a session through the helper, which captures through KMS, the login screen included, so that a session continues when the session on the display changes.
- **Access**: devices of the sponsor's account control the screen; other callers receive what the device's Remote Desktop capability gives them ([CAPABILITIES.md](CAPABILITIES.md)).
  A viewer with *View* has its request for control removed before the session starts.
- **Notifications**: the helper's session process notifies the session on the display when a session starts, with the viewer's name and whether it controls or views the screen, and when it ends.
  It sends the notification from a process of that session's user, with that user's session bus, because a session bus admits only its own user.
  The login screen shows no notification.
- **Locking**: when the last session that controlled the screen ends, the host node asks the helper to lock the session on the display, which it does through logind, as the app does with *Lock on Disconnect*: at once when the viewer closes its window, and 30 seconds after a lost connection unless a viewer controls the screen again.
- **Received files** (`core/src/received.rs`, `host/src/downloads.rs`) go to the folder that the unit's environment names, `/srv/remotesync` unless `sudo remotesync host downloads` sets another.
  The command writes the unit's drop-in `remotesync-host.service.d/downloads.conf`, which names the folder, the owner and the mount point of the folder's drive, and permits the node to write to that folder.
  The node reaches the folder through the folder's group, or through an access control entry where the group does not suffice or amounts to an administrator, such as `docker`.
  Of `/home`, the node sees the chosen folder only.
- **Handing over**: after a complete transfer, the node gives the files to the owner, for which the drop-in grants it `CAP_CHOWN`.
  It opens each entry from its folder without following links, and changes only what it owns.
  Without an owner, it makes the files readable by every user.
  A transfer that did not complete is not handed over, so that it can resume.
- Removing the package disables both units and removes the helper's setting.
  Purging it removes `/var/lib/remotesync-host` and the drop-in, and `/srv/remotesync` if it is empty.

### Windows

`core/src/winservice.rs`, `core/src/winservice/`, `desktop/src/console/` and `packaging/windows/`.

- **Installation.**
  The installer offers RemoteSync for everyone on the computer or for the current user only.
  An installation for everyone goes to `Program Files\RemoteSync`, which only administrators can change, and installs the `RemoteSync` service (LocalSystem), which runs the installed program.
  An installation for one user has no service, and does not offer *Keep running when logged out*.
- **Elevation on demand.**
  The installer (a custom NSIS template, `packaging/windows/installer.nsi`, derived from Tauri's) runs as the user, and starts itself again elevated with `/AllUsers` only when the user chooses the installation for everyone.
  Updates of an installation for everyone, and its uninstaller, elevate in the same way.
- **One copy per computer.**
  Installing for everyone removes an installation for the current user, and an installation for one user is rejected beside an installation for everyone.
  Both would share the user's RemoteSync home, and an earlier build there would make the device a new one.
- **The service's folder**, `ProgramData\RemoteSync`, belongs to the administrators, and only they and SYSTEM can read and change it.
  Windows permits every user to create folders in `ProgramData`.
  A folder that another user created there, or a link, is therefore renamed (`RemoteSync.untrusted-<number>`) and never used.
- **Enrolling** is the user's request to the service over `\\.\pipe\remotesync-console`.
  It requires no administrator.
  The service reads the device key from the user's RemoteSync home while impersonating the user, so it reaches only what the user can.
  It stores the certificate and key under `ProgramData\RemoteSync\users\<SID>`, which only SYSTEM and administrators can read, and leaves the certificate and a marker (`identity.held`) in the user's home.
  A home with the marker never receives a new identity: without the service, RemoteSync reports that the key is held and does not start.
  Leaving puts the key back in the user's home.
  Uninstalling puts every enrolled user's key back.
- **Starting a node.**
  The service logs the user on with S4U through `LsaLogonUser` (MSV1_0 for local and Microsoft accounts, Kerberos for domain accounts), loads the user's profile, and creates the node with the user's token and environment.
  The node's process and thread receive a security descriptor that grants the user only `PROCESS_QUERY_LIMITED_INFORMATION` and `SYNCHRONIZE`.
  An OWNER RIGHTS entry removes the owner's implicit right to change it.
  The service writes the certificate and key to the node's standard input, which the node reads into memory (`daemon --identity-stdin`).
  It restarts a node that exits, after a delay if the node exited within 10 seconds of starting.
- **The app as the node's window.**
  The app attaches to the node as its window.
  The app's engine never connects to the account server.
  Where the service holds the key, that engine uses an identity created in memory only.
- **The console agent.**
  For a node the service started, while that node's user is on the console, the service starts the console agent in the console session (SYSTEM's token, moved to that session) and relays between them.
  Other connections are rejected.
  When the console changes hands, the agent ends, and the node reconnects.
  The agent serves the input layer's `Desktop` interface over its standard input and output, so the node's input sharing uses it like a local desktop.
  Injected input follows the input desktop onto UAC prompts and the lock screen.
  It also hosts remote desktop sessions, and locks the console when the node asks for it after one.
  It sends Ctrl+Alt+Del for a session's viewer with `SendSAS`, which requires SYSTEM, and sets the `SoftwareSASGeneration` policy to allow services the first time (1, or 3 where Ease of Access applications were already allowed).
  Capturing local input is supported on the normal desktop, including administrator windows, but not on the secure desktop.
- **The login screen.**
  The service runs enrolled users' nodes from boot, before any user logs in, but no session on the console belongs to any of them.
  The setting *Type at the login screen* (`remotesync login-screen on|off|status`, `core/src/signin.rs`) gives the login screen to one node.
  - The administrator who enables it owns it, and must be enrolled.
    Their SID is stored under `HKEY_LOCAL_MACHINE\SOFTWARE\RemoteSync`, which every user can read and only administrators and SYSTEM can write, so enabling and disabling it require elevation.
    The setting ends when its owner leaves enrollment, and at uninstallation.
  - While no user is logged in on the console, the service starts the agent for the owner's node.
    It checks the console every half second, and ends that agent when a user logs in or the setting is disabled.
    After the owner logs in, their node receives the console as usual.
    After another user logs in, the owner's node is refused.
  - Windows must report that the session has no user (`ERROR_NO_TOKEN`).
    Any other failure to read the console's user refuses every node.
  - A session at the login screen locks nothing when it ends.
  - The setting selects a node, not the devices that use it.
    The node applies its own remote desktop and input sharing permissions, as it does for its user's desktop.
- **Updates.**
  The installer stops the service, which ends every node and console agent and waits for them to exit, replaces the program, and starts the service again, which starts the enrolled users' nodes.
  When the installer runs the previous installation's uninstaller, it marks the run as an update (`REMOTESYNC_REINSTALL`), and the uninstaller keeps the service, its enrolled users and the start at login.
- Without the service, input cannot reach administrator windows.

### Host Devices (Windows)

`core/src/winservice/host.rs`, `host/src/windows.rs`, `desktop/src/console/notice.rs` and `packaging/windows/host.nsi`.

The service of a host device runs one node, which belongs to the computer, and no user's.

- **The installer** (`scripts/build-host.ps1`) installs the program as `remotesync.exe` in `Program Files\RemoteSync Host`, the virtual display driver, and the `RemoteSync` service, and adds the folder to the system's `PATH`.
  It is rejected while the app is installed, and the app's installer is rejected while RemoteSync Host is installed.
- **The node** runs as `LocalService`, with a token whose privileges are removed, except for traversing folders.
  Its RemoteSync home is `ProgramData\RemoteSync\host`, for SYSTEM, administrators and that account.
- **The device's key** is created by the installation, and held by the service under `ProgramData\RemoteSync\users\S-1-5-19`, as an enrolled user's key is.
  It is given to the node as the node starts.
- **Commands**: `remotesync host <command>` requires an elevated administrator.
  The node's control pipe admits SYSTEM, administrators and `LocalService`.
- **Access to the console**: the service gives the node the console agent for whichever session is on the console, the login screen included.
  *Type at the login screen* does not apply to a host device: an administrator installed it for that purpose.
- **Notifications**: the console agent, which runs as SYSTEM, starts the program as the user on the console to show the notification.
  The login screen shows none.
- **Received files** go to the folder in the registry value `HostDownloads` under `HKEY_LOCAL_MACHINE\SOFTWARE\RemoteSync`, which only administrators change, or to `C:\Users\Public\Downloads\RemoteSync`.
  `remotesync host downloads` gives `LocalService` the right to modify the folder, and withdraws it from the previous one.
- Uninstalling removes the service, the device's key and its home.
  Received files remain.

## Front Ends

- **The app is a client of its user's node.**
  The engine's operations are `remotesync_core::api::call` (a name and JSON arguments), its state is `api::dto::snapshot`, and its events are `api::events`.
  Over the control socket they are the `engine` and `subscribe` requests.
- **In-process mode.**
  When no node is running, because the service is not enabled or the user declined it, the app runs the node itself.
  The service is optional, so an installation for one user requires no administrator.
  On Windows, the service requires the installation for everyone.
- **The command line** sends each command to the running app or daemon (the `cli` request), which runs it and streams the output back.
  Relative paths are resolved against the command's working directory, and closing the command cancels the operation.
  With nothing running, the command runs standalone.
- **The TUI** (`remotesync tui`, `core/src/tui/`, the `tui` feature) is another client of the same interface: devices, transfers, offers and chats.

## Security

- **The local socket exposes full control of that user's RemoteSync**: sending files, accepting offers, tunnels, settings.
  It admits only that user, and its clients verify that they reached that user's node:
  - Unix: a socket (`ipc.sock`) in the user's `0700` RemoteSync home, which other users cannot reach or replace.
    The node also checks each connection's user (peer credentials).
  - Windows: a named pipe whose ACL admits the user's SID and SYSTEM, owned by the user's SID.
    The pipe name is predictable, so another user could create a pipe with that name first.
    Clients therefore verify the owner, and do not use or run alongside a pipe they do not own.
- **The trust boundary is the user.**
  Any program running as the user can use the socket while the node runs.
  On Linux and macOS, and on Windows without the service, such a program can also read the user's keys from the RemoteSync home, so the socket does not extend what it can do.
  Root, administrators and SYSTEM have full access regardless.
- **Nothing runs privileged unless required.**
  Files, tunnels, SSH entries and the account belong to the user's node, with the user's rights.
  The supervisor parses nothing from the network.
  On Windows, it holds enrolled users' keys at rest and hands each only to that user's node.
- **The console agent is the most sensitive component**: it can type into administrator windows and UAC prompts, which Windows keeps from a user's programs.
  It must not allow a program run by the user to approve an elevation that program requested:
  - The service provides an agent only to a node it started, identified by process ID, and only while that node's user is on the console, or, at the login screen, to the node of the administrator who enabled *Type at the login screen*.
  - The node's process cannot be opened by the user's other programs, so they cannot take it over to drive the agent.
  - The agent listens on nothing, and nodes verify that the console pipe's server is the service.
- **Protected nodes (Windows, with the service).**
  A program running as the user can neither read the device key, which the service holds, nor open the node's process to read its memory, inject code or change its permissions.
  Such a program can still use the node through the local socket while it runs, and administrators and SYSTEM retain full access.
  Linux and macOS have no privileged component, so a program running as the user can read the key from the RemoteSync home there.
- **A compromised node** exposes that user's RemoteSync, not another user's: it cannot request input outside its user's console session, except at the login screen where that user enabled *Type at the login screen*.

## Installation on Headless Linux Devices

The desktop app's `.deb` and `.rpm` packages depend on WebKitGTK, GTK, a tray library and GStreamer.
A device without a desktop does not require these packages, and has two options:

- **The `remotesync-cli` package** (`.deb`, for Debian 12 and later and Ubuntu 22.04 and later), which installs the program as `remotesync`, `rss`, the template unit, manual pages and completions.
  RPM-based distributions must use `install.sh --cli`.
- **`install.sh --cli`** (`curl -fsSL https://<server>/install | sh -s -- --cli`), which installs without a package on any systemd distribution:
  - The `remotesync-cli` binary to `/usr/local/bin/remotesync`, verified against its published SHA-256.
  - The template unit to `/etc/systemd/system`, enabled for the user who ran it.

  `install.sh --cli --uninstall` disables the unit and removes the files.
  The user's RemoteSync home is kept.
  `sudo remotesync update` updates the installation, as does running the script again.

`remotesync update` (`core/src/update/`) updates both, and RemoteSync Host:

- **The file** is chosen by the installation: the package that `dpkg` reports as the program's owner, the program alone, or the installer of RemoteSync Host on Windows.
- **A package** is installed by apt in a transient unit (`remotesync-update-install`), because the package restarts RemoteSync, and the command may run over a connection through it.
- **The program alone** is first started with `--version`, then replaced by renaming, and the units that run it are restarted.
- **On Windows**, a scheduled task (`RemoteSync Host Installation`) runs the installer as SYSTEM, because the installer replaces the program that runs the command.
- **Automatic updates** are a systemd timer (`remotesync-update.timer`) or a scheduled task (`RemoteSync Host Update`), which runs `remotesync update --scheduled` as root or SYSTEM.
  The node has no part in the update: it runs without the rights to install programs.
  The command asks each node that systemd runs, as the node's user, what a restart would interrupt.
  Automatic updates are rejected for a program that a user other than root can change.

Both sign in afterwards with an enrollment key: `remotesync login <server> --key rsk_…`.
