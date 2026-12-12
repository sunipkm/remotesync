# RemoteSync

AirDrop-style file sending and rsync-style folder sync between your own machines,
on Windows, macOS and Linux.

- **Chat** with paired devices: text, links, photos, videos and documents.
- **Send**: drop files or folders on the window, use the tray menu, or right-click
  **Send with RemoteSync** in Explorer / Finder / Nautilus / Dolphin / Nemo / Caja.
  Pick a device and, for paired devices, the destination folder on that device.
- **Send to unpaired devices**: the receiver gets a prompt showing what's coming,
  a verification code, and a folder picker for where to save it.
- **Browse and grab**: browse a paired device's shared folders and pull files or
  folders. Re-pulling only transfers what changed.
- **Discovery**: devices on the LAN find each other over mDNS. Devices elsewhere
  (VPN, remote servers) can be added by `host[:port]`.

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

Cancelling a transfer tells the other side ("Cancelled by …"). A peer that disappears
(crash, sleep, cable pulled) is reported as "Connection lost": within about 12 s over QUIC,
which has no FIN/RST and relies on keep-alives and an idle timeout, and within about 30 s
over TCP, through keepalive probes.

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

For a headless server, run `remotesync daemon [--port N]`. Pair requests and offers are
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

## Building

RemoteSync is a [Tauri](https://tauri.app) app: a Rust backend and a React + TypeScript frontend.

| Path | What |
|---|---|
| `core/` | The engine (library): discovery, pairing, transport, sync, chat, notifications, CLI |
| `src-tauri/` | The desktop app: Tauri commands/events over `core`, tray, window, `fsmedia://` media |
| `ui/` | The frontend (React, Vite). `ui/src/mock.ts` stands in for the backend in a plain browser |

Requirements: Rust, Node.js 20+, and on Linux the WebKitGTK/appindicator packages listed in CI.

```sh
npm ci
npm run tauri dev                  # run with hot reload
npm run tauri build                # release bundles in target/release/bundle/
cargo test --workspace && npm test # Rust and frontend tests
node scripts/ui-screenshots.mjs    # screenshots of every screen (mock backend)
```

`scripts/build-macos.sh [--install] [--dmg]` and `scripts/build-windows.ps1 [-Install]` wrap the
platform builds. The same binary is the CLI: `remotesync --help`.

CI (`.github/workflows/ci.yml`) runs fmt, clippy and tests (Rust and frontend) on all three OSes. A
`vX.Y.Z` tag also builds an Apple-silicon macOS DMG, the Windows NSIS installer (zipped) and a Linux
`.deb`, and publishes them as a GitHub release.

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

The UI font is [Inter](https://rsms.me/inter/) (SIL Open Font License 1.1), bundled in
`ui/src/assets/fonts/` with its license. Icons are [Phosphor](https://phosphoricons.com) (MIT).
