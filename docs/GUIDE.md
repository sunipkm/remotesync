# RemoteSync User Guide

This document is intended for users of the RemoteSync app and command line.
It describes accounts, connections, file transfer, streams, chat, remote access, input sharing and background operation.
Server deployment is described in [SERVER.md](SERVER.md).

- [Accounts, Devices and Collaborators](#accounts-devices-and-collaborators)
- [Connections](#connections)
- [Headless Devices](#headless-devices)
- [File Transfer and Synchronization](#file-transfer-and-synchronization)
- [Streams](#streams)
- [Chat](#chat)
- [SSH and Tunnels](#ssh-and-tunnels)
- [Input Sharing](#input-sharing)
- [Presence](#presence)
- [Background Operation](#background-operation)
- [Command-Line Interface](#command-line-interface)
- [Platform Notes](#platform-notes)

## Accounts, Devices and Collaborators

Signing in (*Sign in with GitHub*, or `remotesync login <server>`) registers the computer as a device of your account.
Your other devices display a notification with a **Remove** action.
The server administrator may restrict sign-in to members of a GitHub organization.

*Settings → Account*, opened from your profile at the top of *Settings*, holds your display name, *Do Not Disturb*, *Away after*, your organizations, the server's Owners and *Sign Out*.
The display name is what collaborators and organization members see, with your GitHub login beside it.
It is kept by the server for the whole account, at most 64 characters, and is not changed by signing in again.
Without one, your GitHub profile name is shown, or your login.

Collaborators are other accounts with which you exchange messages and files.
A collaboration request is sent by GitHub login (*People → Add a Collaborator*, or `remotesync account add <login>`) and takes effect when accepted.
A request to someone who has not signed in to the server yet waits for their first sign-in.
Collaborators have no access to your files, and may connect to a device only where you give them [access](#collaborator-access).
Collaborators see you, not your devices.
A device's name and system reach a collaborator only where the device gives them access.

| Action                         | App                                     | Command line                                    |
| ------------------------------ | --------------------------------------- | ----------------------------------------------- |
| Answer a collaboration request | Interact with the request notification  | `remotesync account answer <login> [--decline]` |
| End a collaboration            | *Remove*, in the collaborator's details | `remotesync account drop <login>`               |
| Block an account               | *Block*, in the collaborator's details  | `remotesync account block <login>`              |
| Remove a device                | *⋯ → Remove from My Devices*            | `remotesync account remove <device>`            |
| Sign out                       | *Settings → Account → Sign Out*         | `remotesync logout`                             |

- Blocking ends the collaboration and discards further requests from that account without notifying it.
- Removing a device revokes its session immediately.
- Signing out removes the device's records of your devices and collaborators.

The server's Owners, whom its administrator appoints, are marked *admin*, are listed under *Settings → Account → Server Owners*, and cannot be blocked.

### Organizations

On a server that serves GitHub organizations, people meet within them.
*People* has a section for each organization you belong to.
It lists the organization's members who have signed in to the server, marks its Admins *admin*, and is searched with the *People* search box.
Devices are not listed.

The *Message* button beside a member opens a conversation with them, without an invitation.
The two become collaborators, for as long as they share an organization, unless either of them also invited the other.
Such a collaborator shows the organization's name in *People* and in the conversation's details, where *Keep as Collaborator* makes the collaboration permanent.
In an organization whose members message each other by invitation only, the button is *Add Collaborator* instead.
Members of different organizations do not become collaborators, except with the server's Owners.

**Inviting a member.**
*Invite a Member*, in *People*, invites someone to an organization on GitHub, by GitHub username or email address.
Once they accept on GitHub, they can sign in.
The button appears when the server holds a token for the organization.
In a vetted organization, a member's invitation waits for an Admin or Inviter, who sees it in *Chats* and under *People → Requests*, and approves or declines it.
The first decision holds, and the member who asked sees it under *People → Your Invitations*.
An undecided request expires after 30 days.

**Roles.**

| Role    | Who                                                                             | May                                                                                       |
| ------- | ------------------------------------------------------------------------------- | ----------------------------------------------------------------------------------------- |
| Admin   | The organization's owners on GitHub, the server's Owners, and members appointed | Change its settings, appoint Admins and Inviters, invite without vetting, decide requests |
| Inviter | Members appointed by an Admin                                                   | Invite without vetting, decide requests                                                   |

An Admin changes the settings and roles on the organization's page, under *Settings → Account → Organizations*: direct messages or invitations only, who sees the directory, and whether invitations are vetted or open.

| Action                             | Command line                                                                                                      |
| ---------------------------------- | ----------------------------------------------------------------------------------------------------------------- |
| List your organizations            | `remotesync account org`                                                                                          |
| Search an organization's members   | `remotesync account org members <org> [query]`                                                                    |
| Begin a conversation with a member | `remotesync account org converse <org> <login>`                                                                   |
| Invite someone to an organization  | `remotesync account org invite <org> <login or email>`                                                            |
| List invitation requests           | `remotesync account org requests`                                                                                 |
| Approve or decline a request       | `remotesync account org approve\|decline <number>`                                                                |
| Give a member a role               | `remotesync account org role <org> <login> admin\|inviter\|none`                                                  |
| Change a setting                   | `remotesync account org set <org> --direct on\|invitation --directory members\|admins --invitations open\|vetted` |

## Connections

Each device displays its connection type:

| Type         | Meaning                                                                       |
| ------------ | ----------------------------------------------------------------------------- |
| **Local**    | A private address: on the same local network, or a VPN shared by both devices |
| **Internet** | A direct connection across the internet                                       |
| **Relay**    | Through the coordination server's relay, at reduced throughput                |

Devices on the same local network continue to connect while the server is unavailable.
A relayed connection is upgraded to a direct connection when one becomes available.

| Tool                                                                   | Function                                               |
| ---------------------------------------------------------------------- | ------------------------------------------------------ |
| **Test** (device page)                                                 | Determines the current connection type                 |
| **Speed** (device page, your devices), `remotesync speedtest <device>` | Measures latency and bidirectional network throughput  |
| `remotesync probe <device>`                                            | Reports connection time, path and throughput over time |

Connection establishment is described in [DESIGN.md](DESIGN.md#paths-in-order).

## Headless Devices

The `remotesync-cli` program provides RemoteSync without a graphical interface, for servers, storage systems and instruments.
A headless device signed in through GitHub is a user device, with the same authority as the app.
A headless device enrolled with an enrollment key is a managed device.
It is installed from the `remotesync-cli` package or with the server's installation script:

```sh
curl -fsSL https://<server>/install | sh -s -- --cli               # install
curl -fsSL https://<server>/install | sh -s -- --cli --uninstall
```

### Sign-In Methods

| Method                    | Command                                                             |
| ------------------------- | ------------------------------------------------------------------- |
| Enrollment key            | `remotesync login <server> --key rsk_…`, or `REMOTESYNC_ENROLL_KEY` |
| Browser on another device | `remotesync login <server>`, then open the printed link             |
| GitHub device code        | `remotesync login <server> --code`                                  |
| GitHub token              | `rss auth login --with-token < token`                               |

Enrollment keys are created on one of your devices (*Devices → Add a Managed Device…*, or `remotesync account key create <name> [--hours <n>]`).

- A key enrolls a managed device.
  The app signs in only through GitHub, and the server rejects an enrollment key from it.
- Each key is valid for one device.
  It is displayed once and is not stored.
  The server retains only its hash.
- A key expires after 1 hour, 1 day, 7 days or 30 days, or does not expire.
  The command line accepts up to 720 hours, and `--hours 0` for no expiry.
- Unused keys are listed under *Devices → Keys Waiting to Be Used*, and revoked with *Revoke* or `remotesync account key revoke <fingerprint>`.

A device signed in with a device code or token requires approval on another of your devices (*Devices → Waiting to Join → Approve*, or `remotesync account approve <device>`).
Approve only devices you have signed in yourself, as device codes are susceptible to phishing.

To start the device at boot, run `sudo systemctl enable --now remotesync@$USER` or `remotesync service on`.

### Updates

`remotesync update` installs the latest release of `remotesync-cli` or RemoteSync Host from the project's [releases page](https://github.com/sunipkm/remotesync/releases):

| Command                                   | Function                                                              |
| ----------------------------------------- | --------------------------------------------------------------------- |
| `remotesync update --check`               | Shows whether an update is available, and its release notes           |
| `sudo remotesync update`                  | Installs the update after confirmation (`--yes` omits the question)   |
| `sudo remotesync update --automatic on`   | Installs updates automatically at night (`off` disables them)         |
| `remotesync update --automatic status`    | Shows whether automatic updates are enabled                           |

- On Windows, run the commands without `sudo`, in a terminal opened as administrator.
- The update has the format of the installation: the package, the program copied to the computer, or the installer of RemoteSync Host.
  A file that is not signed by the project is rejected.
- The update restarts RemoteSync, which interrupts transfers, remote desktop sessions and SSH connections through RemoteSync.
  An installation from the package, or of RemoteSync Host, continues if the terminal's connection closes.
- Automatic updates are disabled by default.
  They are installed between 3:00 and 5:00, or after the next start if the computer was turned off.
  An automatic update waits up to six hours for transfers, remote desktop sessions and SSH connections to end, and is otherwise postponed to the next night.
  Other tunnels and streams do not delay the update, and are interrupted.
- Automatic updates are supported on Linux with systemd, and by RemoteSync Host on Windows.
  A program copied to a folder that users other than root can change is not updated automatically.
- On Linux, `journalctl -u remotesync-update` shows the log of automatic updates.
- The app is updated under *Settings → About*.
  An installation made with pacman is updated by running the server's installation script again.

### Capabilities

A device enrolled with an enrollment key is a managed device.
Its capabilities define the operations other devices may perform on it.
They are set when the key is created and may later be changed by the account that created the key (the sponsor), by an Owner of the server, or by the device's manager.

| Capability      | Permits                                                            |
| --------------- | ------------------------------------------------------------------ |
| Receive         | Receiving files                                                    |
| Send            | Sending files                                                      |
| Browse          | Listing and reading shared folders                                 |
| Listening Ports | Connections to the listed ports on the device                      |
| Incoming Ports  | Opening the listed ports on the device, forwarded to the caller    |
| SSH Out         | SSH from the device to the listed devices                          |
| Stream In       | Streams from other devices into the device's repository            |
| Remote Desktop  | Viewing the screen of a host device, or viewing and controlling it |
| Manage          | Enrolling and configuring a fleet of devices                       |

**Accept** determines which callers receive which capabilities: *None*, *Any* (all of the sponsor's user devices) or a *Selection* of people and devices, each with a separate subset.
**SSH In** lists the collaborators permitted to connect over SSH.
The sponsor is always permitted.

- Capabilities are signed by the server and verified by every device.
  When the server is unreachable, the last signed capabilities remain valid for 7 days.
- **Import** copies the capabilities of another device.
- The server's Owners manage all managed devices (regardless of sponsor) under *Settings → Managed Devices*, and may transfer a device to their account with *Take Over*.
- Managed devices do not support chat.
- A **manager**, a managed device with Manage such as a NASd system, creates enrollment keys for its instruments, which form its **fleet**.
  It sets their capabilities, renames and removes them, within limits that keep the fleet to itself.

The complete definition, including the Services, Topics and Commands capabilities, is in [CAPABILITIES.md](CAPABILITIES.md).

### Host Devices

A host device is a managed device that other devices view and control through [remote desktop](#remote-desktop), with no app on it, such as a media server with a monitor.
It shows the computer's own screen: the login screen, or the session of whoever is logged in.
RemoteSync Host provides it, for Debian 12 and later, Ubuntu 22.04 and later, and Windows 10 and later, on x86-64.
It replaces the app and `remotesync-cli` on that computer.

On Linux, install the `remotesync-host` package, and enroll the device:

```sh
sudo apt install ./remotesync-host_<version>_amd64.deb
sudo remotesync host login https://sync.example.org --key rsk_…   # key from Devices → Add a Managed Device
sudo remotesync host status
```

On Windows, uninstall the RemoteSync app if it is installed, and run the installer from `RemoteSync-Host_<version>_x64-setup.zip`.
Then open a terminal as administrator, and enroll the device:

```powershell
remotesync host login https://sync.example.org --key rsk_…   # key from Devices → Add a Managed Device
remotesync host status
```

- The device starts at boot, and runs under a system account with limited rights.
  `remotesync host <command>`, run as an administrator, runs any RemoteSync command as that device.
- The sponsor's user devices control the screen, whichever capabilities the key gives.
  Other callers require the Remote Desktop capability, through **Accept**.
- The user at the screen is notified when a session starts and ends.
- The screen locks when the last session that controlled it ends.
- RemoteSync Host is updated with `remotesync update`, or automatically (see [Updates](#updates)).

**Received Files on Linux.**
Files sent to a host device go to `/srv/remotesync`, where every user of that computer may read them.
Another folder, and the user the files belong to, are set on the host device:

```sh
sudo remotesync host downloads /media/films/Downloads --owner alice
sudo remotesync host downloads             # shows the folder and the owner
sudo remotesync host downloads --default   # back to /srv/remotesync
```

- The folder must exist.
  System folders, such as `/etc`, are rejected.
- Without `--owner`, the files belong to the owner of the folder.
- On a drive mounted with a fixed owner for every file, such as most NTFS and FAT drives, that owner applies instead.
- While the drive that holds the folder is not mounted, transfers are declined.
- The command restarts the device, which ends its open connections.
- Files received earlier are not moved.

**Received Files on Windows.**
Files sent to a host device go to `C:\Users\Public\Downloads\RemoteSync`.
Another folder is set in a terminal opened as administrator:

```powershell
remotesync host downloads D:\Films
remotesync host downloads             # shows the folder
remotesync host downloads --default   # back to the public folder
```

- The folder must exist on a drive of this computer.
  System folders, such as `C:\Windows`, are rejected.
- Received files inherit the permissions of the folder.
- The host device may read and change every file in the folder.
- The command restarts the device, which ends its open connections.

### Service Accounts

Machines that belong to no single person may belong to a service account, created by the server administrator.
Its devices sign in only with keys issued by the administrator.
See [SERVER.md](SERVER.md#service-accounts-and-keys).

## File Transfer and Synchronization

Files are sent by dropping them on the window, from the tray menu, with *Send with RemoteSync* in the file manager, or with `remotesync push`.
Every transfer proceeds in the following stages:

| Stage        | Behavior                                                                                                          |
| ------------ | ----------------------------------------------------------------------------------------------------------------- |
| Quick check  | Files with identical size and modification time are skipped                                                       |
| Delta        | Files up to 128 MB transfer only changed regions, including insertions; larger files transfer only changed blocks |
| Verification | Each file is verified against the sender's BLAKE3 hash before replacing the existing file                         |
| Metadata     | Modification times and Unix permissions are preserved; symbolic links are skipped                                 |
| Mirror       | Optional (`--delete`): removes destination files absent from the source                                           |
| Resumption   | Interrupted files resume from the last received byte                                                              |

**Ignore Rules.**
The `.gitignore` files, `.git/info/exclude` and the global git excludes apply by default (*Settings → General → Skip files in .gitignore*).
Explicitly selected files and folders are always sent.
*Include ignored files*, or `--include-ignored`, disables the rules for one transfer.

**Destination.**
Files sent to a device's default download folder are never overwritten.
A second `photo.jpg` is saved as `photo (2).jpg`.
Files sent to an explicit folder (`--to`) are updated in place.

**Shared Folders.**
Your devices may browse, read and write the folders you share (*Settings → Shared Folders*, or `remotesync share`).
The home folder is shared by default.

**Collaborators** cannot access your files.
Files they send are offers, which you accept and direct to a folder of your choice.
A file sent to a person is offered on all of that person's devices and delivered to the first device that accepts it.

## Streams

A stream carries data from one device into files on another device: records, such as a GPS fix every second, which the receiver collects into files, or whole files, such as a camera's images.
The sender decides the stream's layout.
The receiver decides whether to accept it and stores it in its repository.

1. On the receiver, set the repository: `remotesync stream repository <folder>`.
   A managed receiver also requires Stream In, given to the sender in its Accept entry.
2. On the sender, send a folder's complete files with `remotesync stream watch <device> <name> <folder> --every day`, or records read from standard input with `remotesync stream send <device> <name>`.
   Programs use the `remotesync-stream` library (Rust or Python).
3. Check both ends with `remotesync stream status`.

The sender keeps undelivered data, in memory and on disk, until the receiver acknowledges it, and delivers it after a connection loss.
`remotesync stream room` permits a stream to delete its oldest undelivered data when disk space runs low.
`remotesync stream rate` limits a stream's bandwidth.
The complete definition is in [STREAMS.md](STREAMS.md).

## Chat

Each person has one conversation: **My devices** for all your computers, and one per collaborator.
Messages may include attachments of any type.
Media pasted into the message box, such as a screenshot, an image copied from a page or copied files, waits there and is sent with the message, as attachments of up to 64 MB each.
Each pasted item has a button to remove it before sending.
A pasted image is named after the time it was pasted.
Images, video and audio are displayed inline.
Enter sends a message, and Shift+Enter inserts a line break.

| Status    | Meaning                                                                                             |
| --------- | --------------------------------------------------------------------------------------------------- |
| Sending   | In transit                                                                                          |
| Sent      | Recipient devices are offline; the message is delivered when one connects and this device is online |
| Delivered | Received by at least one recipient device                                                           |
| Read      | Opened by the recipient (read receipts can be disabled under *Settings → Chat → Read Receipts*)     |
| Failed    | Rejected by the recipient; may be retried                                                           |

- Conversations with collaborators are replicated to all your devices, with attachments up to 2 MB.
  Larger attachments are retrieved from another of your devices when opened.
- Attachments from collaborators up to 10 MB are delivered directly.
  Larger attachments are sent as offers.
- Deleted messages are removed from all your devices.
  The other party's copy is not affected.
- *Settings → Chat → Keep messages* limits retention on a device to one year, 90 days or 30 days.
- Command line: `remotesync msg @maya "text" [--file photo.jpg]`, `remotesync history <device>`.

## Calls

Voice and video calls connect two people who can message each other, from device to device, encrypted as messages are.

- *Voice Call* and *Video Call*, in a conversation's header, ring every online device of the person called.
  A video call turns the camera on once the call connects.
  The first device to answer takes the call, and the others stop ringing.
  A device rings for 45 seconds, with *Accept* and *Decline*, and answers busy while it is in another call.
  It plays a ringtone until the call is answered, declined or given up, also while the app's window is closed.
  The caller hears a ringback tone while another device rings.
  The call fails only when every device has declined, is busy, or did not answer.
- *Voice Call* and *Video Call*, beside each of your own devices under *Devices*, call that device alone (headless and managed devices have none).
- *Settings → Notifications → Ring on This Device* excludes a device from the devices rung.
  The *Sound* setting of the notifications does not silence the ringtone.
- A call opens in a window of its own, which shows whom you talk to, the call's length and whether they muted, with *Mute*, *Start Video*, *Share Screen*, *Devices* and *Hang Up*.
  Closing the call window hangs up.
  While the call lasts, a bar in the app's main window shows it, with *Show Call*, which brings the call window to the front.
- A call requires neither a microphone, nor speakers, nor a camera.
  Without a microphone or speakers, the call window says so, and the other device shows *No Microphone* or *No Speakers* beside your name; a device with an older RemoteSync shows a missing microphone as *Muted*.
  *Start Video* is unavailable without a camera.
- *Settings → Calls* chooses the microphone, the speakers and the camera; *Devices*, in the call window, changes them during a call.
  *Microphone Test* shows the level of the microphone, and *Camera Test* shows the camera's picture, on this device only, for 30 seconds or until *Stop*.
  *System Default* follows the system's choice: on Windows, the default communications devices.
  While a chosen device is not connected, calls use the system's default, and return to the chosen device once it is connected again.
  A device that is plugged in, unplugged or fails during a call is picked up within a few seconds, and the call goes on.
- *Start Video* sends the camera's picture to the other device, which shows it in its call window; a small preview of your own picture appears in the corner.
  *Stop Video* turns the camera off.
  The picture is H.264 at up to 1280×720 and 30 frames per second, at about 1.2 Mbit/s, or 500 kbit/s through the relay.
  When the connection is slower than that, the bitrate is lowered, to 200 kbit/s at the lowest, and raised again step by step once the connection allows it; the sound's bitrate does not change.
  This requires both devices to run a RemoteSync version that supports it.
  Unless another camera is chosen, the camera is the system's default: on Linux, the first camera GStreamer lists, preferring PipeWire's; on macOS, the default camera; on Windows, the first camera Media Foundation lists.
  macOS asks for permission to use the camera the first time, in a call or in *Camera Test*.
  When the permission was declined, macOS does not ask again: the call window and *Settings → Calls* then show a notice whose *Open System Settings* opens the page that grants it.
  A device with an older RemoteSync shows no video, and the call goes on.
- The sound is Opus at 32 kbit/s, sent as datagrams where the connection carries them, so that a lost packet is skipped rather than waited for, and on the connection's stream over the TCP fallback.
- Echo cancellation keeps each side from hearing itself through the other's speakers:
  - **Linux**: PipeWire's echo canceller, loaded for the call; it requires PipeWire's PulseAudio server and `pactl` (`pulseaudio-utils`).
    Without it, use headphones.
  - **macOS**: the system's voice processing; macOS asks for the microphone the first time.
  - **Windows**: the communications processing of the devices used, where the device provides it.
- *Share Screen*, in the call window, shares a monitor or a single window with the other device.
  The system's picker chooses what is shared.
  On Linux, this is the desktop's screen-sharing dialog (the ScreenCast portal), on X11 and Wayland alike.
  On macOS, this is the system's content-sharing picker, which chooses a window, an application or a display.
  While sharing, a small window stays on top of the others with the share's time and *Stop Sharing*, so that sharing can be stopped while the app's window is hidden or covered.
  On macOS and Windows, that window is kept out of the shared picture; on Linux, a shared monitor shows it.
  The other device opens the shared picture in a viewer window, without control, which closes when sharing stops or the call ends.
- While a whole screen is shared, the other device may ask for control with *Request Control*, in the viewer's session menu.
  The request appears in the sharer's call window, which comes to the front, with *Allow* and *Decline*; while allowed, the other device's mouse and keyboard act on the shared screen, and the pointer stays within it.
  The sharer takes control back with *Take Back Control*, in the call window or the sharing control, or by pressing both Shift keys together, except on Wayland, which does not let programs read the keyboard.
  The sharer's own typing does not end control, and control ends with the share or the call.
  A shared window cannot be controlled.
  The picture is H.264 at up to 1920×1080 and 30 frames per second, at about 2.5 Mbit/s.
  Through the relay, which other devices share, the picture is limited to 500 kbit/s, and returns to the full bitrate when a direct path is found.
  A slow connection lowers the bitrate as for video, to 300 kbit/s at the lowest.
  On Windows, the system's capture picker (Windows.Graphics.Capture) chooses a window or a monitor, and Windows draws a border around what is shared.
  The other device must run a RemoteSync version that supports sharing.
- `remotesync call <device>…` calls from a terminal, ringing each device named, and `remotesync call answer <id>` or `remotesync call decline <id>` answers the call that the notification names.
  During a call in a terminal, m and Enter mutes or unmutes, and s and Enter starts or stops sharing.

## SSH and Tunnels

RemoteSync carries ssh, scp, sftp, rsync and port forwarding between your devices.
Authentication is performed by the target device's SSH server.

SSH and tunnels are disabled by default and are enabled on the target device (*Settings → Remote Access → SSH and Tunnels*):

```sh
remotesync tunnel allow on                  # SSH (port 22)
remotesync tunnel allow 5432 8000-8100      # Listening Ports (udp/53 for UDP)
remotesync tunnel allow incoming 3000       # Incoming Ports
remotesync tunnel status
```

On a headless device, your authorized devices (your user devices) may reach any port unless configured otherwise.
On a managed device, its capabilities apply in addition.
The target device requires an SSH server.
On macOS, enable *Remote Login*.
On Windows, install *OpenSSH Server*.

**OpenSSH Configuration.**
The app maintains `~/.ssh/remotesync.conf` and includes it from `~/.ssh/config` (*Settings → Remote Access → SSH Entries → Set up*, or `remotesync ssh-config`).
Each device is addressed as `<device>.rs.internal`:

```sh
ssh laptop.rs.internal
rsync -a photos/ laptop.rs.internal:photos/
```

**Port Forwarding** specifies the service, then the location where it is exposed:

```sh
remotesync forward laptop:5432 to here:5432     # laptop's port 5432, on this computer
remotesync forward here:3000 to laptop:3000     # this computer's port 3000, on laptop
remotesync forward laptop:udp/53 to 5353        # UDP
remotesync forward --lan laptop:80 to 8080      # exposed on the local network
```

Forwarding through RemoteSync carries the traffic without a second layer of encryption inside SSH, supports UDP, and reaches devices behind NAT that SSH cannot reach directly.
UDP is carried reliably and in order.
This suits DNS and most protocols, but adds latency under packet loss.

### Collaborator Access

A collaborator may connect to one of your devices over SSH, to ports you enter, or both.
No collaborator has access by default.

- **User devices.**
  *Give Access…*, on the device's page in the *Devices* tab or under *Settings → Remote Access* for this computer, sets it from any of your user devices while the device is online.
  SSH is selected by default.
  *SSH and Tunnels* applies to your own devices and is not required.
- **Managed devices.**
  SSH In and Accept, in the device's [capabilities](CAPABILITIES.md), set it.

```sh
remotesync tunnel collaborators laptop                          # list access to laptop (here: this device)
remotesync tunnel collaborators laptop add bob                  # SSH
remotesync tunnel collaborators laptop add bob --ports 5432     # SSH and port 5432
remotesync tunnel collaborators laptop add bob --ports 5432 --no-ssh
remotesync tunnel collaborators laptop remove bob
```

- The collaborator connects from their user devices, with `rss [user@]laptop@<your login>` or `rss tunnel`.
  SSH requires an account on the device.
- A service on a port you enter receives the collaborator's connections as local connections.
  RemoteSync adds no authentication to it.
- Removing the access closes the collaborator's open connections.
  Ending the collaboration removes the access permanently.
- A device with access appears by name in the collaborator's `rss list` and SSH entries, with what it gives them.
  A user device tells the account server whom it lets in, so the server shows it to them.

### RemoteSync Shell (RSS)

The RemoteSync Shell, `rss`, provides short commands for SSH, file copy, browsing and tunnels between RemoteSync devices, over RemoteSync connections.
It is equivalent to `remotesync rss`.
It requires no SSH configuration.

```sh
rss list                                  # your devices, and collaborators' devices that permit you access
rss laptop                                # SSH with your keys and options
rss me@laptop -N -L 8080:localhost:80     # SSH forwarding: port 8080 here to laptop's port 80
rss cp ./photos laptop:Home/Pictures      # copy; --mirror removes extra files
rss cp laptop:Home/report.pdf .           # RemoteSync transfer, not SSH; capabilities apply
rss tunnel here:8080 to laptop:80         # RemoteSync tunnel, not SSH
rss ls laptop:Home                        # RemoteSync Browse, not SSH
rss copy-id laptop                        # install your public key
rss lab-nas@bob                           # a collaborator's device
rss auth login | logout | status
```

- A collaborator's device is addressed as `name@sponsor`, and as `name.sponsor.rs.internal` in SSH.
  An unqualified name refers to one of your devices.
- `rss list` shows your devices, and a collaborator's device only where it lets you in over SSH or to ports.
  `remotesync devices` shows each collaborator, with the devices that give you anything.
- The `rss` command locates the device's SSH server on whichever port it listens.
  The `-p` option is not required.
- All ssh options are supported except `-J`, `ProxyCommand` and `ProxyJump`.
- The `rss copy-id` command authenticates through SSH before adding the key.
  On Windows, an administrator's key is written to `administrators_authorized_keys`, as sshd requires.

## Input Sharing

Input sharing permits one computer's keyboard and mouse to control your other computers, including the clipboard.
Under *Settings → Keyboard and Mouse*, *Arrange…* opens the Arrange window, where the screens are arranged to match their physical layout.
Moving the pointer past a screen edge transfers control to the adjacent screen.

- The most recently used computer has control.
  <kbd>Ctrl</kbd> + <kbd>Shift</kbd> + <kbd>Alt</kbd> + <kbd>Super</kbd> (<kbd>⊞ Win</kbd> or <kbd>⌘</kbd>) returns control to the computer the keyboard is attached to.
- Input sharing is supported only between devices of the same account on the same local network.
  A computer accepts control only with *Settings → Keyboard and Mouse → Allow control from the account's devices* enabled.
- Each location has a separate arrangement (a desk), shared by its devices.
  A laptop may belong to several desks.
- A named desk is a profile: several profiles may hold the same devices, for example a laptop to the left of a desktop and to its right.
  *Settings → Keyboard and Mouse → Desks* lists the desks.
  *Use* chooses a desk on all its devices, and is available when all its devices are reachable directly.
  The menu of a desk holds *Arrange…*, which opens the Arrange window on that desk without choosing it, *Rename…* and *Delete*.
  The Arrange window holds changes until *Save* applies them to the desk.
  *Save As…* saves them as a new desk instead, and leaves the desk unchanged.
  *Cancel* discards them.
  *New Desk…* creates an empty desk under a name and opens the Arrange window on it, where any of your devices can be placed.
  Changes to a desk not in use reach its devices once they are reachable.
- The tray menu lists the available desks under *Desks*: those whose devices are all reachable directly.
  Of the available desks, the one chosen last is in use.
  A desk with a device missing is used only when no desk is available: with the middle one of three computers missing, a profile of the other two takes over.
- *Disconnect*, beside the desk in use and in the tray's *Desks* menu, disconnects the computer from all desks.
  The computer then uses no desk while only the devices it disconnected from are reachable, including after a restart.
  When a device of another desk connects, that desk is used.
  When the computer has been on another network for one minute, with none of the devices it disconnected from reachable, the disconnection ends, and returning to the desk connects to it.
  *Use* connects to a desk again, also when it is chosen on another of the desk's devices.
  The other devices of the desk disconnect in the same way, and *Use* on any of them connects all of them again.
  A device with a version of RemoteSync from before this behavior remains connected.
- While one device views or controls another through [remote desktop](#remote-desktop), the desks that contain both devices are not available.
  A desk in use is disconnected on all its devices when the session starts.
  It remains disconnected when the session ends, until *Use* connects to it.
- The arrangement shows each display at its physical size, independent of its resolution and scaling.
  If a display of a computer does not report its size, that computer's displays are sized by their scaling.
- Displays on a desk remain on while any of its computers is in use (*Keep screens on while this desk is in use*).
- Keys are transmitted as physical key codes, so each computer applies its local keyboard layout.
- Scroll direction on other devices is configured separately for mouse and trackpad (*Natural Scrolling on Other Devices*).

| Platform      | Notes                                                                                                                                                                                                       |
| ------------- | ----------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| macOS         | Requires *Accessibility* and *Input Monitoring* (*Settings → Keyboard and Mouse → Permission → Allow…*); ad-hoc signed builds lose these permissions on update                                              |
| Windows       | Input reaches elevated programs only with *Keep running when logged out* (see [Background Operation](#background-operation))                                                                                |
| Wayland       | Requires the input capture and remote desktop portals (GNOME 45 or later); sharing must be confirmed each time RemoteSync starts; a controlled Wayland computer cannot reclaim control with its local mouse |
| Lock screens  | Windows, macOS, X11 and Wayland (through the virtual keyboard and pointer) accept the password from another computer                                                                                        |
| Login screens | On Linux and Windows, with *Type at the login screen*, the login screen accepts the password from the other devices of the administrator who enabled it                                                     |

Trackpad gestures are not transmitted.
Windows processes three-finger gestures before applications receive them.
Setting them to *Nothing* prevents this.

## Remote Desktop

Remote desktop shows another of your computers' screen in a window, and passes the keyboard and mouse to it.
On the computer's page under *Devices*, *Control* opens the window, titled with the computer's name and its account (`RemoteSync: studio@ann`).
The window opens at once, with a spinner and the title ending in *Connecting…*, and shows the screen once the computer answers.
If the session cannot start, the window closes and a message gives the reason.
`remotesync view <device>` opens it from a terminal, and `--view-only` sends no input.

- Remote desktop is supported only between devices of the same account, except on a [host device](#host-devices), which may also admit others.
- The screen is sent at its full resolution, encoded as H.264 by the computer's graphics hardware where it is available.
- Each of the computer's monitors opens in a window of its own.
- A window whose connection is lost keeps its last picture and connects again, for up to 3 minutes: across a login at the login screen, RemoteSync starting again on the computer, a restart of the computer, or a change of network.
  A session the computer ends (Remote Desktop switched off, the relay's limit) closes the window.
  Closing a window ends that monitor's session; the others continue.
- Your devices control the computer being viewed: the keyboard and mouse are passed to it.
- In control, the window shows the computer's pointer, which is part of the picture, and hides the viewing device's own pointer over the picture.
  The viewing device's pointer shows while the session connects again, and when the picture does not follow it for half a second.
- The computer's sound plays on the viewing device, and the computer's own speakers are muted until the session ends.
  When the default output changes during a session, the new output is muted and the previous one is restored.
  On Linux, muting requires PipeWire.
  On macOS, silencing an output without a mute control, such as many monitors, requires the System Audio Recording permission.
  macOS asks for it during the first session that requires it; without it, the output continues to play.
  A Windows computer without a sound output has no sound to send; the sound starts when an output is connected.
  A login screen has no sound.
  On a computer with the package for host devices, the sound is that of the user who is logged in at the display.
- In control, the clipboard is shared: text copied on either computer can be pasted on the other.
  Text copied on the viewing device is sent when a window of the session receives the keyboard.
  Text of up to 1 MB is sent; images and files are not.
  Text that was on the controlled computer's clipboard before the session is not sent.
  While the controlled computer shows a lock or login screen, its clipboard is neither read nor changed; text sent meanwhile is placed on it afterwards.
  A session opened with `--view-only` does not share the clipboard.
  Both computers require a version of RemoteSync that supports it.
- A Linux computer whose monitor sleeps, or that has none, shows a stand-in display of 1920×1080 at its login screen, until a monitor wakes or is connected.
  The administrator's own X11 desktop does so as well.
  Both require *Type at the login screen*, or the package for host devices.
- A session through the relay ends after 5 minutes in total, as the relay is shared and slow.
  *Control* warns before starting such a session, and the window shows the time remaining.
- *Settings → Remote Desktop → Allow Remote Desktop*, on by default, is set on the computer being viewed.
  Switching it off ends the running sessions.
- The computer locks its screen when the last session that controlled it ends (*Settings → Remote Desktop → Lock on Disconnect*, on by default).
  Closing the window locks the screen at once.
  A lost connection locks it after 30 seconds, unless a device controls the computer again by then.
  A session that only viewed the screen does not lock it.
  On Linux, the lock requires a desktop that follows the login manager's lock request, as GNOME and KDE do.
- *Settings → Remote Desktop → Video Bitrate* (20 Mbit/s by default), *Frame Rate* (30 frames per second) and *Sound Bitrate* (128 kbit/s) are set on the viewing device, and apply to the sessions it opens from then on.
  A lower video bitrate suits a slow connection.
  The sound bitrate applies to compressed sound: Windows computers send uncompressed sound (1.5 Mbit/s) over direct connections, and at most 192 kbit/s through the relay.
- Keys are passed as they are, as with input sharing: the Mac's Command key is the Super (Windows) key on the other computer.
  Shortcuts that the viewing device's own system handles, such as the Windows key or <kbd>⌘</kbd> + <kbd>Tab</kbd>, stay on the viewing device, except in Immersive Mode (below).

**The session menu.**
The button at the top of each window's middle, or <kbd>⌘</kbd> + <kbd>Shift</kbd> + <kbd>M</kbd> on a Mac and <kbd>Ctrl</kbd> + <kbd>Shift</kbd> + <kbd>M</kbd> elsewhere, opens the session menu:

| Item               | Effect                                                                                                     |
| ------------------ | ---------------------------------------------------------------------------------------------------------- |
| Send Ctrl+Alt+Del  | On Windows, the secure attention sequence, which shows the lock screen's options; on Linux, the three keys |
| Bitrate            | Changes the video bitrate of the running sessions at once                                                  |
| Frame Rate         | Changes the most frames per second of the running sessions: 30, 60 or 120                                  |
| Sound              | Turns the computer's sound off, and its own speakers play again; on again, it returns                      |
| Share Clipboard    | Stops sharing the clipboard in both directions; on again, text copied from then on is shared               |
| Statistics         | Shows the frame rate, the bitrate received and the round trip's time in the window's title                 |
| Immersive Mode     | Passes every key to the computer, until both Shift keys are held                                           |
| Fullscreen         | Fills the screen with the window                                                                           |
| Monitors           | Brings another monitor's window to the front                                                               |
| Release All Keys   | Lets go of every key and button held on the computer                                                       |
| Show Local Pointer | Shows the viewing device's own pointer over the picture as well                                            |
| Hide Button        | Hides the button; the shortcut still opens the menu                                                        |
| Disconnect         | Closes every window of the session                                                                         |

- *Send Ctrl+Alt+Del* appears for Windows and Linux computers, and requires control.
  On Windows, it requires *Keep running when logged out*: only the console agent of RemoteSync's service, which runs as SYSTEM, may send the sequence, and it allows services to do so through the `SoftwareSASGeneration` policy the first time.
- *Immersive Mode* also passes on the shortcuts that the viewing device's own system handles otherwise, such as <kbd>⌘</kbd> + <kbd>Tab</kbd>, <kbd>⌘</kbd> + <kbd>Space</kbd>, <kbd>Alt</kbd> + <kbd>Tab</kbd> and the Windows key, and the shortcut of the session menu.
  Holding both <kbd>Shift</kbd> keys at once ends it, as does moving to another application; the window's title says so while it is on.
  It is off when a session starts, and requires control.
  On macOS, it requires the Accessibility and Input Monitoring permissions, as input sharing does.
  On Windows, <kbd>Ctrl</kbd> + <kbd>Alt</kbd> + <kbd>Del</kbd> and <kbd>⊞ Win</kbd> + <kbd>L</kbd> stay on the viewing device.
  On Linux under Wayland, the desktop decides which shortcuts it passes on; GNOME asks for permission first.
  If it cannot start, the window's title gives the reason.
- The bitrate chosen applies until the window closes; *Settings → Remote Desktop → Video Bitrate* remains the starting value.
- The frame rate chosen also applies until the window closes; *Settings → Remote Desktop → Frame Rate* remains the starting value.
  The picture pauses briefly while the computer starts its encoder again.
  A higher frame rate divides the same bitrate among more frames, and requires a screen, a graphics card and a connection that keep up.
- The menu's requests require the computer being viewed to run this version of RemoteSync or later; for an older one, *Bitrate*, *Frame Rate*, *Sound*, *Share Clipboard* and *Send Ctrl+Alt+Del* are unavailable.
- On Linux under Wayland, the window has no button, and the shortcut opens the menu.

Windows computers, Macs and Linux computers share their screen, and the viewer runs on Windows, Linux (X11 and Wayland) and macOS.
A Linux computer running Wayland shares its screen through the login-screen helper, which requires *Type at the login screen*, enabled by an administrator whose RemoteSync runs from boot, and shows only that administrator's own session.
On Windows, the screen is encoded by the graphics hardware's H.264 encoder, or by the encoder built into Windows where there is none.
With *Keep running when logged out*, the console agent of RemoteSync's service captures the screen, so a session also shows the lock screen and UAC prompts, and accepts input there.
On Linux, with *Type at the login screen*, a session shows the login screen before anyone logs in, and accepts input there, on X11 and on Wayland.
On Wayland, the screen is read from the graphics hardware (KMS) and encoded by its H.264 encoder through VA-API, or by x264 where VA-API has none that holds a bitrate (Intel's low-power encoder requires the kernel option `i915.enable_guc=2`).
On Windows, with *Type at the login screen*, a session shows the login screen while no user is logged in, such as after a restart, and accepts input there.
When the administrator who enabled the setting logs in, the window continues with their desktop.
When another user logs in, the session ends, as that user's desktop is not shared.
On Linux, when someone logs in, the window continues with their desktop once RemoteSync has started again for it, a few seconds later.
A Windows computer without an active display shows a virtual display for the session, at the size of the viewing device's screen.
The virtual display requires the installation for everyone on the computer, which installs the [Virtual Display Driver](https://github.com/VirtualDrivers/Virtual-Display-Driver) and keeps it disabled while no session needs it.
On macOS, sharing the screen requires the Screen Recording and Accessibility permissions, and RemoteSync must be restarted after they are granted.
*Settings → Remote Desktop → Permission* on the Mac requests them; macOS accepts them only from someone at the Mac.
Without Accessibility, a session shows the screen and takes no input.
macOS asks from time to time whether RemoteSync may continue to record the screen.
A Mac's display larger than 4096×2304 pixels is scaled down to that size.
Sound is sent as Opus from Linux and macOS, and from Windows uncompressed over direct connections and as AAC through the relay.
On Linux, the computer that is viewed requires `gstreamer1.0-plugins-bad`, which the package installs: it provides the H.264 parser and the encoders of the graphics hardware (VA-API, NVIDIA's NVENC) and OpenH264.
`gstreamer1.0-plugins-ugly` provides x264, which is used when none of those starts.
The viewer on Linux requires an H.264 decoder, from `gstreamer1.0-plugins-bad` (graphics hardware and OpenH264) or `gstreamer1.0-libav` (FFmpeg).

## Presence

| Status   | Meaning                                                                                                    |
| -------- | ---------------------------------------------------------------------------------------------------------- |
| Active   | In use                                                                                                     |
| Away     | Idle for the configured period (*Settings → Account → Away after*: 2 to 30 minutes; default 5 minutes)     |
| Busy     | *Do Not Disturb* is on (*Settings → Account*), for up to 24 hours, with an optional reason shown to others |
| Sleeping | Suspended; announced to your other devices before sleeping                                                 |
| Offline  | Not connected                                                                                              |
| Online   | A connected headless device                                                                                |

Collaborators see you as Active when any of your devices is active.
*Do Not Disturb* changes only the status others see.
Notifications on your devices continue.

## Notifications

RemoteSync shows native notifications while its window is not in front, and its own pop-ups while it is.
Selecting a notification opens the corresponding item.
The notification of a completed download shows the file in its folder, as a double-click on a transfer in the *Transfers* tab does.

*Settings → Notifications* decides what notifies on each device:

| Setting                            | Effect                                                                                                       |
| ---------------------------------- | ------------------------------------------------------------------------------------------------------------ |
| Notifications                      | When off, only calls, file offers and new devices on the account notify                                      |
| Show Message Text                  | When off, a message's notification and pop-up show its sender and "New message"                              |
| Sound                              | Notifications play the system's notification sound                                                           |
| When the App Is in Front           | System notifications are also shown while the window is in front                                             |
| People                             | Messages from collaborators                                                                                  |
| My Devices                         | Messages in the conversation of your own devices                                                             |
| Ring on This Device                | When off, calls are not offered on this device, and it plays no ringtone; the caller's other rings continue  |
| Finished Transfers                 | A completed transfer                                                                                         |
| Collaborator Requests              | A request to collaborate                                                                                     |
| Invitations to Approve             | An organization invitation awaiting approval; shown to Admins, Inviters and server Owners                    |
| Decisions on Invitation Requests   | An invitation you requested was approved or declined; shown to members of an organization                    |

- A setting that is off silences only the alert.
  The item itself remains where it is listed: an unread conversation, the *Transfers* tab, a request.
- Calls, file offers and new devices on the account always notify.
  A file offer expires after two minutes, and a sign-in that you did not make must not go unnoticed.
- *Mute…*, in a conversation's menu, mutes it for one hour, eight hours, one day, or until it is unmuted.
  Its messages still arrive and count as unread, without notifications or pop-ups.
  A muted conversation shows a crossed-out bell in the list; muted conversations are listed, with *Unmute*, in *Settings → Notifications*.
- The settings and mutes apply to the device on which they are set.

## Background Operation

| Setting                        | Location                   | Platforms      | Effect                                                                                                                                                                                                                                    |
| ------------------------------ | -------------------------- | -------------- | ----------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| Start when you log in          | *Settings → General*       | All            | Starts in the tray at login (`remotesync autostart on`)                                                                                                                                                                                   |
| Keep running in the tray       | *Settings → General*       | All            | Closing the window leaves RemoteSync running                                                                                                                                                                                              |
| Keep running when logged out   | *Settings → General*       | Linux, Windows | Runs at boot as a system service under your account; Linux requires administrator approval once; Windows requires RemoteSync installed for everyone on the computer                                                                       |
| Keep running in the background | *Settings → General*       | macOS          | Runs at login as a launchd agent, independent of the app                                                                                                                                                                                  |
| Type at the login screen       | *Settings → Remote Access* | Linux, Windows | The other devices of the account may type at the login screen, before anyone logs in (`remotesync login-screen on`); available to an administrator who enabled *Keep running when logged out*, and only that administrator may disable it |

When the service runs, the app and the command line act as its front ends.
On Windows, the service also allows input sharing to reach elevated windows and UAC prompts, and holds the device's key out of other programs' reach.
The Windows installer offers RemoteSync for everyone on the computer, which requires an administrator, or for the current user only.
*Keep running when logged out* requires the installation for everyone.
The service is described in [SERVICE.md](SERVICE.md).

On a headless computer, `remotesync daemon` runs without a window.
The `remotesync prompts`, `accept` and `reject` commands handle incoming offers.

## Command-Line Interface

The app binary also provides the command-line interface (`remotesync --help`).
When the app or daemon is running, commands use its connections.
Otherwise, they run standalone.

- **The TUI** (`remotesync tui`) displays devices, transfers, offers and chats in the terminal.
- **macOS**: *Settings → General → Command Line* installs `remotesync` on the `PATH`, with completions and manual pages.
- **Manual pages and completions** are installed by the Linux packages.
  On other platforms, completions are loaded with `source <(remotesync completions zsh)` (bash, zsh, fish, PowerShell).

## Platform Notes

| Topic    | Notes                                                                                                                                                    |
| -------- | -------------------------------------------------------------------------------------------------------------------------------------------------------- |
| Files    | Configuration, identity and logs are stored in the OS configuration directory (`remotesync id` prints it); `REMOTESYNC_HOME` selects a separate instance |
| Logs     | `remotesync.log`, rotated at 4 MB; `RUST_LOG=debug` increases detail                                                                                     |
| Firewall | Port 47831, TCP and UDP, for direct connections on the local network                                                                                     |
| mDNS     | `remotesync daemon --no-advertise`, or `REMOTESYNC_NO_ADVERTISE=1`, disables advertisement                                                               |
| macOS    | The file manager action is under *Quick Actions*; discovery requires Local Network access                                                                |
| Windows  | On Windows 11, the Explorer action is under *Show more options*                                                                                          |
| Linux    | The tray requires StatusNotifierItem support (on GNOME, the AppIndicator extension); for Thunar, add a custom action running `remotesync send %F`        |
| Avatars  | Profile pictures are loaded from `avatars.githubusercontent.com`; GitHub can observe these requests                                                      |

Notifications are described in [Notifications](#notifications).
