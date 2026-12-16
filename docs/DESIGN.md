# RemoteSync connectivity design

RemoteSync finds devices on the LAN by mDNS and moves data over a tuned quinn/TCP stack.
Devices belong to accounts, Parsec-style: every device signed in to an account is one of its
devices, and accounts that accept each other are collaborators. A
self-hosted coordination server, hole punching and a relay let devices find each other
anywhere without forwarded ports.

## Crates

| Crate | Path | Role |
|---|---|---|
| `remotesync-net` | `net/` | Transport. Our own quinn (QUIC) + TCP/TLS for LAN and `host:port`; an iroh endpoint for everything else. One `Stream` type whichever way it was reached, carrying the `PathKind` it used. |
| `remotesync-coord` | `coord/` | Coordination protocol: wire types shared by server and client, device-ID checks, and the client that keeps a session with the server. No app logic. |
| `remotesync-server` | `server/` | Coordination server (accounts via GitHub OAuth, devices, presence, introductions, contacts, enrollment keys) and the embedded relay. One binary, Linux aarch64 (Oracle Ampere A1). |
| `remotesync-core` | `core/` | The app engine, with `account.rs` (sign-in, devices and collaborators from the server). |
| `remotesync` | `src-tauri/` | Desktop app + CLI. |
| `remotesync-cli` | `cli/` | Terminal-only client: the engine and CLI without a window. |

`net` and `coord` have no dependency on `core`, so another Rust service (the planned NAS
ingest service) can reuse them.

## Identity

- The device key is **Ed25519**. The device certificate (self-signed) is made
  from it, and the **same key** is the iroh secret key. So one key proves the device on every
  path:
  - **Device ID** = BLAKE3 of the certificate DER (shown as `3FA9-1C07`).
  - **Endpoint ID** (iroh) = the Ed25519 public key inside that certificate.
- The two are bound by the certificate itself: anyone holding a device's certificate can check
  that its public key equals the iroh endpoint that presented it. Over iroh, a peer sends its
  certificate in `Hello`; the receiver checks `cert public key == remote endpoint ID` and
  derives the device ID from it. No server is trusted for this mapping.
- Known devices (`config.toml`) are the server's lists, saved: device ID, endpoint key, the
  account it belongs to, and its last LAN addresses, so they stay reachable on the LAN while
  the server is down.

## Paths, in order

1. **LAN**: mDNS-discovered addresses, then remembered ones, over our quinn
   (QUIC) with TCP fallback (tuned: BBR, 8 MB UDP buffers, MTU override).
2. **Punched** (`remotesync_net::punch`, `core/src/punched.rs`): our own quinn over a scrambled
   UDP socket (4 random bytes, then the first 32 masked with a keyed hash of them), for networks
   that drop QUIC (iroh's discovery and paths are QUIC) and routers that change ports per
   destination. The server's address responder (UDP 3478 and 3479, `ServerInfo::punch_ports`)
   tells a device its public address and, comparing the two, whether its router keeps one port
   for all destinations. Offers (`ClientMsg::Punch` / `ServerMsg::Punch`, forwarded under the
   same rules as introductions) carry those; both sides then probe each other, or, when one
   router changes ports, that side opens 256 sockets towards the other's address while the
   other sends to 2048 random ports per round at its IP (a birthday match: about 99.9% per
   round). The connection is kept per device (streams per operation) until it drops or idles
   10 minutes; a failure backs off 5 minutes. Both routers changing ports: no path.
3. **Direct** (iroh, hole-punched QUIC) to account devices and contacts the server introduced.
4. **Relay** (iroh relay over HTTPS/WebSocket, TCP 443): when no direct path forms, or UDP is
   blocked. iroh upgrades a relayed connection to direct in place if punching succeeds later.

The path in use (`LAN`, `LAN-TCP`, `Punched`, `Direct`, `Relay`) is recorded on every transfer and shown in
the UI and the log. iroh exposes the selected path (`Connection::paths()`, `is_relay()`).

iroh endpoints are built with `Builder::empty()` plus our relay only (`RelayMode::Custom`) and
an in-memory address lookup the coordination client fills: no n0 DNS, pkarr or public relays.

**Tuning on iroh paths**: windows and MTU settings carry over through iroh's
`QuicTransportConfig`; congestion control is noq's experimental Bbr3 (`REMOTESYNC_CC=cubic`
switches back). iroh doesn't let us size its UDP socket buffers; on WAN paths that matters
less than on a fast LAN, which keeps our own stack.

## Transport on the local network

- **QUIC with TCP fallback.** Both carry the same TLS 1.3 identity and protocol. If a QUIC
  handshake does not complete within 2.5 s, the connection falls back to TCP, and that address
  uses TCP for the following 10 minutes. *Settings → Network → Transport* can force either
  protocol; a device set to TCP only rejects incoming QUIC, and the caller switches immediately.
- **Tuning for lossy links** such as Wi-Fi: 8 MB UDP socket buffers (the defaults, 768 KB/9 KB on
  macOS and 64 KB on Windows, drop bursts) and BBR congestion control. The buffer sizes granted
  by the OS are logged.
- **Overrides**, read at startup: `REMOTESYNC_CC=cubic` (the sender's setting applies),
  `REMOTESYNC_UDPBUF=<bytes>` and `REMOTESYNC_MTU=<bytes>`. `REMOTESYNC_RELAY_ONLY=1` disables
  direct paths, for relay measurements.
- **Performance.** QUIC avoids head-of-line blocking and survives network changes, at a higher
  CPU cost per byte: on loopback on an Apple-silicon Mac, approximately 260 MB/s, against
  1.1 GB/s over TCP. TCP is preferable on 10 GbE links.
- **Peer loss** is reported as "Connection lost" within approximately 12 s over QUIC (keep-alive
  and idle timeout) and 30 s over TCP (keepalive probes). Cancellation is signalled to the
  other side.

## Coordination server

- **Accounts**: GitHub OAuth (web flow run by the server; the client secret stays on the
  server). Optional restriction to members of one GitHub organisation (`read:org`, checked at
  every sign-in and periodically). The account key is the numeric GitHub user ID (logins can be
  renamed).
- **Sign-in from a device**: everything runs over the device's WebSocket. The server sends a
  nonce; the device signs it with its key (`Hello`). Without a valid session, the server sends
  a sign-in URL (`/v1/login/<state>`, which redirects to GitHub) and pushes the result down the
  same socket when the browser comes back: a **device session** token (stored hashed), bound
  to that device key. The link can be opened on any device, which is how terminal-only devices
  without a browser sign in. They can also use an **enrollment key** instead: made by one of
  the account's devices (`rsk_<id>_<secret>`; the server receives and keeps only the secret's
  hash), named (6+ characters, unique among the account's keys), spent by the first device that
  signs in with it, expiring after 1 hour to 30 days or never; failed attempts slowed. Either way the device joins the account. Sessions are revocable
  per device.
- **Connection**: each signed-in device keeps one WebSocket to the server (`/v1/ws`), carrying
  presence (online, iroh endpoint ID, relay URL, direct addresses), the account's device list,
  collaborator list and introductions. Reconnects with backoff and jitter. A
  device may hold several connections at once (the app, and a CLI command run meanwhile); the
  newest one that published an address is the one introduced, as on the relay. One-shot CLI
  commands connect *passively*: they don't publish presence or accept connections.
- **Introductions**: when device A wants B (same account, or an accepted contact's device), the
  server sends each the other's endpoint address at the same moment, so both start punching
  together. It never introduces devices of accounts that aren't contacts.
- **Collaborators**: account A asks B by GitHub login; the link exists once B accepts. Either
  side can remove it. Collaborators' devices get *contact* access (chat, offers).

## Relay

- iroh-relay embedded in the server binary (its full server, which also answers the clients'
  latency probes), with an `AccessControl` hook backed by the server's database. A device is
  admitted when the relay handshake proves its key *and* it presents a live session token of
  that same device (`Authorization: Bearer`). Removing a device or revoking an account
  disconnects it from the relay at once (`RelayService::clients().disconnect`).
- **Limit**: iroh's relay authorises *clients*, not *pairs*. Two admitted devices of accounts
  that aren't contacts could exchange packets through it; they can't connect, because every
  RemoteSync endpoint refuses peers it doesn't trust, and the traffic is end-to-end encrypted.
  Refusing such pairs in the relay itself needs a small patch to iroh-relay's forwarding
  (`server/clients.rs`, `send_packet`); not done yet.
- The relay carries only ciphertext (QUIC/TLS 1.3 between devices).

## Deployment shape (one VM, one hostname)

Each listener is configured separately; `remotesync-server setup` puts them all on one hostname
with one Let's Encrypt certificate:
- **API and relay on one listener** (HTTPS, 443; `web.rs`): requests for `/relay` go to iroh's
  relay service (`RelayService`, embedded, served as its `MaybeTlsStream`), everything else to
  the API router; the relay's `/ping` and `/generate_204` probes are ours. iroh clients run QUIC
  address discovery against the *relay's hostname*, so it must resolve to the VM (not proxied).
  The API can instead listen on loopback behind a proxy or tunnel (with `behind_cloudflare`,
  client IPs come from `CF-Connecting-IP`, trusted only on loopback connections); the relay
  then gets a listener of its own (`[relay] listen`, iroh's full server).
  No proxy in front means nothing between devices and the server can read API traffic either.
- **QUIC address discovery** (UDP 7842): must be directly reachable; tunnels don't carry UDP.
  Without it devices can't learn their public UDP address, and most NAT pairs stay relayed. The
  server tells clients whether it runs, and on which port (`ServerInfo::relay_quic_port`).
- **Admin socket** (`/run/remotesync/admin.sock`): owner-only Unix socket, never on the network.
  `remotesync-server tui` attaches to it (JSON lines, a snapshot a second). Its actions (sign out,
  delete, remove) go through the running server and cut devices off at once; so do the
  command-line admin commands, which open the database themselves only when the server isn't
  running.
- **Database**: one [redb](https://www.redb.org) file (pure Rust, ACID), open in one process at a
  time: the server. Text keys, JSON records; deleting an account or device cascades by hand.

Setup: `docs/SERVER.md`.

## Trust model

Like Parsec, the server says which devices belong to which account. It sees accounts, device
public keys, presence and addresses, and relays ciphertext; it can block or delay traffic; it
cannot read files or chat.

1. **Devices join by signing in.** Each device trusts the account's device list: every listed
   device whose certificate matches its key (`ids::device_id`) is one of the user's own (full
   access). So whoever controls the GitHub account or the server can add a device. A device
   that appears after the first list is announced on the others (`UiEvent::NewDevice`), with
   a one-click removal.
   A device that signs in with a GitHub **code** (device flow) or a pasted **token** waits
   (`DeviceStatus::Pending`) until one of the account's approved devices approves it, unless
   it's the account's first: a code can be phished ("enter this code on GitHub") and any token
   that can read the user's profile would do. Until then it's in no device's list but its own
   (and the approving devices', marked pending; apps older than protocol 1.2 aren't shown it),
   can't use the relay or be introduced, and may only rename itself. Only a device that both
   sends and receives may approve (as only one may make enrollment keys): a NAS or instrument
   signed in with a limited key lets no one in. The browser sign-in and
   enrollment keys (made on one of the account's devices) are approved at once.
2. **Collaborators** come from the server's contact list: their devices get contact access
   (chat, file offers accepted each time). The list can never lower one of the user's own
   devices to a contact, nor raise a collaborator's device.
3. **Pinning**: every connection, LAN included, must present exactly the certificate the list
   gives for that device ID; anything else is refused with a warning.
4. **Removal**: removing a device revokes its sessions and relay access, and the other devices
   drop it. A removed device (told `Denied`) forgets the account's devices and collaborators.
5. **Offline**: the lists are kept in `config.toml`, so known devices keep working on the LAN
   while the server is unreachable. Signing out forgets them.

## Messages and offers to a person

- **Chat** goes to every device of the person (a collaborator, or "My devices"), each copy
  delivered and retried on its own; the UI shows one message.
- **File offers** (`Target::Person`): the sender connects to all the person's devices at once
  and offers to each; the first `Accepted` wins and the other connections are dropped, which
  takes the prompt off those screens. All offline: fails at once ("@maya is offline"); all
  declined: "Declined".
- **Chat attachments offered** (large ones from a collaborator) go to every device too; the
  first device to fetch one gets it, the sender marks the other copies delivered and refuses a
  second fetch ("accepted on another of their devices").

## Chat across the user's own devices

- **Copies**: a message of a conversation with a collaborator is copied to the user's other
  devices (`Request::ChatCopy`) once it settles (sent, received, offered, accepted,
  declined), with its attachment if it's at most 2 MB (`chat::COPY_MEDIA_MAX`). A copy only
  moves a message forward (`Store::merge`: an offer becomes received, never the reverse).
- **Catch-up**: after each sync exchange with one of the user's devices, the app asks it for
  everything since the last time (`Request::ChatCatchUp`), so a device that was off gets the
  history (without attachments).
- **Large attachments** are fetched from whichever of the user's devices has the file when
  first opened (`Request::ChatMedia`).
- Conversations between the user's own devices ("My devices") aren't copied: each device has
  the messages it took part in.
