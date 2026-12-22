# RemoteSync Connectivity Design

This document is intended for developers working on RemoteSync.
It describes how devices identify each other, how connections are established, and the roles of the coordination server and the relay.

RemoteSync discovers devices on the local network with [mDNS](https://www.rfc-editor.org/rfc/rfc6762) and transfers data over a tuned QUIC and TCP stack.
Devices are associated with accounts: every device signed in to an account is a device of that account, and accounts that accept each other are collaborators.
A self-hosted coordination server, NAT traversal and a relay allow devices to connect from any network without port forwarding.

## Crates

| Crate                | Path         | Role                                                                                                                                                                                                                                                          |
| -------------------- | ------------ | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `remotesync-iroh`    | `iroh/`      | A copy of iroh 1.7.0 with RemoteSync's changes to path handling (`iroh/README.md`), published under its own name; its library is `iroh`. It is outside the workspace.                                                                                         |
| `remotesync-net`     | `net/`       | Transport: device identity, QUIC (quinn) and TCP/TLS for the local network and explicit `host:port` addresses, an iroh endpoint for all other paths, and NAT traversal (`punch`). Every connection yields one `Stream` type, carrying the `PathKind` it used. |
| `remotesync-coord`   | `coord/`     | Coordination protocol: wire types shared by server and client, device ID checks, capabilities, and the client that maintains a session with the server. Contains no application logic.                                                                        |
| `remotesync-core`    | `core/`      | Application engine, including `account.rs` (sign-in, devices and collaborators from the server).                                                                                                                                                              |
| `remotesync-input`   | `input/`     | Platform keyboard and mouse input.                                                                                                                                                                                                                            |
| `remotesync-desktop` | `desktop/`   | Input sharing and the Windows console agent, installed into the engine by the desktop app.                                                                                                                                                                    |
| `remotesync-server`  | `server/`    | Coordination server (accounts through GitHub OAuth, devices, presence, introductions, collaborations, enrollment keys) and the embedded relay. One binary, for Linux x86-64 and aarch64.                                                                      |
| `remotesync`         | `src-tauri/` | Desktop app and command-line interface.                                                                                                                                                                                                                       |
| `remotesync-cli`     | `cli/`       | Headless client: the engine without a graphical interface.                                                                                                                                                                                                    |

`net` and `coord` do not depend on `core`, so other Rust services can reuse them.
`net` uses iroh through `remotesync-iroh`, pinned to its exact version, which is iroh's.
`core` does not depend on `input` or `desktop`, so the headless client contains no input-sharing code.

## Identity

- Each device has an **Ed25519** key.
  The device certificate is self-signed with it, and the same key is the iroh secret key, so one key authenticates the device on every path:
  - **Device ID**: the BLAKE3 hash of the certificate (DER), displayed as `3FA9-1C07`.
  - **Endpoint ID** (iroh): the Ed25519 public key in that certificate.
- The certificate binds the two.
  Over iroh, a peer sends its certificate in `Hello`.
  The receiver verifies that the certificate's public key equals the authenticated endpoint ID, and derives the device ID from the certificate.
  No server is trusted for this mapping.
- Known devices are the server's device and collaborator lists, stored in `state.redb`: device ID, endpoint key, account, capabilities, and last local addresses.
  Devices therefore remain reachable on the local network while the server is unavailable.
  User settings are stored separately, in `config.toml`.

## Paths, in Order

1. **Local** (LAN): addresses discovered by mDNS, then remembered addresses.
   - Between two devices signed in to the account, a device that mDNS finds with a local path is reached through the local path of an iroh connection first (see [Local Path of iroh Connections](#local-path-of-iroh-connections)).
     If that connection does not form within 3 s, the other paths follow, in this order.
   - Otherwise over quinn (QUIC) with TCP fallback.
   - The QUIC connection is kept per address, with one stream per operation, until it fails or is unused for 90 seconds (`POOL_IDLE` in `net/src/transport.rs`), so periodic exchanges do not repeat the handshake.
   - On each later stream of a kept connection, the two peers first exchange one byte.
     A peer that accepts only one stream per connection never answers, and the operation goes on a new connection within 1.5 s, before anything is sent.
   - A TCP connection carries one operation.
2. **Punched** (`remotesync_net::punch`, `core/src/punched.rs`): quinn over a scrambled UDP socket, for networks that block QUIC (iroh's discovery and paths are QUIC) and for routers that change ports per destination.
   - Scrambling prefixes 4 random bytes and masks the first 32 bytes of the packet with a keyed hash of them.
   - The server's address responder (UDP 3478 and 3479, `ServerInfo::punch_ports`) reports each device's public address.
     Comparing the two answers shows whether the router keeps one port for all destinations.
   - Offers (`ClientMsg::Punch`, `ServerMsg::Punch`) carry these addresses and are forwarded under the same rules as introductions.
     Both peers then probe each other.
   - When one router changes ports, that peer opens 64 sockets towards the other peer's address, while the other peer sends to the ports of its IP address, each once and in random order, at about 3000 per second.
     A match occurs in 99% of attempts within 1.5 s (birthday paradox).
     An attempt lasts up to 8 s.
   - All attempts of a device share the 64 sockets (`punch::Pool`), because each probe names its attempt.
     The socket that meets leaves the pool to carry the connection, and a new one replaces it.
     The pool opens only after the offers show that a match is possible, and closes with the last attempt.
   - The app and the daemon raise their limit on open files at startup, as a margin above the macOS default of 256.
   - The connection is kept per device, with one stream per operation, until it fails or is idle for 10 minutes.
     A failure backs off for 5 minutes.
   - An address query without an answer is repeated at once from another socket.
     An attempt without an answer, from the address responder or from the other device, does not show that the path is blocked: it backs off for 5 seconds, doubled for each consecutive one up to 5 minutes.
   - While a connection runs over the relay, the device that opened it repeats the attempt in the background, within the same back-off.
   - **On the iroh connection.**
     When both offers say so (`Offer::iroh`), the socket that met becomes a path of the two devices' iroh connection (`net/src/punch/path.rs`), and no QUIC connection of its own is made.
     A connection on the relay moves to the punched path in place, operations in progress included, as the path selector prefers internet paths to the relay.
     Like a local path, a punched path is pinged every 0.5 s, which also keeps the routers' mappings open, and abandoned after 2 s without an answer; its socket is let go after 60 s without a packet from the other device.
     The account server passes the flag only from the version that knows it; through an earlier one, and with devices that do not set it, the punched socket carries a QUIC connection of its own as before.
     The relayed connection is then not interrupted when a punched path forms, and the next operation uses the punched path.
   - When both routers change ports, no punched path is possible.
3. **Direct** (iroh): hole-punched QUIC to devices of the account and to collaborators' devices introduced by the server.
4. **Relay** (iroh relay over HTTPS, TCP 443): when no direct path forms, or UDP is blocked.
   A relayed connection is upgraded to a direct one in place if NAT traversal later succeeds.

The path in use (`Kind` in `net/src/transport.rs`: QUIC, TCP, punched, local, direct or relay) is recorded with every transfer.
The UI shows where the other device is: local, internet or relay.
The selected path is available from iroh's `Connection::paths()` and `is_relay()`.

Endpoints are built with iroh's `Builder::empty()`, the RemoteSync relay only (`RelayMode::Custom`), and an in-memory address lookup filled by the coordination client.
No n0 DNS, pkarr or public relays are used.

**Tuning on iroh paths.**
Window and MTU settings apply through iroh's `QuicTransportConfig`.
Congestion control is noq's experimental Bbr3 (`REMOTESYNC_CC=cubic` reverts to Cubic).
Bbr3 is started afresh when a path has more to send after at least 1 s with less (`net/src/restart.rs`), and the earlier Bbr3 runs beside the fresh one for 2 s, the larger window and rate of the two applying.
After a loss, Bbr3 bounds its rate at 0.7 times the rate of that moment until it next probes, every 2 to 3 s of sending: on a connection that had carried little for minutes, a transfer between dragonfly and sunip-compute started at 13 MB/s for up to 3.6 s before reaching 117 MB/s.
The application cannot size iroh's UDP socket buffers.
This limitation matters less on internet paths than on fast local networks, for which iroh connections have a local path of RemoteSync's own.

### Local Path of iroh Connections

The local path (`net/src/local.rs`) is a custom transport of iroh, on a UDP socket of its own with buffers of 8 MB.
iroh is used through `remotesync-iroh`, which opens such paths after the handshake as well (`iroh/README.md`).

- **Announcement.**
  The account's iroh endpoint binds the socket on a free port, and mDNS announces that port in the TXT record `lp`.
  The addresses mDNS finds for a device, with its `lp` port, become custom addresses of iroh for that device (IPv4 only).
  A device found while a connection runs gets a local path on that connection, when this device opened it.
- **Order.**
  The path selector (`Order` in `net/src/remote.rs`) chooses a local path while one answers, then a direct path, the fastest of them, then the relay.
  Round-trip times are compared only within a class: a momentary delay on the local network never moves traffic onto the internet, and the relay carries traffic only when no other path answers.
- **Change of path.**
  A local path is pinged every 0.5 s, and abandoned after 2 s without an answer.
  Its traffic then moves to another path of the same connection, and an operation in progress continues.
  The abandoned path is opened again every second, and traffic returns to it once it answers.
  iroh keeps one IP path open beside the local path, so that a direct path remains to move to.
- **Compatibility.**
  A device without the `lp` record (an earlier version, or one not signed in) is reached as before.
  `REMOTESYNC_NO_LOCAL_PATH=1` leaves the local path out, for comparison.

## Transport on the Local Network

- **QUIC with TCP fallback.**
  Both carry the same TLS 1.3 identity and protocol.
  If a QUIC handshake does not complete within 2.5 s, the connection falls back to TCP, and that address uses TCP for the following 10 minutes.
  *Settings → Network → Transport* permits forcing either protocol.
  A device set to TCP only rejects incoming QUIC, and the caller switches immediately.
- **Tuning for lossy links** such as Wi-Fi: 8 MB UDP socket buffers and BBR congestion control.
  The window of BBR has a floor (`net/src/congestion.rs`): without it, a connection that carried little for a while needed up to several seconds to reach the speed of video again.
  The operating system defaults (768 KB/9 KB on macOS, 64 KB on Windows) drop bursts.
  The buffer sizes granted by the operating system are logged.
- **Overrides**, read at startup: `REMOTESYNC_CC=cubic` (the sender's setting applies), `REMOTESYNC_UDPBUF=<bytes>` and `REMOTESYNC_MTU=<bytes>`.
  `REMOTESYNC_RELAY_ONLY=1` disables direct paths, for relay measurements.
- **Performance.**
  QUIC avoids head-of-line blocking and survives network changes, at a higher CPU cost per byte: on loopback on an Apple-silicon Mac, approximately 260 MB/s, against 1.1 GB/s over TCP.
  TCP is preferable on 10 GbE links.
- **Peer loss** is reported as "Connection lost" within approximately 12 s over QUIC (keep-alive and idle timeout) and 30 s over TCP (keepalive probes).
  Cancellation is signalled to the peer.

## Coordination Server

- **Accounts.**
  Users sign in through GitHub OAuth.
  The web flow runs on the server, and the client secret is never sent to devices.
  Sign-in can be restricted to the members of one GitHub organization (`read:org`, verified at every sign-in and every 6 hours).
  The account key is the numeric GitHub user ID, since logins can be renamed.
- **Sign-in from a device.**
  Sign-in runs over the device's WebSocket.
  The server sends a nonce, which the device signs with its key (`Hello`).
  Without a valid session, the server sends a sign-in URL (`/v1/login/<state>`, which redirects to GitHub), and delivers the result over the same socket when the browser returns: a device session token, stored hashed and bound to that device key.
  The link can be opened on any device, which allows headless devices without a browser to sign in.
- **Enrollment keys** enroll managed devices.
  The server rejects an enrollment key from the app, which signs in only through GitHub.
  - A key (`rsk_<id>_<secret>`) is created on a user device of the account.
    The server receives and stores only the hash of the secret.
  - Each key has a name (at least 6 characters, unique among the account's keys), is spent by the first device that signs in with it, and expires after 1 hour to 30 days or never.
  - Failed attempts are rate-limited.
  - A key carries capabilities.
    The device it signs in becomes a managed device ([CAPABILITIES.md](CAPABILITIES.md)).
- **Sessions** are revocable per device.
- **Connection.**
  Each signed-in device maintains one WebSocket to the server (`/v1/ws`), carrying presence (online state, iroh endpoint ID, relay URL, direct addresses), the account's device list, the collaborator list and introductions.
  Reconnection uses backoff with jitter.
  A device may hold several connections at once (the app and a concurrent command).
  The newest connection that published an address is the one introduced.
  One-shot commands connect passively: they do not publish presence or accept connections.
- **Introductions.**
  When device A requests device B (same account, or a collaborator's device), the server sends each the other's endpoint address at the same moment, so both start NAT traversal together.
  The server never introduces devices of accounts that do not collaborate.
- **Collaborators.**
  Account A sends a request to B by GitHub login.
  The collaboration exists once B accepts.
  Either account may end it.
  Collaborators' devices receive contact access (chat and file offers).

## Relay

- The server embeds iroh-relay, which also answers the clients' latency probes, with an `AccessControl` hook backed by the server's database.
  A device is admitted when the relay handshake proves its key and it presents a valid session token for that device (`Authorization: Bearer`).
  Removing a device or revoking an account disconnects it from the relay immediately (`RelayService::clients().disconnect`).
- The iroh relay authorizes clients, not pairs.
  Two admitted devices of accounts that do not collaborate can exchange packets through it, but cannot connect: every RemoteSync endpoint rejects untrusted peers, and the traffic is end-to-end encrypted.
  Rejecting such pairs in the relay requires a patch to iroh-relay's forwarding (`server/clients.rs`, `send_packet`), which is not implemented.
- The relay carries only ciphertext (QUIC with TLS 1.3 between devices).

## Deployment

`remotesync-server setup` places all listeners on one hostname with one Let's Encrypt certificate:

- **API and relay** (HTTPS, TCP 443; `web.rs`).
  Requests for `/relay` go to iroh's relay service (`RelayService`, served on the same `MaybeTlsStream`).
  All other requests go to the API router.
  The relay's `/ping` and `/generate_204` probes are implemented by the server.
  Clients run iroh's QUIC address discovery against the relay's hostname, so the hostname must resolve to the server directly.
- **QUIC address discovery** (UDP 7842) must be directly reachable.
  Without it, devices cannot learn their public UDP address, and most NAT combinations remain relayed.
  The server tells clients whether it runs, and on which port (`ServerInfo::relay_quic_port`).
- **Address responder** (UDP 3478 and 3479), for punched paths (see [Paths, in Order](#paths-in-order)).
- **No proxied mode.**
  The relay, QUIC address discovery and the address responder must be reached directly, so a proxy in front of the API would not conceal the server.
  Without a proxy, no intermediary can read API traffic.
- **IPv4 and IPv6.**
  Listeners bind `[::]` as dual-stack sockets.
  On a host without IPv6, they bind IPv4 only.
  IPv4 clients of a dual-stack socket appear as IPv4-mapped addresses (`::ffff:a.b.c.d`) and are converted back to IPv4 wherever the server uses a client address.
- **Administration socket** (`/run/remotesync/admin.sock`): a Unix-domain socket accessible only to the service user and root, never exposed to the network.
  `remotesync-server tui` connects to it and receives JSON lines, one snapshot per second.
  Its actions, and the administrative commands, run through the server and take effect immediately.
  The commands open the database directly only when the server is stopped.
- **Database**: one [redb](https://www.redb.org) file (pure Rust, ACID), opened by one process at a time.
  Keys are text and records are JSON.
  Deleting an account or device cascades explicitly in code.

Installation and administration are described in [SERVER.md](SERVER.md).

## Trust Model

The server determines which devices belong to which account.
It observes accounts, device public keys, presence and addresses, and relays ciphertext.
It is able to block or delay traffic, but cannot read files or messages.

1. **Devices join by signing in.**
   Each device trusts the account's device list: every listed device whose certificate matches its key (`ids::device_id`) is a device of the account, with full access.
   Whoever controls the GitHub account or the server can therefore add a device.
   A device that appears after the first list is announced on the account's other devices (`UiEvent::NewDevice`), with an option to remove it.
2. **Approval.**
   A device that signs in with a GitHub device code or a token waits (`DeviceStatus::Pending`) until a user device of the account approves it, unless it is the account's first device.
   A device code can be phished, and any token able to read the user's profile would suffice.
   - Until approved, the device is listed only to itself and to the devices that can approve it (marked pending), cannot use the relay or be introduced, and can only rename itself.
   - Only user devices (signed in through GitHub, without capabilities) can approve devices, create enrollment keys and change capabilities.
     A managed device, such as a storage system or an instrument, cannot admit other devices.
   - Browser sign-ins and enrollment keys are approved immediately.
3. **Collaborators** come from the server's collaborator list.
   Their devices receive contact access (chat, and file offers accepted individually).
   The list can never reduce a device of the account to contact access, nor raise a collaborator's device to full access.
4. **Managed devices** accept only capabilities signed by the server's capability signing key (CSK), pinned at first sign-in ([CAPABILITIES.md](CAPABILITIES.md)).
   The server proves on every connection that it holds the CSK, and every device rejects a server that cannot ([PROTOCOL.md](PROTOCOL.md#device-to-server), 1.3).
5. **Pinning.**
   Every connection, including on the local network, must present exactly the certificate the list gives for that device ID.
   Any other certificate is rejected with a warning.
6. **Removal.**
   Removing a device revokes its sessions and relay access, and the account's other devices drop it.
   A removed device (sent `Denied`) deletes its records of the account's devices and collaborators.
7. **Offline operation.**
   The lists are stored in `state.redb`, so known devices continue to connect on the local network while the server is unreachable.
   Signing out deletes them.

## Messages and Offers to a Person

- **Chat** messages go to every device of the recipient (a collaborator, or "My devices").
  Each copy is delivered and retried independently, and the UI shows one message.
- **File offers** (`Target::Person`): the sender connects to all the recipient's devices at once and offers to each.
  The first `Accepted` wins, and the other connections are dropped, which removes the prompt from those devices.
  If all devices are offline, the offer fails immediately ("@maya is offline").
  If all devices decline, it reports "Declined".
- **Chat attachments sent as offers** (large attachments from a collaborator) also go to every device.
  The first device to fetch one receives it.
  The sender marks the other copies delivered and rejects a second fetch ("accepted on another of their devices").

## Chat History Across an Account's Devices

- **Copies.**
  A message in a conversation with a collaborator is copied to the account's other devices (`Request::ChatCopy`) once it settles (sent, received, offered, accepted or declined), with its attachment if the attachment is at most 2 MB (`chat::COPY_MEDIA_MAX`).
  A copy only advances a message's state (`Store::merge`: an offer can become received, never the reverse).
- **Catch-up.**
  After each sync exchange with another device of the account, the app requests all messages since the previous exchange (`Request::ChatCatchUp`), so a device that was offline receives the history, without attachments.
- **Large attachments** are fetched, when first opened, from whichever device of the account has the file (`Request::ChatMedia`).
- Conversations between devices of the same account ("My devices") are not copied: each device holds the messages it took part in.
