# RemoteSync

AirDrop-style file sending, rsync-style folder sync and chat between your own machines and
with the people you work with, on Windows, macOS and Linux, wherever they are. It works like
Parsec: sign in on a machine and it's one of your devices; your devices find each other
through home routers, carrier-grade NAT and university or lab networks, with no ports to
forward and no addresses to type. They connect directly where the networks allow, through
your own relay otherwise.

RemoteSync is a fork of [FileSync](https://github.com/sunipkm/filesync) by the same author:
it keeps FileSync's transfers, sync and chat, and replaces pairing with accounts, a
self-hosted coordination server, hole punching and a relay. It installs and runs next to
FileSync without sharing anything with it (its own port, data folder, identifiers and
mDNS name). The two apps' protocols are separate.

- **Your devices**: every machine signed in to your account. Browse and pull from their
  shared folders, push into them, mirror folders, and chat with yourself across them.
- **Collaborators**: add people by GitHub username; once they accept, you can chat and send
  each other files. A message or file goes to the person: every device of theirs that's
  online is asked, and the first to accept takes it.
- **Send**: drop files or folders on the window, use the tray menu, or right-click
  **Send with RemoteSync** in Explorer / Finder / Nautilus / Dolphin / Nemo / Caja.
- **Chat history on all your devices**: conversations with collaborators, with photos and
  attachments up to 2 MB, are copied to your other devices; larger attachments are fetched
  from another of your devices when you open them there.
- **Works on the LAN without the server**: once signed in, your devices keep finding each
  other over mDNS while the server is unreachable.
- **Terminal client**: `remotesync-cli`, the same engine without a window, for servers, NAS
  boxes and SSH sessions.

## Accounts and devices

The app opens to a sign-in screen: enter your server (e.g. `https://sync.example.org`)
and **Sign in with GitHub** (or `remotesync login <server>`). The server may be limited to
the members of a GitHub organisation.

- **Signing in makes it one of your devices.** There's nothing to approve. Your other
  devices show a notice (*New device "…" signed in to your account*) with a **Remove**
  button, in case it isn't yours.
- **Collaborators.** *Devices → Add Collaborator* (or `remotesync account add <login>`)
  asks someone to collaborate; it shows on their devices until they accept or decline
  (`remotesync account answer <login> [--decline]`). Collaborators can chat with you and
  offer you files; they can't see your files. *Remove Collaborator* (or `account drop`)
  ends it for both. *Block* (or `account block <login>`) also drops their requests from then
  on, without telling them; unblock under *Blocked* (or `account unblock`). The server's
  admins (tagged by its administrator) carry an *admin* badge, are listed under *Settings →
  Account → Server Admins*, and can't be blocked.
- **Removing a device** (*⋯ → Remove from Account* on any of your devices, or
  `remotesync account remove <name>`) ends its session, cuts it off the relay at once, and
  your other devices drop it.
- **Signing out** removes this device from the account here and forgets your devices and
  collaborators.

### How connections are made

For each operation RemoteSync tries, in order:

1. **LAN**: a device seen over mDNS, over RemoteSync's own QUIC (TCP fallback). This works
   without the server, for devices this one already knows.
2. **Punched**: a direct path of RemoteSync's own, for networks iroh's can't cross: some drop
   QUIC on every port (campus networks do), and some routers change the public port for every
   destination. Its packets are scrambled so nothing looks like QUIC. Each device learns its
   public address, and whether its router keeps ports, from the server's address responder;
   both swap offers through the server and punch at once. When one router changes ports, that
   side opens 256 sockets towards the other, which sends to random ports until one meets (as
   Tailscale does). The connection is kept for the device's next operations. Only when both
   routers change ports does this fail.
3. **Direct**: hole-punched QUIC between the two devices, through [iroh](https://iroh.computer).
   Each device learns its public address from the server's address discovery, the server
   introduces both sides at the same moment, and iroh punches through the NATs.
4. **Relay**: when no direct path forms (e.g. both sides behind carrier-grade NAT, or UDP
   blocked), traffic goes through your relay over HTTPS. A relayed connection moves to a
   direct path by itself if one forms later.

Every transfer shows its path (*QUIC*, *TCP*, *punched*, *direct* or *relay*) in Transfers, live; the log
records each change (`connection to 3FA9-1C07: relay → direct (203.0.113.7:41641) after 1.8 s`).
**Speed** (on each of your devices' page), or `remotesync speedtest <device> [--mb N]` (`rss
speedtest`), measures latency with nothing going on, then upload and download speed (10 MB each way
unless changed) with the latency while each runs, over the path transfers take.
`remotesync probe <device>` measures a connection: time to connect, path, time until it went
direct, and throughput second by second.

Each device shows how it's reached: **Local** (a private address: this network, or a VPN both
devices are on), **Internet** (a direct path across the internet) or **Relay** (through the
server, in amber: slower). **Test** (on each of your devices) tries the
ways in that order and shows the first that works. The internet ways are tried only when the
device is online (connected to the server). It takes at most 20 seconds, the app stays usable
meanwhile, and a device can be tested once a minute.

### Terminal-only devices

`remotesync-cli` has every command except the window. It can't sign in through a browser on
the device itself, so either:

- open the link it prints on any other device's browser: `remotesync-cli login <server>`;
- enter a code on GitHub, on any device: `remotesync-cli login <server> --code`;
- use a GitHub token: `rss auth login --with-token < token`; or
- use an **enrollment key**. On one of your devices, *Devices → Add a CLI Device…* (or
  `remotesync account key create lab-nas01 [--hours N]`), then on the terminal device:
  `remotesync-cli login <server> --key rsk_…` (or set `REMOTESYNC_ENROLL_KEY`).

  Each key signs in one device: the first to use it spends it, and any other is refused. Your
  device makes the key and sends the server only a hash of it, so it exists only where it's
  shown: once, for ten minutes, never written to disk. A key needs a name of at least 6
  characters, unique among your keys; it expires after 1 hour to 30 days, or never (until used
  or revoked). Keys are listed by name and **fingerprint** (`1F2E-3D4C`, the part after `rsk_`)
  so you can tell which one to revoke: in Settings, or `remotesync account key list` /
  `revoke <fingerprint>`.

Keep it reachable from boot with `remotesync service on` (Linux: a systemd service for you, as
below; `off` and `status` too), or install it on a Linux computer with no desktop as a service
that runs from boot (the CLI binary, checked against its SHA-256, and a
systemd unit for you; no package, no GUI libraries):

```sh
curl -fsSL https://<server>/install | sh -s -- --cli               # again to update
curl -fsSL https://<server>/install | sh -s -- --cli --uninstall
```

Or install the package from a release, for Debian 12 and 13 and Ubuntu 22.04 and later
(`remotesync-cli_<version>_amd64.deb` or `_arm64.deb`):

```sh
sudo apt install ./remotesync-cli_<version>_arm64.deb
sudo systemctl enable --now remotesync@$USER                      # from boot
```

It can't be installed alongside the app's package: the app has the same command line.

### Roles: senders and receivers

A key also sets what the device it signs in may do with files (`--role`, or *Role* in Settings):

| Role | Gives files out (offers, pushes, its shares browsed or pulled) | Takes files in (offers, pushes, pulls) |
|---|---|---|
| `both` (the default; every browser sign-in) | yes | yes |
| `sender`, e.g. an instrument | yes | no |
| `receiver`, e.g. a data store | no | yes |

The server records the role with the device and lists it to the account's devices and
collaborators. Both ends hold to it: the device keeps to its own, and every other device
refuses what the role rules out, going by the server's list (never by what the device
claims). So a sender can push into a receiver, but nothing can be pushed into a sender, and
nothing can be browsed or pulled from a receiver. Signing in again with another key changes
the role. Only devices that both send and receive can create keys.

### Service accounts

For machines that aren't anyone's (instruments, a NAS at another site), the server's
administrator can create a **service account**: no GitHub, its devices sign in only with keys
the administrator makes (`remotesync-server service` and `key create`, see
[docs/SERVER.md](docs/SERVER.md#service-accounts-and-keys)). Its devices are each other's own
devices, so they reach each other through the server and its relay from any site.

### Embedding the engine (e.g. nasd)

A program can embed the engine (`remotesync-core`) instead of running `remotesync-cli`. It
then gets sign-in, the account's device list, roles, LAN/hole-punched/relay paths and resumable
transfers:

```rust
let node = Node::new(home, tokio::runtime::Handle::current())?;
node.start_server().await?;
node.sign_in_with("https://sync.example.org", Some(enroll_key))?;  // once
node.set_transfer_hook(|e| index(e.peer_id, e.received, e.ended_ms)); // files that arrived
node.register_service("nasd.ingest/1", Flow::Receive, Who::Own, |c| handle(c.stream));
let s = node.open_service(&nas_id, "nasd.ingest/1", Flow::Send).await?; // other side
```

- **Services** are the host's own protocol over RemoteSync's authenticated connections. The
  name carries the service's own version, independent of RemoteSync's.
- `Flow` says which way the data goes; both devices' roles are checked against it.
- `Who` says whether collaborators' devices may use the service, or only the account's own.
- `set_prompt_hook` answers incoming offers without a person.

The window is laid out like Telegram Desktop's. On the left, the list of the tab chosen in the
bubble at its foot: **Chats**, **People**, **Devices**, **Transfers** and **Settings**. On the
right, what's open: a conversation, a device, a transfer or a settings page. ⓘ shows who a chat is
with, their devices (with **Test**) and the files shared in it: as a third column when the window
is wide enough, else over it. Below 640 px wide the window shows one column at a time, with ←;
it can shrink to 380 px. Drag the list's edge to resize it, or all the way in for pictures only
(the tabs then fold into one button). The window remembers its size and place.

The theme follows the system's light or dark appearance, or the one chosen in *Settings →
General*, with an accent colour of your choice. The app's icon takes the accent too: the
tray and window everywhere, the Start menu, desktop and taskbar shortcuts on Windows, and the
Dock while the app runs on macOS. People are
shown with their GitHub profile pictures, which the app loads straight from GitHub
(`avatars.githubusercontent.com`, by account ID); GitHub sees those requests. Service accounts,
and anyone whose picture can't be loaded, get their initial instead.

## Chat

One conversation per person: **My devices** (notes and files between your own machines) and
each collaborator. My devices is always at the top of the list; pin others under it with
right-click → *Pin to Top* (or ⓘ → *Pin*). Text (URLs become clickable links) and attachments of any kind: images
show inline (click to enlarge), videos and audio play inline, and documents appear as cards
with **Open** and **Show in Folder**. Drop files on a conversation, or use the paperclip, to
attach them. Enter sends; Shift+Enter starts a new line.

- A message to a person goes to each of their devices that's reachable, and is retried on the
  others when they're back. Its status: **Sending** (clock), **Sent** (one check: no device of
  theirs is online; it goes automatically when one is), **Delivered** (two checks: on one of
  their devices), **Read** (two blue checks: they opened the conversation), or **Failed** (the
  device refused it; Retry). Read receipts can be turned off in *Settings → General → Chat*;
  then the people you chat with don't see when you've read their messages.
- A collaborator's attachments up to 10 MB arrive directly so photos show inline; larger ones
  wait as offers. Any of your devices can accept one: the first to do so downloads it, and
  the offer ends on the others.
- **Your devices share the history** of conversations with collaborators: each message is
  copied to your other devices once it's sent, received, accepted or declined, with its
  attachment if it's 2 MB or less. A device that was off catches up the next time it reaches
  another of yours (about once a minute), in pages of 2,000 messages compressed with deflate
  (about a quarter of the size), from where it left off. A larger attachment shows **Get from your other
  device**, which fetches it from one that has it.
- **Deleting** a message, a whole chat, or the messages *older than* a week/month/3 months/year
  or *between two dates* (*Delete Messages…* in the conversation's menu) deletes them on all
  your devices: right away on those that are on, and on the others at their next catch-up; a
  kept record of each deletion stops copies from bringing them back. The other person's copy
  stays on their devices. *Settings → Chat history* can also keep only the last year, 90 or
  30 days on a device (that device only).
- History is stored in the app's config folder, in `chat/chat.redb` (redb: pure Rust,
  crash-safe; each message saved as it changes); attachments in `chat/media/`. Sent
  attachments stay where they are.
- From the command line: `remotesync msg @maya "text" [--file photo.jpg]`, `remotesync msg me
  "note to my devices"`, and `remotesync history <device>`.

## Keyboard and mouse

One computer's keyboard and mouse can work your other devices, as with Deskflow (formerly
Synergy). In *Settings → Keyboard and Mouse*, arrange your devices' screens around this one the
way your system's display settings arrange monitors: each is its screen's size, dragged (mouse
or touch) to where it sits on your desk, and lands flush against another. Moving the pointer past
an edge where another screen touches yours takes the keyboard and mouse there, at the same point,
on to any screen touching that one, and back. Text you copied comes along.

The computer you last touched is in charge. While another computer's keyboard and mouse are on
it, its own don't cross its edges; moving its own mouse takes it back: the other computer lets go,
and its pointer reappears just inside the edge it left by.

**Screens stay on while you use the desk**: working on one device, you may be reading another's
screen, so while any device at the desk is in use (used within your away time, or input crosses
between them), the others keep their displays on, and a display gone dark wakes as the pointer
arrives. *Settings → Keyboard and
Mouse → Keep screens on while I use this desk* turns it off for a device. A MacBook with its lid
closed still sleeps.

**Ctrl + Shift + Alt + Super** (the Windows or Command key) held together always brings your
keyboard and mouse back to the computer they belong to, whatever the other one does. Windows and X11 lock screens
take input from the other computer, so you can type the password from there. On Wayland, a
computer with one monitor does too: input arrives through a virtual keyboard and pointer, which
the package allows for whoever is signed in (as Sunshine's does). Otherwise a Wayland computer
whose screen locks while it's being used from another sends the keyboard and mouse back, and
refuses them while locked (on COSMIC, for 15 seconds after it locks; then the keys above).

- Each place you use your devices together gets its own arrangement (a desk): a laptop can sit
  with the desktop at work and with the one at home. The desk in use is the one whose devices
  are reachable directly; arranging a device that's in no desk, where none is in use, starts a
  new one. Only devices on the same network (or linked directly) can be added.
- A desk is shared by its devices: arrange it on any of them, and each sees the others around
  it the same way (the latest change wins).
- Computers with several monitors show them as their systems have them laid out, and move as
  one piece. The pointer leaves through any monitor edge with nothing of its own computer
  beyond, so a device can sit beside one monitor or in the gap below a shorter one.
- Only between your own devices, never a collaborator's, and only over direct connections
  on a local network (*Local*: the same network, or a VPN both are on), never across the
  internet or through the relay.
- A device takes input from your others only with *Settings → Remote Access → Allow control
  from my devices* turned on.
- Keys go as physical keys, so each computer types with its own keyboard layout.
- *Natural scrolling on other devices* sets the scroll direction for the devices this keyboard
  and mouse are working, separately for a mouse and a trackpad, whatever this computer uses for
  itself. (On X11 and Windows, trackpad scrolling counts as mouse: they don't say which it is.)
- macOS asks for *Accessibility* (to type and move the pointer) and *Input Monitoring* (to lend
  its keyboard and mouse): *Settings → Keyboard and Mouse → Allow…*.
- Wayland works through the desktop's portals (GNOME 45 or later; any desktop with the input
  capture and remote desktop portals). Being controlled needs remote desktop access, asked once
  (*Allow…*). Sharing this keyboard and mouse asks each time RemoteSync starts (the portal can't
  remember it), and again when the arrangement changes.
  Wayland doesn't tell a program where the pointer is, so on a Wayland computer being controlled,
  touching its own mouse doesn't take it back: move the other computer's pointer back instead.
- Windows can't type into a program running as administrator, or on the lock screen.
- Trackpad gestures (three- and four-finger swipes, pinches) stay where they're made: they
  aren't sent to other devices. macOS's are held back while its keyboard and mouse are elsewhere;
  Windows handles its own before any program sees them, so a Windows laptop working another
  device still switches desktops on a three-finger swipe. To stop that, set *Settings →
  Bluetooth & devices → Touchpad → Three-finger gestures* to *Nothing*.

**Active, away, offline.** Your devices show **Active** while someone uses them (typing, the
mouse, another computer's keyboard and mouse on it, or a video keeping the screen on) and
**Away** once no one has for your away time (*Settings → Account → Away after*, 5 minutes unless
changed; it's your account's, for all your devices). Your collaborators see you **Active** if any
of your devices is, **Away** if they're online but idle, **Offline** if none is online.
Terminal-only devices are just **Online**.

**Sleep.** A computer going to sleep tells your other devices first (macOS, Windows and Linux),
so they show it **Sleeping** rather than online, don't hand it the keyboard and mouse, and don't
wait on connections to it; input on it goes back where it came from. Brief wakes for the network
(a Mac's "dark wakes" with the lid closed) don't count as awake. Separately, a computer handed the
keyboard and mouse answers at once; if it doesn't (asleep, gone), input comes straight back and
its edges are left alone for a few seconds.

## SSH and port forwarding

RemoteSync can carry ssh, scp, sftp and rsync, and forward ports between your devices: over the
LAN, a direct connection or the relay, end to end encrypted either way. RemoteSync doesn't log
you in: the other device's own `sshd` does, as usual.

On the device to reach, turn it on: *Settings → Remote Access → SSH and tunnels*, or

```sh
remotesync tunnel allow on        # your other devices may reach port 22 here
remotesync tunnel allow 5432 8000-8100   # listening ports: they connect to these (udp/53 for UDP; any)
remotesync tunnel allow incoming 3000    # incoming ports: they attach their own services here
remotesync tunnel status
```

It's off on every device until turned on there, for your own devices only, and reaches only that
device's own localhost. A terminal-only device (`remotesync-cli`: a server, NAS or Pi) is the
exception: there your app devices may reach any of its ports by default (so `rss nas` and
forwards to its services work from your laptop), not your other terminal-only devices, until you
set it either way there (`remotesync tunnel allow on|off`). Listening there (`forward here:3000 to
nas:3000`) still needs `remotesync tunnel allow incoming 3000` on it. The device needs an ssh server: Linux usually has one; on a Mac, turn on
*Remote Login*; Windows has an optional *OpenSSH Server*.

On the device you work from:

```sh
remotesync ssh-config             # adds `Host <device>.rs.internal` for each of your devices
ssh dragonfly.rs.internal         # then ssh, scp, sftp, rsync, git, VS Code Remote as usual
rsync -a photos/ dragonfly.rs.internal:photos/
```

The app or daemon writes `~/.ssh/remotesync.conf` and includes it from `~/.ssh/config` (once, at
the top), and rewrites it when your devices change: one joins, leaves, is renamed, or its key is
revoked. (`ssh-config`, or *Settings → Network → SSH entries → Set up*, does it at once.) A
`remotesync.conf` you wrote yourself is left alone. Each entry runs
`remotesync tunnel <device> %p` as ssh's `ProxyCommand`.

Port forwarding reads as a sentence: the service at one end, shown at the other.

```sh
remotesync forward dragonfly:5432 to here:5432    # dragonfly's database, here
remotesync forward here:3000 to dragonfly:3000    # your dev server, on dragonfly
remotesync forward dragonfly:udp/53 to 5353       # UDP; a bare port is here
remotesync forward --lan dragonfly:80 to 8080     # listen on this network, not only localhost
```

Several at once (`a:1 to 1 b:2 to 2`); they run until Ctrl+C. With the app or `remotesync daemon`
running, tunnels and forwards use its connections; without, the command connects by itself. UDP
travels inside RemoteSync's connections, reliably and in order: fine for DNS and most tools, but a
lost packet delays the ones after it.

### rss, the RemoteSync shell

`rss` is the same program under a short name, for working in a terminal: the packages,
`install.sh --cli` and the macOS command-line install add it, with completions and man pages
(`remotesync rss …` works too). On Windows the installer adds `rss.exe` (the terminal build: the
app itself is a GUI program, which terminals don't wait for) and puts it on your PATH, with
completions in PowerShell when it runs scripts (`Get-ExecutionPolicy` is RemoteSigned; Windows'
default, Restricted, runs none). It needs no ssh config entries.

```sh
rss list                              # your devices
rss dragonfly                         # ssh, with your own ssh, keys and options
rss me@dragonfly -L 8080:localhost:80 uptime
rss cp ./photos dragonfly:Home/Pictures   # copy there (only what changed moves)
rss cp dragonfly:Home/report.pdf .        # or back; --mirror deletes what the source lacks
rss tunnel here:8080 to dragonfly:80      # same rules as `remotesync forward`
rss ls dragonfly:Home
rss copy-id dragonfly                 # your ssh public key into its authorized_keys
rss lab-nas@bob                       # a collaborator's device: name@sponsor
rss auth login | logout | status
```

Port 22 means the device's ssh server wherever it listens: when nothing answers on 22 there,
the device tries the ports its own sshd configuration names (`Port`, `ListenAddress`, included
files), so `rss DEVICE` needs no `-p` (an explicit `-p 2222` is taken as it is). A device with no
ssh server says so, and how to turn one on.

A collaborator's device is always written `name@sponsor` (theirs may share a name with yours),
in every command; ssh sees it as `name.sponsor.rs.internal`. A bare name is one of your own
devices. Command-line devices' names are unique on their account.

`rss DEVICE …` runs `ssh` with RemoteSync as its `ProxyCommand` (and `DEVICE.rs.internal` as the
host key name, shared with `ssh-config`'s entries). Any ssh option works, before or after the
device, except `-J` and a `ProxyCommand`/`ProxyJump` of your own: RemoteSync is the route. If
ssh isn't installed, rss says how to install it.

`rss copy-id DEVICE` is ssh-copy-id through RemoteSync, and works towards Windows too: ssh logs in
first, as usual (your password, or a key the device already takes), then adds your public key
(`-i FILE`, else `~/.ssh/id_ed25519.pub`). On Windows, an administrator's key goes to
`C:\ProgramData\ssh\administrators_authorized_keys` (where Windows' sshd looks for it) with the
permissions sshd requires; anyone else's to `.ssh\authorized_keys`. rss is a shortcut onto ssh: it
never gets around ssh's own login.

`rss auth login` asks how to sign in: a code to enter on GitHub (in a browser on any device), a
GitHub token (needs `read:user`, and `read:org` if the server limits sign-in to an organization;
`--with-token` reads it from stdin), or an enrollment key (`--key rsk_…`). With an organization
set, the server keeps the token to recheck membership hourly, as it does a browser sign-in's, so
it takes only a classic token with no scope beyond `read:user` and `read:org`.

A device signed in with a code or a token **waits for approval** on one of your devices (unless
it's your first): *Devices → Waiting to join → Approve*, or `remotesync account approve NAME`.
A code can be phished ("enter this code on GitHub to see my files") and a leaked token would
do, so approve only a device you just signed in yourself.

## How syncing works

Every transfer works like `rsync -a src… dest/`:

| Step | What happens |
|---|---|
| Quick check | Files with the same size and mtime on the receiver are skipped. |
| Delta (≤ 128 MB) | Rolling-checksum rsync delta: only changed regions cross the wire, even after insertions. |
| Blocks (> 128 MB) | Per-block BLAKE3 comparison, streamed in constant memory. |
| Verify | Every file is checked against the sender's BLAKE3 hash before it's atomically renamed into place. |
| Metadata | Mtimes and Unix permission bits are preserved. Symlinks are skipped. |
| Mirror | Optional `--delete` (the "Mirror" checkbox) removes receiver files the source no longer has, scoped to the transferred folders. |
| Ignore rules | `.gitignore` files (in the sent folders and their parents), `.git/info/exclude` and git's global excludes are applied, like `rsync --filter=':- .gitignore'`. Ignored files aren't sent, and Mirror never deletes ignored files at the destination. |
| Resume | An interrupted file is kept as a hidden `.name.remotesync-partial` and continued from there; finished files are skipped by the quick check. |

**Ignore rules** are on by default (*Settings → Ignore rules*). Hidden files are sent
unless a rule ignores them; a folder or file you pick explicitly is always sent. To copy
everything for one transfer, tick *Include ignored files* (Send dialog) or *Include ignored*
(Browse), or pass `--include-ignored` to `push`/`pull`: the ignored files are then sent too,
and Mirror deletes ignored files at the destination as well, giving an exact copy.

Sending into a device's *default* download folder never overwrites: a second `photo.jpg`
arrives as `photo (2).jpg`. Sending to an explicit folder updates it in place, like rsync.
Resending the same items after an interruption continues the earlier copy (`photo (2)`)
instead of starting another one, and stops a receive that's still hanging on a dead connection.

## Transport

Connections use **QUIC** (UDP) first and fall back to **TCP** when UDP doesn't get through.
Both carry the same TLS 1.3 identity and protocol. A QUIC attempt that hasn't completed its
handshake within 2.5 s falls back to TCP, and that address uses TCP only for the next 10 minutes.
*Settings → Network → Transport* can force either one. "TCP only" applies whichever side
connects: such a device refuses incoming QUIC, and the other side switches to TCP at once.
Each transfer shows which transport it used.

QUIC is tuned for fast, lossy links like Wi-Fi: 8 MB UDP socket buffers (OS defaults are
768 KB/9 KB on macOS and 64 KB on Windows, small enough that bursts get dropped) and BBR
congestion control, which paces by measured bandwidth instead of treating every lost packet
as congestion. The log records the buffer sizes the OS actually granted. For comparisons,
`REMOTESYNC_CC=cubic` (the sender's setting counts), `REMOTESYNC_UDPBUF=<bytes>` and
`REMOTESYNC_MTU=<bytes>` override these when RemoteSync is started from a terminal.

QUIC recovers from packet loss without TCP's head-of-line stalls and survives network changes
(e.g. Wi-Fi roaming). It costs more CPU per byte, though. On loopback on an Apple-silicon Mac,
a 1 GB transfer measured about 260 MB/s over QUIC and about 1.1 GB/s over TCP. That is still
above gigabit Ethernet and Wi-Fi speeds, but on 10 GbE links choose TCP.

Connections through the account (direct or relayed, see above) run on iroh's QUIC stack (noq,
a fork of quinn) with the same window sizes, BBR (noq's experimental Bbr3) and
`REMOTESYNC_CC`/`REMOTESYNC_MTU` overrides. iroh doesn't let applications size its UDP socket
buffers, which is one reason the LAN keeps RemoteSync's own stack. `REMOTESYNC_RELAY_ONLY=1`
disables direct paths, for measuring the relay.

Cancelling a transfer tells the other side ("Cancelled by …"). A peer that disappears
(crash, sleep, cable pulled) is reported as "Connection lost": within about 12 s over QUIC,
which has no FIN/RST and relies on keep-alives and an idle timeout, and within about 30 s
over TCP, through keepalive probes.

## Trust model: what the server can and can't do

The coordination server and relay are yours (self-hosted; no third-party services, not even
iroh's public relays). Like Parsec, RemoteSync trusts its server and your GitHub account to
say which devices are yours:

- **Encryption is end to end.** Devices talk TLS 1.3 with mutual authentication by their own
  keys, over every path: LAN, direct and relay. The relay carries ciphertext only; the server
  never sees files, chat or keys.
- **Who is who comes from the server.** Every device signed in to your account is one of
  yours, with full access to your shared folders; collaborators' devices get chat and file
  offers only. So **anyone who controls your GitHub account, or the server, can add a device
  to your account** and reach your shared folders. That's the price of signing in being
  enough. Your devices announce every new device, and you can remove it at once; limiting
  sign-in to a GitHub organisation and using 2FA on GitHub keep the door narrow.
- **Pinning.** Each device's certificate is checked against the one the account lists for it
  on every connection (LAN included), so another device can't pass for it.
- **Sessions are per device and revocable.** Removing a device ends its session and its
  relay access immediately. With an organisation configured, membership is checked at every
  sign-in and re-checked every few hours; leaving the organisation ends all sessions.
- **Identity mapping.** Each device has one Ed25519 key. Its self-signed certificate (whose
  BLAKE3 hash is the device ID) carries that key, and the same key is the device's iroh
  endpoint ID; over iroh both sides exchange certificates and check them against the key
  iroh authenticated.

What a malicious server operator *can* do: refuse service; see which devices talk to which,
when, and from which addresses; add devices to any account (see above); and change what
command-line devices allow, as it signs their capabilities. The relay admits
only signed-in devices, but it authorises devices, not pairs: two signed-in devices of
accounts that don't collaborate could send each other packets through it, which each
refuses at the handshake. See [docs/DESIGN.md](docs/DESIGN.md) for the details.

## Security model

RemoteSync is peer-to-peer messaging with a central directory, not a network. Devices don't
get addresses that anything can be sent to. A device acts only on the messages it has a
handler for (a file, a chat message, a share's listing), and each handler checks who is
asking and what they may do. A mistake in one handler exposes only what that handler does,
never the whole machine. A VPN like WireGuard or Tailscale reaches every port, so one wrong
rule there exposes them all.

There are two exceptions:

- **Tunnels and SSH** connect a stream to a port on a device's localhost, and from there the
  program behind the port is in charge. They are off by default and allowed port by port, SSH
  relies on sshd's own sign-in, and open tunnels close as soon as the rules change.
- **The server is the directory.** File transfers and chat go directly between devices,
  end to end, through the relay too. But the server says which devices are whose and signs
  what managed devices allow, so whoever controls it can add devices and change those rules
  (see [Trust model](#trust-model-what-the-server-can-and-cant-do)).

What each device enforces:

- Each device has a self-signed certificate created on first run. Its BLAKE3 fingerprint is
  the device ID. All traffic is TLS 1.3 with mutual authentication.
- **Your devices** can browse, search and pull from your **shared folders**, push into
  writable ones and mirror (`--delete`). By default your home folder is shared and writable;
  change this under *Settings → Shared Folders*.
- **Collaborators** can chat with you and send you files, but can't see your files. Every
  transfer from them is an offer you accept, and you choose where it goes; they never delete
  anything.
- Anyone else is refused, by each device, whatever the other side claims: what another
  device may do is decided by this device's own record of it.
- Remote paths are validated: no `..`, absolute paths or drive prefixes, and no traversal
  through symlinks.

## Using it

Run `remotesync` to open the window. Closing the window hides it to the tray, so the
device keeps receiving files.

Everything is also available from the CLI:

```sh
remotesync devices                          # your devices and collaborators'
remotesync push laptop ./photos             # to one of your devices (its download folder)
remotesync push laptop ./site --to Home/www --delete   # mirror into a folder
remotesync push @maya ./draft.pdf           # to a collaborator: first device to accept
remotesync ls laptop Home/Documents
remotesync pull laptop Home/Documents/thesis --to ~/work
remotesync share add Projects ~/Projects [--read-only]
remotesync integrate install                # "Send with RemoteSync" context menu
```

Account commands:

```sh
remotesync login https://sync.example.org   # prints a link to open in any browser
remotesync account                          # who you are, devices, collaborators, keys
remotesync account add octocat              # ask someone to collaborate
remotesync account answer octocat [--decline]
remotesync account remove old-laptop        # take a device off your account
remotesync account key create lab-nas01 --role receiver   # key for a terminal device
remotesync probe laptop --mb 200            # path and throughput through the account
remotesync logout
```

With the app or `remotesync daemon` running, commands run there (its connections, its
transfers; paths are still the terminal's, and Ctrl+C still cancels). Otherwise the command
runs on its own, as this device, for as long as it takes.

**`remotesync tui`** (or `remotesync-cli tui`) shows your running RemoteSync in the terminal,
for a computer without a desktop or over SSH: **Devices** (browse one, pick files with Space and
get them with `p`, send with `s`, message with `m`), **Transfers** (cancel, resume, clear),
**Offers** (accept, accept into another folder, or turn down) and **Chats** (type to send;
`/file PATH`, `/accept`, `/decline`). Tabs are `1`–`4`; arrows or `j`/`k` move; `q` quits. The
mouse works too: click a tab or a row, double-click to open, scroll to move, right-click to go
back. If
RemoteSync isn't running, it offers to start `remotesync daemon` in the background.

**macOS**: the command line lives inside the app; Settings → General → *Command line* (or
`/Applications/RemoteSync.app/Contents/MacOS/remotesync integrate cli`) puts `remotesync` on the
PATH with its zsh/bash/fish completions and man pages (links under `/usr/local`, one
administrator prompt; the app keeps the pages and completions up to date).

**Man pages and shell completions**: the `.deb` and `.rpm` (and `install.sh --cli`) install a
page per command (`man remotesync`, `man remotesync-push`, …) and completions for bash, zsh and
fish. Elsewhere, load them from the program itself: `source <(remotesync completions zsh)` (or
`bash`; fish: `remotesync completions fish | source`; PowerShell: `remotesync completions
powershell | Out-String | Invoke-Expression`). `remotesync-server` has the same.

For a headless server, run `remotesync daemon [--port N]` (or `remotesync-cli daemon`). Offers
from collaborators are printed to its stderr; answer them with `remotesync prompts`, then
`remotesync accept <id> [--to DIR]` or `remotesync reject <id>`.

**Keep running when signed out** (Linux and Windows, Settings → General): RemoteSync runs from
startup for you, as your user with your files, so syncing, chat and transfers work before you
sign in. Turning it on asks for an administrator once. The app is then the service's window: it
shows and controls the same RemoteSync. On Linux it's `remotesync@<you>.service`, and the app
hands it your desktop session as you sign in, for keyboard and mouse sharing. On Windows it's a
scheduled task for you plus the `RemoteSync` service, whose console agent does the keyboard and
mouse there, so they also work with administrator windows and UAC prompts. The app also becomes such a
window whenever it finds a `remotesync daemon` of yours already running.

**Keep running in the background** (macOS, Settings → General): RemoteSync runs from login whether
or not the app is open, so `rss`, the command line, chat and transfers always have it to talk to.
It's a launchd agent inside the app (no installer, no administrator), listed under System Settings
→ General → Login Items; macOS may ask you to allow it there once. The app is its window, as on
Linux. When the app is updated, it restarts the agent on the new version. Not while you're signed
out: keyboard and mouse sharing needs your login session. With the app quit, the agent opens it in the menu bar when something needs you (a device
asking to join, an incoming offer).

**macOS privacy folders.** Commands and front ends ask the running RemoteSync to read or write
local paths; on macOS each request carries proof that the asker could read those paths itself, so
RemoteSync's own permission for Desktop, Documents, Downloads and the like isn't lent to other
programs. Your terminal may ask once for that permission. Commands started through LaunchServices
(`open --args …`) are refused.

The default port is **47831, TCP and UDP**, for the LAN path: allow both through the firewall
on machines that should be reached directly on the LAN. Config and identity live in the OS
config directory (`remotesync id` shows where). Set `REMOTESYNC_HOME` to run several
independent instances on one machine.

## Notifications

When the window isn't in front, chat messages, new devices on your account, collaboration
requests, incoming file offers, and finished or
stopped transfers appear as native notifications: Notification Center on macOS, toasts on Windows,
and the desktop's notification daemon on Linux. Clicking one opens the matching chat, the Transfers
tab, or the pending request. While the window is in front, in-app pop-ups are used instead. macOS
asks for permission on first launch and needs the app bundle (`npm run tauri dev` uses in-app pop-ups
only). An ad-hoc signed build may be refused permission by macOS; it then falls back to Dock bouncing
and in-app pop-ups.

## Platform notes

- **macOS**: the context-menu entry is a Finder Quick Action (right-click → Quick
  Actions). The first launch asks for Local Network access, which discovery needs. While a
  transfer runs, RemoteSync opts out of App Nap and idle sleep, so a hidden or tray-only window
  doesn't slow it down.
- **Windows**: the installer adds a Start Menu entry and registers the Explorer verb. On Windows 11 the verb is under "Show more options".
- **Linux**: the binary registers its own `.desktop` entry and icons on first launch.
  The tray uses the StatusNotifierItem protocol, so plain GNOME needs the AppIndicator
  extension; otherwise turn off *close to tray*. Thunar keeps custom actions in a
  shared `uca.xml`, so add one by hand with the command `remotesync send %F`.
- **Start at login** (*Settings → General → Startup*, or `remotesync autostart on|off|status`)
  starts RemoteSync in the tray without its window. macOS registers the app itself as a
  login item (System Settings → General → Login Items → Open at Login, with its icon). Windows uses the per-user `Run` registry key, Linux
  `~/.config/autostart/remotesync.desktop`. Uninstalling on Windows removes it.
- **Staying off the network**: `remotesync daemon --no-advertise`, or `REMOTESYNC_NO_ADVERTISE=1`
  for any mode, skips the mDNS announcement. The instance doesn't appear in other devices'
  Nearby lists but still accepts connections by address. Combine it with `REMOTESYNC_HOME=<dir>`
  for throwaway test instances.
- **Logs**: the app and daemon write `remotesync.log` in the app's data folder
  (`~/Library/Application Support/remotesync`, `%APPDATA%\remotesync`,
  `~/.config/remotesync`), rotated at 4 MB. Failed transfers are logged with
  their full cause. `RUST_LOG=debug` adds more detail.

## Running the server

`remotesync-server` is the coordination server and relay in one program, packaged for
Debian/Ubuntu (`remotesync-server_<version>_arm64.deb`). It needs a small Linux VM with a
public IPv4 address and one hostname; **[docs/SERVER.md](docs/SERVER.md)** walks through an
Oracle Cloud Ampere A1 instance:

```sh
sudo apt install ./remotesync-server_0.1.1-1_arm64.deb
sudo remotesync-server setup    # asks a few questions, gets the certificate, starts it
```

Before `setup`, by hand: the hostname's DNS record, the cloud firewall (TCP 80, 443, UDP
7842, 3478, 3479) and a GitHub OAuth app; `setup` lists them. Devices then sign in with
`https://<hostname>`: the API and the relay share it.
`[github] org` limits sign-in to an organisation's members.

`remotesync-server tui` is a live screen on the running server (accounts, devices,
connections, log; sign out, delete, remove), over an owner-only Unix socket.
`remotesync-server accounts`, `devices <login>`, `revoke <login>` and `delete-account
<login>` do the same from scripts; a running server disconnects the affected devices within a
second. `remotesync-server backup` copies the database while it runs (a timer does it
monthly); `remotesync-server stats` and the screen's Stats tab show traffic, connections and load
(totals only). The example config, systemd units and package scripts are in `packaging/server/`.

## Building

RemoteSync is a [Tauri](https://tauri.app) app: a Rust backend and a React + TypeScript frontend.

| Path | What |
|---|---|
| `core/` | The engine (library): discovery, sync, chat, accounts, notifications, CLI |
| `net/` | Transport, usable on its own: device identity, tuned QUIC/TCP for the LAN, iroh for anywhere |
| `coord/` | Coordination protocol, usable on its own: messages, device IDs, the client |
| `server/` | `remotesync-server`: coordination server and relay |
| `cli/` | `remotesync-cli`: the terminal-only client |
| `src-tauri/` | The desktop app: Tauri commands/events over `core`, tray, window, `fsmedia://` media |
| `ui/` | The frontend (React, Vite). `ui/src/mock.ts` stands in for the backend in a plain browser |

Requirements: Rust, Node.js 20+, and on Linux the WebKitGTK/appindicator packages (`scripts/build-linux.sh --deps` installs them).

```sh
npm ci
npm run tauri dev                  # run with hot reload
npm run tauri build                # release bundles in target/release/bundle/
cargo test --workspace && npm test # Rust and frontend tests
node scripts/ui-screenshots.mjs    # screenshots of every screen (mock backend)
```

The same binary is the CLI: `remotesync --help`.

### Code rules

As in nasd, the code doesn't crash on purpose: outside tests there's no `unwrap`, `expect`,
`panic!`, `unreachable!`, `todo!` or `unimplemented!` (workspace lints in `Cargo.toml`; tests may
use them, `clippy.toml`). Errors are returned, or handled where they happen. Mutexes are locked
with `Locked::locked()` (`remotesync-net`), which carries on if another thread panicked while
holding one. Strings are cut with `get()`, not byte slicing, where they may not be ASCII. No
`#[non_exhaustive]`: it forces catch-all arms that hide new variants. CI enforces all of this
(clippy with `-D warnings`, and a check for `#[non_exhaustive]`).

**Protocols** have their own versions, `MAJOR.MINOR`, apart from the app's: device-to-device
and device-to-server are each at 1.0. A minor version only adds; a breaking change is a new
major, and devices agree on the newest major both speak (in the TLS handshake). Tests pin the
wire format, so a breaking change can't slip in. See [docs/PROTOCOL.md](docs/PROTOCOL.md).

### Release builds

Builds are done locally with one script per platform; each runs the tests and leaves its
outputs, with `.sha256` checksums, in `dist/`:

| Script | Builds |
|---|---|
| `scripts/build-linux.sh [--cli-only] [--deps] [--install] [--skip-tests]` | the app as a `.deb` and an `.rpm` (one build), and `remotesync-cli-linux-<arch>` |
| `scripts/build-cli.sh [--arch aarch64\|x86_64] [--skip-tests]` | `remotesync-cli` as a `.deb` (installed as `remotesync`, with `rss`, the service, man pages and completions), for this machine's architecture by default; built with `cross` like the server, for Debian 12/13 and Ubuntu 22.04+; needs `cargo-deb` |
| `scripts/build-server.sh [--arch aarch64\|x86_64] [--no-deb] [--skip-tests]` | the server's `.deb` and bare binary, for Linux aarch64 by default (the Oracle A1); built with `cross` (Docker or Podman) in an old-glibc image so they run on Ubuntu 22.04+; needs `cargo-deb` |
| `scripts/build-macos.sh [--install] [--skip-tests]` | an Apple-silicon DMG, the app as `.app.tar.gz` (its update file), and `remotesync-cli-macos-aarch64` |
| `scripts\build-windows.ps1 [-Install] [-SkipTests]` | the NSIS installer (zipped, and bare as the update file), and `remotesync-cli-windows-x86_64.exe` |

`--deps` installs the Linux build packages with apt; `--install` installs what was built.

CI (`.github/workflows/ci.yml`) doesn't run on ordinary pushes. Pushing a `vX.Y.Z` tag (or
starting it by hand from the Actions tab) runs fmt and clippy on each OS, then the same scripts,
on Linux x86-64, macOS, Windows and Linux aarch64 (the server); a tag run publishes everything
as a GitHub release (see *Releases and updates*).

The tests include the whole system in one process: a server and relay, and devices that sign
in and become each other's devices, add a collaborator, offer a file to all of a person's
devices (the first to accept takes it), copy chat (with a small attachment) to the sender's
other devices, catch up a device signed in later, and drop a removed device
(`core/tests/account.rs`, `server/tests/e2e.rs`).

**macOS signing.** Without a certificate the app is ad-hoc signed: on first open macOS refuses it
as from an unidentified developer; allow it once under *System Settings → Privacy & Security →
Open Anyway* (or `xattr -dr com.apple.quarantine /Applications/RemoteSync.app`). Ad-hoc, every
build is a different app to macOS too, so permissions granted to one (Accessibility and Input
Monitoring, for keyboard and mouse sharing) don't carry over to the next: *Allow…* in *Settings →
Keyboard and mouse* clears the stale ones and asks again.

Signed with a certificate, every build is the same app and keeps its permissions. A self-signed
code-signing certificate does that (Gatekeeper still asks on first open); an Apple *Developer ID*
also lets it be notarized, so it opens without a prompt (an Apple Developer account is needed).
Repository secrets, for CI:

| Secret | Value |
|---|---|
| `APPLE_CERTIFICATE` | The certificate and its key as a `.p12`, base64 (`base64 -i cert.p12`) |
| `APPLE_CERTIFICATE_PASSWORD` | The `.p12`'s password |
| `APPLE_SIGNING_IDENTITY` | Its name: `RemoteSync Code Signing`, or e.g. `Developer ID Application: Your Name (TEAMID)` |
| `APPLE_ID`, `APPLE_PASSWORD`, `APPLE_TEAM_ID` | For notarization (Developer ID only): your Apple ID, an app-specific password, the team ID |

Signing uses the first three; notarization needs all six. Locally, `scripts/build-macos.sh` signs
with `~/.config/remotesync-signing/signing.p12` (its password in `password` beside it) when no
`APPLE_CERTIFICATE` is set. A self-signed certificate:

```sh
mkdir -p ~/.config/remotesync-signing && cd ~/.config/remotesync-signing && chmod 700 .
openssl req -x509 -newkey rsa:3072 -keyout key.pem -out cert.pem -days 3650 -nodes \
  -subj "/CN=RemoteSync Code Signing" -addext "keyUsage=critical,digitalSignature" \
  -addext "extendedKeyUsage=critical,codeSigning" -addext "basicConstraints=critical,CA:false"
head -c 24 /dev/urandom | base64 > password && chmod 600 password key.pem
openssl pkcs12 -export -inkey key.pem -in cert.pem -name "RemoteSync Code Signing" \
  -out signing.p12 -passout file:password
```

Keep the key private: whatever is signed with it, under this app's identifier, is RemoteSync to
macOS and gets its permissions. The build checks the app inside the DMG: its signature must seal
the whole bundle (a bare linker signature shows as "damaged" once downloaded), be the identity set
when one is, and with an Apple ID it must be notarized with the ticket stapled. Otherwise the build
fails.

### Releases and updates

The apps and the server are released separately, each with its own version:

| Tag | Releases | Version in |
|---|---|---|
| `v1.2.0` | the apps, `remotesync-cli`, and the library crates on crates.io | `Cargo.toml`, `src-tauri/tauri.conf.json` |
| `server-v0.4.0` | `remotesync-server` only | `server/Cargo.toml` |

A server-only fix ships without a new app version, and the other way round. They need each
other only through the protocol (`docs/PROTOCOL.md`): within a major version any app works with
any server, so both are released together only for a breaking change.

Builds between releases name themselves from the tags, as `git describe` does: M commits after
`v0.1.1` an app is `0.1.2-dev.M+g<commit>`, with `.dirty` when built with uncommitted changes,
and the server counts from its own `server-v*` tags. At a tag it's the release version and its
commit, `0.1.1 (4ba08bb)`. A test build sorts after the release it follows, so the updaters
don't offer that release to it, and before the next one, which they do offer
(`build-support/commit.rs`).

The app updates itself from this repository's GitHub releases (*Settings → Updates*; it also
checks a minute after starting and every six hours, and says when there's a new version). It
installs the update the way it was installed: the `.deb` or `.rpm` on Linux (asking for an
administrator password), the app bundle on macOS, the installer on Windows; then it restarts. It
waits while transfers are running.

Every update file is signed with the project's **updater key**, and the app installs only what
that key signed, bound to the version it claims, wherever it was downloaded from. The public key
is in `src-tauri/tauri.conf.json`; the private key is the repository's only release secret.
GitHub's "latest" release never points at a pre-release or a draft, so a tag like `v1.2.0-rc1`
reaches no one's updater. Server releases are never "latest" either: the server finds its own
(below).

The release job (`.github/workflows/ci.yml`) runs only for a `v*` tag and, before signing:

1. checks the tag is signed by the release GPG key (`scripts/verify-tag.sh`, against a key held
   in the `release` environment, not in the repository);
2. checks the tag matches the version in `Cargo.toml` and `src-tauri/tauri.conf.json`;
3. signs the `.deb`, `.rpm`, `.app.tar.gz` and setup `.exe`, and writes `latest.json`
   (`scripts/release-updates.sh`, which also works by hand for signing locally).

For a `server-v*` tag, the `server-release` job does the same for the server: the tag's
signature, the tag against `server/Cargo.toml`, then it signs the two server `.deb`s (x86-64 and
aarch64) with the same updater key and writes `server.json` (`scripts/release-server.sh`). The
release is named "Server …" and never marked "latest". A server finds the newest `server-v*`
release in the repository's list of releases and reads its `server.json` (see
[docs/SERVER.md](docs/SERVER.md), "Updates").

Once the release is out, the `crates` job publishes the library crates to crates.io:
`remotesync-net`, `remotesync-coord` and `remotesync-core`, the ones a program embeds (nasd
does). The binaries have `publish = false`. `scripts/publish-crates.py` goes in dependency
order, each crate available before the next. It skips versions already on crates.io and waits
out crates.io's limit on publishing new crates in a burst, so re-running the job finishes a
release that stopped part-way. Every CI run also packages the three crates, so one that can't
be published fails there, not on the tag.

**One-time setup** (repository *Settings*):

- *Environments → New environment* `release`: under *Deployment branches and tags* choose
  *Selected*, and add the tag rules `v*` and `server-v*`. Optionally add yourself as a required reviewer, so every
  release waits for your approval.
- In that environment, the secret `TAURI_SIGNING_PRIVATE_KEY`: the contents of
  `~/.tauri/remotesync-updater.key` (made with `npx tauri signer generate -w <file>`; if it has a
  password, also `TAURI_SIGNING_PRIVATE_KEY_PASSWORD`).
- In that environment, the variables `RELEASE_GPG_KEY` (`gpg --armor --export <key ID>`) and
  `RELEASE_GPG_FINGERPRINT` (its primary key's fingerprint).
- In that environment, the secret `CARGO_REGISTRY_TOKEN`: a crates.io API token
  (*crates.io → Account Settings → API Tokens*) with the scopes `publish-new` and
  `publish-update`, limited to crates matching `remotesync-*`.
- *Rules → Rulesets → New tag ruleset*: targets `v*` and `server-v*`, restrict creations,
  updates and deletions, with only you allowed to bypass.
- Keep a copy of the updater private key somewhere safe and offline. If it's lost, installed
  apps can't be updated any more (only reinstalled); if it leaks, make a new one, release with it
  and ask everyone to reinstall.

**To release the apps:** set the version in `Cargo.toml` (`[workspace.package]`, and the three
`remotesync-*` entries in `[workspace.dependencies]`) and `src-tauri/tauri.conf.json`, commit,
then:

```sh
git tag -s v1.2.0 -m "RemoteSync 1.2.0" -m "What changed, for the release notes."
git push origin v1.2.0
```

The tag's message becomes the release notes and what the app shows next to *Update and Restart*.

**To release the server:** set `version` in `server/Cargo.toml`, commit, then:

```sh
git tag -s server-v0.4.0 -m "RemoteSync server 0.4.0" -m "What changed."
git push origin server-v0.4.0
```

Its message is what `remotesync-server update` shows.

This trusts GitHub's runners and the build's dependencies while a release is built. Signing on
your own machine instead (download the outputs, run `scripts/release-updates.sh` with the key
file, upload) would remove that, without changing the app.

## Credits

RemoteSync started as a fork of [FileSync](https://github.com/sunipkm/filesync). Connections
anywhere use [iroh](https://github.com/n0-computer/iroh) (MIT/Apache-2.0) for hole punching and
the relay.

The UI font is [Inter](https://rsms.me/inter/) (SIL Open Font License 1.1), bundled in
`ui/src/assets/fonts/` with its license. Icons are [Phosphor](https://phosphoricons.com) (MIT).
