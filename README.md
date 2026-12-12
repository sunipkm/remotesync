# RemoteSync

AirDrop-style file sending, rsync-style folder sync and chat between your own machines,
on Windows, macOS and Linux, wherever they are. Sign in once on each machine and they find
each other through home routers, carrier-grade NAT and university or lab networks, with no
ports to forward and no addresses to type. They connect directly where the networks allow,
through your own relay otherwise.

RemoteSync is a fork of [FileSync](https://github.com/sunipkm/filesync) by the same author:
it keeps FileSync's transfers, sync, chat and security model and adds accounts, a
self-hosted coordination server, hole punching and a relay. It installs and runs next to
FileSync without sharing anything with it (its own port, data folder, identifiers and
mDNS name). The two apps' protocols are separate: RemoteSync devices don't talk to FileSync
devices.

- **Chat** with paired devices: text, links, photos, videos and documents.
- **Send**: drop files or folders on the window, use the tray menu, or right-click
  **Send with RemoteSync** in Explorer / Finder / Nautilus / Dolphin / Nemo / Caja.
  Pick a device and, for paired devices, the destination folder on that device.
- **Send to unpaired devices**: the receiver gets a prompt showing what's coming,
  a verification code, and a folder picker for where to save it.
- **Browse and grab**: browse a paired device's shared folders and pull files or
  folders. Re-pulling only transfers what changed.
- **Devices anywhere**: signed in to your RemoteSync account, your devices appear on each
  other automatically and connect from any network (see [Accounts](#accounts-and-devices-anywhere)).
- **No server needed on a LAN**: devices on the same network find each other over mDNS, and
  any device can be added by `host[:port]`, signed in or not.
- **Terminal client**: `remotesync-cli`, the same engine without a window, for servers, NAS
  boxes and SSH sessions.

## Accounts and devices anywhere

*Settings → Account → Sign in with GitHub* (or `remotesync login https://sync.example.org`)
signs the device in to your RemoteSync server. The server may be limited to the members of
a GitHub organisation.

- **Your devices appear by themselves.** The account's devices show up as paired devices,
  online wherever they are. The first device you sign in is approved at once.
- **New devices need approval from one you already have.** A newly signed-in device waits.
  On one of your devices, *Settings → Account → Approve* (or `remotesync account approve
  <name>`) pairs with it: both screens show the same 6-digit code, and both users confirm it,
  as with FileSync's pairing. The approving device then signs an endorsement for it, and
  your other devices accept the new one because of that signature, not because the server
  lists it (see [Trust model](#trust-model-what-the-server-can-and-cant-do)).
- **Contacts across accounts.** Invite someone by GitHub username (*Settings → Account →
  Contacts*, or `remotesync account invite <login>`). Once they accept, their devices appear
  as contacts (chat, and files you accept), grouped under their name and marked
  *unverified* until you compare a code with one of them (*Add Contact* on that device).
- **Removing a device** (*Remove* on any of your devices, or `remotesync account remove`)
  ends its sessions, cuts it off the relay at once, and your other devices drop it.
- **Signing out** keeps devices paired so far: they still reach each other on the LAN.

### How connections are made

For each operation RemoteSync tries, in order:

1. **LAN**: a device seen over mDNS, or at a typed-in address, over RemoteSync's own QUIC
   (TCP fallback). This needs no server at all.
2. **Direct**: hole-punched QUIC between the two devices, through [iroh](https://iroh.computer).
   Each device learns its public address from the server's address discovery, the server
   introduces both sides at the same moment, and iroh punches through the NATs.
3. **Relay**: when no direct path forms (e.g. both sides behind carrier-grade NAT, or UDP
   blocked), traffic goes through your relay over HTTPS. A relayed connection moves to a
   direct path by itself if one forms later.

Every transfer shows its path (*QUIC*, *TCP*, *direct* or *relay*) in Transfers, live; the log
records each change (`connection to 3FA9-1C07: relay → direct (203.0.113.7:41641) after 1.8 s`).
`remotesync probe <device>` measures a connection: time to connect, path, time until it went
direct, and throughput second by second.

### Terminal-only devices

`remotesync-cli` has every command except the window. It can't sign in through a browser on
the device itself, so either:

- open the link it prints on any other device's browser: `remotesync-cli login <server>`; or
- use an **enrollment key**. On one of your approved devices, *Settings → Account →
  Create enrollment key* (or `remotesync account key create --label lab-nas`), then on the
  terminal device: `remotesync-cli login <server> --key rsk_…` (or set
  `REMOTESYNC_ENROLL_KEY`). Keys are single use by default and expire (24 h by default);
  `account key list` / `revoke` manage them.

Either way the new device still needs approval with the code, like any other. Keep it
reachable with `remotesync-cli daemon`; approve it from another device, and answer the
pairing prompt on it with `remotesync-cli prompts` / `accept <id>`.

## Chat

Paired devices can chat: text (URLs become clickable links) and attachments of any kind. Images
show inline (click to enlarge), videos and audio play inline, and documents appear as cards with
**Open** and **Show in Folder**.
Drop files on the Chat tab, or use the paperclip, to attach them to the open conversation.
Enter sends a message; Shift+Enter starts a new line.

- History is stored per device in the app's config folder (`chat/<device-id>.jsonl`). Received
  attachments are saved in `chat/media/<device-id>/`. Sent attachments stay where they are.
- Each message shows when it's delivered (✓). A message that can't be delivered is marked, can
  be retried by hand, and is retried automatically when the device is reachable again (checked
  on mDNS announcements and every 30 s). Receivers ignore duplicates, so a retry never posts twice.
- Attachments go over the same encrypted QUIC/TCP connection as file transfers. They show
  progress and speed in the bubble and in Transfers, and can be cancelled there.
- From the command line: `remotesync msg laptop "text" [--file photo.jpg]` and
  `remotesync history laptop`.

Audio/video calls are planned.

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
iroh's public relays). Still, RemoteSync is built so that whoever runs the server can't take
over your devices:

- **Encryption is end to end.** Devices talk TLS 1.3 with mutual authentication by their own
  keys, over every path: LAN, direct and relay. The relay carries ciphertext only; the server
  never sees files, chat or keys. At worst they can block or delay traffic.
- **The server can't add a device to your account.** A device trusts another of the
  account's devices only if it paired with it by code, or if a device it trusts signed an
  endorsement for it (and so on, a chain of signatures). The server stores and forwards
  endorsements but can't forge them. A device the server lists without a valid chain gets no
  access and is shown as *not trusted*, with a warning in the log.
- **Pinning.** Every device's certificate is pinned after pairing or approval, like SSH's
  `known_hosts`. A device that answers with a different key is refused with a warning.
- **Sessions are per device and revocable.** Removing a device ends its sessions and its
  relay access immediately. With an organisation configured, membership is checked at every
  sign-in and re-checked every few hours; leaving the organisation ends all sessions.
- **Identity mapping.** Each device has one Ed25519 key. Its self-signed certificate (whose
  BLAKE3 hash is the device ID, as in FileSync) carries that key, and the same key is the
  device's iroh endpoint ID; over iroh both sides exchange certificates and check them against
  the key iroh authenticated. The server relates device keys to accounts; nothing else
  depends on it.

What a malicious server operator *can* do: refuse service; see which devices talk to which,
when, and from which addresses; sign in a rogue device to an account that has no devices yet
(the first device is trusted on first use); and introduce a rogue device claiming to be one
of a *contact's* devices, which gets at most contact access (chat, and files you accept) and
is shown *unverified* until you compare a code. The relay admits only signed-in devices, but
it authorises devices, not pairs: two signed-in devices of accounts that aren't contacts could
send each other packets through it, which each refuses at the handshake.
See [docs/DESIGN.md](docs/DESIGN.md) for the details.

## Security model

- Each device has a self-signed certificate created on first run. Its BLAKE3
  fingerprint is the device ID. All traffic is TLS 1.3 with mutual authentication.
- **Pairing**: both screens show a 6-digit code derived from both fingerprints, and
  *both* users must confirm. A man-in-the-middle would cause the two screens to
  show different codes. After pairing, every connection is pinned to the stored
  fingerprint, like SSH's `known_hosts`.
- Pairing is either as **your device** or as a **contact** (someone else's device). The
  request says which; the other side can accept a device request as a contact only, and
  both store the lower of the two. Each device enforces what the other may do with its
  own files, so a modified client can't get more.
  - **Your devices** can browse, search and pull from your **shared folders**, push into
    writable ones and mirror (`--delete`). By default your home folder is shared and
    writable; change this under *Settings → Shared folders*.
  - **Contacts** can chat with you and send you files, but can't see your files. Every
    transfer from them is an offer you accept, and you choose where it goes; they never
    delete anything. Chat attachments up to 10 MB arrive directly so photos show inline;
    larger ones wait in the chat until you accept (the file is then fetched from them) or
    decline. *Make Contact* on a device takes its access away; regaining it takes pairing
    again, confirmed on both sides.
  - **People**: contacts can be grouped under a person (*Devices → ⋯ → Group Under Person*,
    or `remotesync person <device> <name>`). This is only on your device: the person's
    devices share one conversation, and a message to them goes to every device, each
    delivered (and retried while offline) on its own; it shows as delivered once any device
    has it. `remotesync msg <person> …` works too.
  - **Syncing**: every app checks each paired device about once a minute (and *Devices →
    Check Devices*, or `remotesync sync`, does it now). This finds devices where mDNS is
    blocked or doesn't reach (they show online once they answer), retries undelivered chat
    messages, and keeps contacts in step: your own devices share their contact books and
    person groupings (the newest change wins; a removed contact is removed everywhere and
    stays removed), and contacts tell each other about their owners' devices, which are
    added as contacts under the same person, so all of one person's devices can talk to all
    of yours. Syncing never adds or changes one of your own devices, and what a contact
    introduces only ever gets contact access.
- **Unpaired devices** can only *offer* files. Nothing is written until you accept,
  and they can never delete anything or chat. You can turn their offers off entirely.
- Remote paths are validated: no `..`, absolute paths or drive prefixes, and no
  traversal through symlinks.

### Sharing one identity between installs (dual boot)

To make two installs (e.g. Windows and Linux on one PC) the same device to
everything they're paired with, export the identity on one and import it on
the other: *Settings → Identity*, or

```sh
remotesync identity export pc.remotesync-identity   # asks for a passphrase
remotesync identity import pc.remotesync-identity   # RemoteSync must not be running
```

The file holds the private key and the list of paired devices, encrypted with
the passphrase (Argon2id + XChaCha20-Poly1305; at least 8 characters). Anyone
with the file and passphrase can act as the device. Shares and folders are not
included. Importing backs up the replaced identity as
`identity-backup-<time>.{crt,key}` in the app's data folder, and the app
restarts to use the new one. Don't run the same identity on two machines that
are online at the same time.

## Using it

Run `remotesync` to open the window. Closing the window hides it to the tray, so the
device keeps receiving files.

Everything is also available from the CLI:

```sh
remotesync devices                          # paired + nearby devices
remotesync pair laptop                      # or: remotesync pair 10.0.0.5[:47831]
remotesync push laptop ./photos             # receiver's download folder
remotesync push laptop ./site --to Home/www --delete   # mirror into a folder
remotesync ls laptop Home/Documents
remotesync pull laptop Home/Documents/thesis --to ~/work
remotesync share add Projects ~/Projects [--read-only]
remotesync integrate install                # "Send with RemoteSync" context menu
```

Account commands:

```sh
remotesync login https://sync.example.org   # prints a link to open in any browser
remotesync account                          # who you are, devices, contacts, keys
remotesync account approve lab-nas          # approve a new device (compare the code)
remotesync account invite octocat           # invite a contact by GitHub username
remotesync account key create --label nas   # enrollment key for a terminal device
remotesync probe laptop --mb 200            # path and throughput through the account
remotesync logout
```

One-shot commands reach your account's devices too. While a command runs, the device's
relay connection is the command's; the running app takes it back when the command ends.

For a headless server, run `remotesync daemon [--port N]` (or `remotesync-cli daemon`). Pair requests and offers are
printed to its stderr; answer them with `remotesync prompts`, then
`remotesync accept <id> [--to DIR]` or `remotesync reject <id>`.

The default port is **47831, TCP and UDP**: allow both through the firewall on machines
that should receive. Config and identity live in the OS config directory (`remotesync id` shows
where). Set `REMOTESYNC_HOME` to run several independent instances on one machine.

## Notifications

When the window isn't in front, chat messages, pair requests, incoming file offers, and finished or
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
  starts RemoteSync in the tray without its window. macOS 13+ registers the app itself as a
  login item (System Settings → General → Login Items → Open at Login, with its icon); older
  macOS uses a LaunchAgent. Windows uses the per-user `Run` registry key, Linux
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

`remotesync-server` is the coordination server and relay in one binary (`scripts/build-server.sh` builds it for
Linux aarch64). It needs a small Linux VM with a public IP; see
**[docs/SERVER.md](docs/SERVER.md)** for a complete setup on an Oracle Cloud Ampere A1
instance, with the API behind a Cloudflare Tunnel and the relay on the VM's own address.

In short:

- **API** (`listen`, e.g. `127.0.0.1:8080`): sign-in and the devices' WebSocket. Publish it
  with a Cloudflare Tunnel (or any HTTPS reverse proxy).
- **Relay** (`[relay] listen`, HTTPS on 443): must be reachable directly, with its own
  certificate, under a hostname that points at the VM (not proxied).
- **QUIC address discovery** (`[relay] quic_listen`, UDP 7842): needed for hole punching;
  tunnels and proxies can't carry it.
- **GitHub OAuth app** with the callback `<public_url>/v1/oauth/github`; `[github] org`
  limits sign-in to an organisation's members.

`remotesync-server tui` is a live screen on the running server (accounts, devices,
connections, log; sign out, delete, remove), over an owner-only Unix socket.
`remotesync-server accounts`, `devices <login>`, `revoke <login>` and `delete-account
<login>` do the same from scripts; a running server disconnects the affected devices within a
second. Example config, systemd unit and cloudflared config are in
`packaging/server/`.

## Building

RemoteSync is a [Tauri](https://tauri.app) app: a Rust backend and a React + TypeScript frontend.

| Path | What |
|---|---|
| `core/` | The engine (library): discovery, pairing, sync, chat, accounts, notifications, CLI |
| `net/` | Transport, usable on its own: device identity, tuned QUIC/TCP for the LAN, iroh for anywhere |
| `coord/` | Coordination protocol, usable on its own: messages, endorsements, the client |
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

### Release builds

Builds are done locally with one script per platform; each runs the tests and leaves its
outputs, with `.sha256` checksums, in `dist/`:

| Script | Builds |
|---|---|
| `scripts/build-linux.sh [--cli-only] [--deps] [--install] [--skip-tests]` | the app as a `.deb`, and `remotesync-cli-linux-<arch>` |
| `scripts/build-server.sh [--arch aarch64\|x86_64] [--skip-tests]` | `remotesync-server-linux-aarch64` (default) for the Oracle A1; cross-compiled with `cross` (Docker or Podman) on another architecture |
| `scripts/build-macos.sh [--install] [--skip-tests]` | an Apple-silicon DMG, and `remotesync-cli-macos-aarch64` |
| `scripts\build-windows.ps1 [-Install] [-SkipTests]` | the NSIS installer (zipped), and `remotesync-cli-windows-x86_64.exe` |

`--deps` installs the Linux build packages with apt; `--install` installs what was built.

CI (`.github/workflows/ci.yml`) doesn't run on ordinary pushes. Pushing a `vX.Y.Z` tag (or
starting it by hand from the Actions tab) runs fmt and clippy on each OS, then the same scripts,
on Linux x86-64, macOS, Windows and Linux aarch64 (the server); a tag run publishes everything
as a GitHub release.

The tests include the whole system in one process: a server and relay, and devices that sign
in, approve each other by pairing over iroh, trust a third device through its endorsement chain,
send a file through the account, and drop a removed device (`core/tests/account.rs`,
`server/tests/e2e.rs`).

**macOS signing.** Without Apple credentials the app is ad-hoc signed: on first open macOS refuses
it as from an unidentified developer; allow it once under *System Settings → Privacy & Security →
Open Anyway* (or `xattr -dr com.apple.quarantine /Applications/RemoteSync.app`). To ship it signed
and notarized, so it opens without a prompt, add these repository secrets (an Apple Developer
account is needed):

| Secret | Value |
|---|---|
| `APPLE_CERTIFICATE` | The *Developer ID Application* certificate as a `.p12`, base64 (`base64 -i cert.p12`) |
| `APPLE_CERTIFICATE_PASSWORD` | The `.p12`'s password |
| `APPLE_SIGNING_IDENTITY` | e.g. `Developer ID Application: Your Name (TEAMID)` |
| `APPLE_ID`, `APPLE_PASSWORD`, `APPLE_TEAM_ID` | For notarization: your Apple ID, an app-specific password, the team ID |

Signing uses the first three; notarization needs all six. Either way the release checks that the
app's signature seals the whole bundle.

## Credits

RemoteSync started as a fork of [FileSync](https://github.com/sunipkm/filesync). Connections
anywhere use [iroh](https://github.com/n0-computer/iroh) (MIT/Apache-2.0) for hole punching and
the relay.

The UI font is [Inter](https://rsms.me/inter/) (SIL Open Font License 1.1), bundled in
`ui/src/assets/fonts/` with its license. Icons are [Phosphor](https://phosphoricons.com) (MIT).
