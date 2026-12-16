# RemoteSync user guide

- [Devices and collaborators](#devices-and-collaborators)
- [Connections](#connections)
- [Command-line devices](#command-line-devices)
- [Sending and syncing](#sending-and-syncing)
- [Chat](#chat)
- [SSH and tunnels](#ssh-and-tunnels)
- [Keyboard and mouse](#keyboard-and-mouse)
- [Presence](#presence)
- [Running in the background](#running-in-the-background)
- [Command line](#command-line)
- [Platform notes](#platform-notes)

## Devices and collaborators

**Signing in** (*Sign in with GitHub*, or `remotesync login <server>`) adds the computer to your
account. Your other devices show a notice with a **Remove** button, in case it isn't yours. The
server may limit sign-in to the members of a GitHub organization.

**Collaborators** are people you work with. Add one by GitHub login (*Devices → Add
Collaborator*, or `remotesync account add <login>`); once they accept, you can chat and offer
each other files. Collaborators can't see your files.

| Action | App | Command line |
|---|---|---|
| Answer a request | the request's buttons | `remotesync account answer <login> [--decline]` |
| End a collaboration | *Remove Collaborator* | `remotesync account drop <login>` |
| Block someone | *Block* | `remotesync account block <login>` |
| Remove a device | *⋯ → Remove from Account* | `remotesync account remove <device>` |
| Sign out | *Settings → Account* | `remotesync logout` |

Blocking also ends the collaboration and silently drops their requests. Removing a device ends
its session at once. Signing out forgets your devices and collaborators on that computer.

The server's admins have an *admin* badge, are listed under *Settings → Account → Server
Admins*, and can't be blocked.

## Connections

Each device shows how it is reached:

| Label | Meaning |
|---|---|
| **Local** | A private address: the same network, or a VPN both devices are on |
| **Internet** | A direct connection across the internet |
| **Relay** | Through your server; slower |

The local network works without the server: signed-in devices keep finding each other.
A relayed connection switches to a direct one as soon as one forms.

| Tool | What it does |
|---|---|
| **Test** (device page) | Finds how the device is reached now |
| **Speed** (device page), `remotesync speedtest <device>` | Latency, upload and download speed |
| `remotesync probe <device>` | Connection time, path and throughput over time |

How connections are made is described in [DESIGN.md](DESIGN.md#paths-in-order).

## Command-line devices

`remotesync-cli` is RemoteSync without a window, for servers, NAS boxes and instruments.
Install the `remotesync-cli` package, or use the server's install script:

```sh
curl -fsSL https://<server>/install | sh -s -- --cli               # install or update
curl -fsSL https://<server>/install | sh -s -- --cli --uninstall
```

### Signing in

| Method | Command |
|---|---|
| Enrollment key | `remotesync login <server> --key rsk_…` (or `REMOTESYNC_ENROLL_KEY`) |
| Browser on another device | `remotesync login <server>`, then open the printed link |
| Code entered on GitHub | `remotesync login <server> --code` |
| GitHub token | `rss auth login --with-token < token` |

An **enrollment key** is made on one of your devices: *Devices → Add a CLI Device*, or
`remotesync account key create <name>`.

- One key signs in one device. It is shown once and never stored; the server keeps only its
  hash.
- It expires after 1 hour to 30 days, or never. Revoke it in *Settings*, or with
  `remotesync account key revoke <fingerprint>`.

A device signed in with a **code** or a **token** waits for approval on one of your devices
(*Devices → Waiting to join*, or `remotesync account approve <name>`). Approve only a device
you have just signed in yourself: a code can be phished.

To keep a device running from boot: `sudo systemctl enable --now remotesync@$USER`, or
`remotesync service on`.

### Capabilities

A command-line device signed in with a key is a **managed device**. Its capabilities say what
others may do with it. They are set when the key is made, and changed on the device's page by
the account that made the key (its sponsor) or a server admin.

| Capability | Allows |
|---|---|
| Receive | Taking files in |
| Send | Sending files out |
| Browse | Listing and reading its shared folders |
| Listening Ports | Connecting to these ports on it |
| Incoming Ports | Opening these ports on it, leading back to the caller |
| SSH Out | SSH into these devices from it |

**Accept** says who gets which capabilities: *Any* of the sponsor's app devices, or a
*Selection* of people and devices, each with its own subset. **SSH In** says which
collaborators may SSH in; the sponsor always may.

- The server signs the capabilities, and every device checks the signature. Without the
  server, the last signed capabilities hold for 7 days.
- **Import** copies another device's capabilities, to set up a similar device.
- Admins see every managed device under *Settings → Managed Devices*, and can take a device
  over into their account.
- Command-line devices have no chat.

The full design is in [cli-devices.md](cli-devices.md).

### Service accounts

For machines that belong to no one, the server's administrator can create a **service
account**. Its devices sign in only with keys the administrator makes, and reach each other
from any site. See [SERVER.md](SERVER.md#service-accounts-and-keys).

## Sending and syncing

Send by dropping files on the window, from the tray menu, with *Send with RemoteSync* in your
file manager, or with `remotesync push`. Every transfer works like `rsync -a`:

| Step | Behavior |
|---|---|
| Quick check | Files with the same size and modification time are skipped |
| Delta | Files up to 128 MB send only changed regions; larger files compare blocks |
| Verify | Every file is checked against the sender's BLAKE3 hash before it replaces the old one |
| Metadata | Modification times and Unix permissions are kept; symlinks are skipped |
| Mirror | Optional (`--delete`): removes files the source no longer has |
| Resume | An interrupted file continues where it stopped |

**Ignore rules.** `.gitignore`, `.git/info/exclude` and git's global excludes apply by default
(*Settings → Ignore rules*). A file or folder you pick explicitly is always sent. To send
everything once, tick *Include ignored files*, or pass `--include-ignored`.

**Destination.** A device's default download folder never overwrites: a second `photo.jpg`
arrives as `photo (2).jpg`. An explicit folder (`--to`) is updated in place.

**Shared folders.** Your own devices can browse, pull from and push into the folders you share
(*Settings → Shared Folders*, or `remotesync share`). Your home folder is shared by default.

**Collaborators** never see your files. Every file they send is an offer you accept, and you
choose where it goes. A file sent to a person is offered on all their devices; the first to
accept takes it.

## Chat

One conversation per person: **My devices** (between your own computers) and each
collaborator. Attach any file; images, video and audio play inline. Enter sends, Shift+Enter
adds a line.

| Status | Meaning |
|---|---|
| Sending | On its way |
| Sent | None of their devices is online; delivered when one is |
| Delivered | On at least one of their devices |
| Read | They opened the conversation (can be turned off under *Settings → General → Chat*) |
| Failed | Refused; can be retried |

- **History** with collaborators is copied to all your devices, with attachments up to 2 MB.
  Larger attachments are fetched from another of your devices when opened.
- **Attachments** from collaborators up to 10 MB arrive directly; larger ones are offers.
- **Deleting** messages deletes them on all your devices. The other person keeps their copy.
  *Settings → Chat history* can keep only the last year, 90 or 30 days on one device.
- From the command line: `remotesync msg @maya "text" [--file photo.jpg]`,
  `remotesync history <device>`.

## SSH and tunnels

RemoteSync carries ssh, scp, sftp, rsync and port forwarding between your devices. It doesn't
log you in: the device's own SSH server does.

SSH and tunnels are off until turned on, on the device to be reached (*Settings → Remote
Access → SSH and tunnels*):

```sh
remotesync tunnel allow on                  # SSH (port 22)
remotesync tunnel allow 5432 8000-8100      # Listening Ports (udp/53 for UDP)
remotesync tunnel allow incoming 3000       # Incoming Ports
remotesync tunnel status
```

On a command-line device, your app devices may reach any port until you set otherwise; its
capabilities apply on top. The device needs an SSH server: on macOS turn on *Remote Login*; on
Windows install *OpenSSH Server*.

**With your own ssh.** The app keeps `~/.ssh/remotesync.conf` up to date and includes it from
`~/.ssh/config`. Each device is `<device>.rs.internal`:

```sh
ssh laptop.rs.internal
rsync -a photos/ laptop.rs.internal:photos/
```

**Port forwarding** names the service, then where it appears:

```sh
remotesync forward laptop:5432 to here:5432     # laptop's database, here
remotesync forward here:3000 to laptop:3000     # your dev server, on laptop
remotesync forward laptop:udp/53 to 5353        # UDP
remotesync forward --lan laptop:80 to 8080      # reachable from this network
```

UDP is carried reliably and in order: fine for DNS, slower than native UDP under packet loss.

### rss

`rss` is a short name for the same program, installed by the packages. It needs no ssh
configuration.

```sh
rss list                                  # your devices
rss laptop                                # ssh, with your own keys and options
rss me@laptop -L 8080:localhost:80 uptime
rss cp ./photos laptop:Home/Pictures      # copy; --mirror deletes extra files
rss cp laptop:Home/report.pdf .
rss tunnel here:8080 to laptop:80
rss ls laptop:Home
rss copy-id laptop                        # install your public key
rss lab-nas@bob                           # a collaborator's device
rss auth login | logout | status
```

- A collaborator's device is always `name@sponsor`; ssh sees it as `name.sponsor.rs.internal`.
  A bare name is one of your own devices.
- `rss` finds the device's SSH server on whichever port it listens; no `-p` is needed.
- Any ssh option works except `-J` and `ProxyCommand`/`ProxyJump`.
- `rss copy-id` logs in through ssh first, then adds your key. On Windows it puts an
  administrator's key in `administrators_authorized_keys`, as sshd requires.

## Keyboard and mouse

One computer's keyboard and mouse can control your other computers, with the clipboard. In
*Settings → Keyboard and Mouse*, arrange the screens as they sit on your desk; moving the
pointer past an edge moves control to the screen there.

- The computer you last touched is in charge. **Ctrl + Shift + Alt + Super** always returns
  control to the computer the keyboard belongs to.
- Only between your own devices, on the same local network. A computer accepts control only
  with *Settings → Remote Access → Allow control from my devices* on.
- Each place gets its own arrangement (a desk), shared by its devices. A laptop can belong to
  a desk at work and one at home.
- Screens on the desk stay awake while any of its computers is in use (*Keep screens on while
  I use this desk*).
- Keys are sent as physical keys, so each computer uses its own keyboard layout.
- Scroll direction for other devices is set separately for mouse and trackpad.

| Platform | Notes |
|---|---|
| macOS | Needs *Accessibility* and *Input Monitoring* (*Settings → Keyboard and Mouse → Allow…*). Ad-hoc signed builds lose these permissions on update. |
| Windows | Can't type into programs running as administrator unless RemoteSync runs as a service (see below). |
| Wayland | Needs the input capture and remote desktop portals (GNOME 45+). Sharing is confirmed each time RemoteSync starts. A controlled Wayland computer can't take control back with its own mouse. |
| Lock screens | Windows and X11 accept typing the password from another computer. |

Trackpad gestures stay on the computer where they are made. Windows handles three-finger
gestures itself; set them to *Nothing* to stop that.

## Presence

| Status | Meaning |
|---|---|
| Active | In use |
| Away | Idle for your away time (*Settings → Account → Away after*; 5 minutes by default) |
| Sleeping | Asleep; it told your other devices before sleeping |
| Offline | Not connected |
| Online | A command-line device, connected |

Collaborators see you as Active if any of your devices is.

## Running in the background

| Setting | Platforms | Effect |
|---|---|---|
| Start at login | All | Starts in the tray (*Settings → General → Startup*, or `remotesync autostart on`) |
| Keep running when signed out | Linux, Windows | Runs from boot as a system service, as you. Asks for an administrator once. |
| Keep running in the background | macOS | Runs from login as a launchd agent, whether the app is open or not |

With the service running, the app and commands become its front ends. On Windows the service
also lets keyboard and mouse sharing reach administrator windows and UAC prompts.

Closing the window hides it to the tray. For a headless computer, `remotesync daemon` runs
without a window; `remotesync prompts`, `accept` and `reject` answer incoming offers.

## Command line

The app's binary is also the command line (`remotesync --help`). With the app or daemon running,
commands use its connections; otherwise they run on their own.

- **`remotesync tui`**: devices, transfers, offers and chats in the terminal.
- **macOS**: *Settings → General → Command line* puts `remotesync` on your PATH.
- **Man pages and completions** are installed by the Linux packages. Elsewhere:
  `source <(remotesync completions zsh)` (bash, zsh, fish, PowerShell).

## Platform notes

| | |
|---|---|
| Files | Configuration, identity and logs are in the OS config folder (`remotesync id` shows where). `REMOTESYNC_HOME` runs a separate instance. |
| Logs | `remotesync.log`, rotated at 4 MB. `RUST_LOG=debug` adds detail. |
| Firewall | Port 47831, TCP and UDP, for direct connections on the local network |
| No mDNS | `remotesync daemon --no-advertise`, or `REMOTESYNC_NO_ADVERTISE=1` |
| macOS | The file manager entry is under *Quick Actions*. Local Network access is needed for discovery. |
| Windows | The Explorer entry is under *Show more options* on Windows 11 |
| Linux | The tray needs StatusNotifierItem (on GNOME, the AppIndicator extension). Thunar: add a custom action running `remotesync send %F`. |
| Avatars | Profile pictures load from `avatars.githubusercontent.com`, so GitHub sees those requests |

**Notifications.** Messages, offers, new devices, requests and finished transfers notify
natively when the window isn't in front. Clicking one opens it.
