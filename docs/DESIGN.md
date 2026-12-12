# RemoteSync connectivity design

RemoteSync keeps FileSync's LAN behaviour (mDNS, `host:port`, the tuned quinn/TCP transport,
pairing, the device/contact access rules) and adds accounts, a self-hosted coordination
server, hole punching and a relay, so a user's devices find each other anywhere without
forwarded ports.

## Crates

| Crate | Path | Role |
|---|---|---|
| `remotesync-net` | `net/` | Transport. Our own quinn (QUIC) + TCP/TLS for LAN and `host:port`; an iroh endpoint for everything else. One `Stream` type whichever way it was reached, carrying the `PathKind` it used. |
| `remotesync-coord` | `coord/` | Coordination protocol: wire types shared by server and client, device endorsements (signed statements), and the client that keeps a session with the server. No app logic. |
| `remotesync-server` | `server/` | Coordination server (accounts via GitHub OAuth, devices, presence, introductions, contacts, enrollment keys) and the embedded relay. One binary, Linux aarch64 (Oracle Ampere A1). |
| `remotesync-core` | `core/` | The app engine, as in FileSync, plus `account.rs` (sign-in, trust, approvals). |
| `remotesync` | `src-tauri/` | Desktop app + CLI. |
| `remotesync-cli` | `cli/` | Terminal-only client: the engine and CLI without a window. |

`net` and `coord` have no dependency on `core`, so another Rust service (the planned NAS
ingest service) can reuse them.

## Identity

- The device key is **Ed25519**. The device certificate (self-signed, as in FileSync) is made
  from it, and the **same key** is the iroh secret key. So one key proves the device on every
  path:
  - **Device ID** = BLAKE3 of the certificate DER, as in FileSync (shown as `3FA9-1C07`).
  - **Endpoint ID** (iroh) = the Ed25519 public key inside that certificate.
- The two are bound by the certificate itself: anyone holding a device's certificate can check
  that its public key equals the iroh endpoint that presented it. Over iroh, a peer sends its
  certificate in `Hello`; the receiver checks `cert public key == remote endpoint ID` and
  derives the device ID from it. No server is trusted for this mapping.
- Pinned peers (`config.toml`) store the device ID and, once known, the endpoint key.

## Paths, in order

1. **LAN**: mDNS-discovered addresses, then remembered/manual `host:port`, over our quinn
   (QUIC) with TCP fallback (unchanged from FileSync; tuned: BBR, 8 MB UDP buffers, MTU override).
2. **Direct** (iroh, hole-punched QUIC) to account devices and contacts the server introduced.
3. **Relay** (iroh relay over HTTPS/WebSocket, TCP 443): when no direct path forms, or UDP is
   blocked. iroh upgrades a relayed connection to direct in place if punching succeeds later.

The path in use (`LAN`, `LAN-TCP`, `Direct`, `Relay`) is recorded on every transfer and shown in
the UI and the log. iroh exposes the selected path (`Connection::paths()`, `is_relay()`).

iroh endpoints are built with `Builder::empty()` plus our relay only (`RelayMode::Custom`) and
an in-memory address lookup the coordination client fills: no n0 DNS, pkarr or public relays.

**Tuning on iroh paths**: windows and MTU settings carry over through iroh's
`QuicTransportConfig`; congestion control is noq's experimental Bbr3 (`REMOTESYNC_CC=cubic`
switches back). iroh doesn't let us size its UDP socket buffers; on WAN paths that matters
less than on a fast LAN, which keeps our own stack.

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
  without a browser sign in. They can also use an **enrollment key** instead: created by an
  approved device (`rsk_<id>_<secret>`, stored hashed, single use and 24 h by default, failed
  attempts slowed). Either way the device joins pending. Sessions are revocable per device.
- **Connection**: each signed-in device keeps one WebSocket to the server (`/v1/ws`), carrying
  presence (online, iroh endpoint ID, relay URL, direct addresses), the account's device list,
  contact list, introductions and approval requests. Reconnects with backoff and jitter. A
  device may hold several connections at once (the app, and a CLI command run meanwhile); the
  newest one that published an address is the one introduced, as on the relay. One-shot CLI
  commands connect *passively*: they don't publish presence or accept connections.
- **Introductions**: when device A wants B (same account, or an accepted contact's device), the
  server sends each the other's endpoint address at the same moment, so both start punching
  together. It never introduces devices of accounts that aren't contacts.
- **Contacts**: account A invites B by GitHub login; the link exists once B accepts. Either
  side can remove it. Contact devices get FileSync's *contact* access.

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
- **API** (`/v1/*`, login callback): HTTPS on 8443, served by the server itself. (It can instead
  listen on loopback behind a proxy or tunnel; with `behind_cloudflare`, client IPs come from
  `CF-Connecting-IP`, trusted only on loopback connections.)
- **Relay**: HTTPS on 443 on the VM's own public address. iroh clients run QUIC address
  discovery against the *relay's hostname*, so it must resolve to the VM (not proxied).
  No proxy in front means nothing between devices and the server can read API traffic either.
- **QUIC address discovery** (UDP 7842): must be directly reachable; tunnels don't carry UDP.
  Without it devices can't learn their public UDP address, and most NAT pairs stay relayed. The
  server tells clients whether it runs, and on which port (`ServerInfo::relay_quic_port`).
- **Admin socket** (`/run/remotesync/admin.sock`): owner-only Unix socket, never on the network.
  `remotesync-server tui` attaches to it (JSON lines, a snapshot a second). Its actions (sign out,
  delete, remove) go through the running server and cut devices off at once. The command-line
  admin commands edit the database instead; the server notices the change (SQLite
  `data_version`) within a second and does the same.

Setup: `docs/SERVER.md`.

## Trust model: the server can't add devices

The server sees accounts, device public keys, presence and addresses, and relays ciphertext.
It can block or delay traffic. It cannot read files or chat, and it cannot make your devices
trust a device you didn't approve:

1. **First device**: the account's first device is trusted on first use.
2. **New devices need approval from an existing one**: a new device registers as *pending*.
   An existing device shows the request, connects to it (direct or relayed), and both screens
   show a 6-digit code from both certificates (FileSync's pairing code). When both users
   confirm, the approving device signs an **endorsement** (`account, new device cert, name,
   approver, time`, Ed25519) and uploads it.
3. **Other devices verify the chain**, not the server: a device accepts a new account device
   only if its endorsement chain leads to a key it already trusts. A device the server lists
   without a valid chain is shown as unverified and gets no access.
4. **Pinning**: after approval every connection is checked against the pinned certificate, as
   in FileSync. A known device presenting a different key gets an SSH-style warning and no
   access until it's approved again.
5. **Removal**: removing a device revokes its sessions and relay access, and the other devices
   drop it. (A removal only ever lowers access, so devices follow the server's word on it.)
6. **Contacts**: devices introduced by a contact account get contact access only, marked
   *unverified* until you compare a code with one of that person's devices; their other devices
   inherit it through their endorsement chain.

What a malicious server operator *can* do: refuse service; see who talks to whom and when;
add a rogue device to an account with no devices yet; introduce a rogue *contact* device that
claims to be someone, which gets at most contact access (chat, file offers you accept) and is
shown unverified.
