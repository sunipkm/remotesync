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
| `remotesync-noq-proto`, `remotesync-noq`, `remotesync-iroh-relay` | `noq-proto/`, `noq/`, `iroh-relay/` | A copy of noq-proto 1.7.0 with RemoteSync's changes to congestion control, send buffers and the order of paths (`noq-proto/README.md`), and copies of noq 1.7.0 and iroh-relay 1.7.0, unchanged, that depend on it; published under their own names. They are outside the workspace. |
| `remotesync-net`     | `net/`       | Transport: device identity, the iroh endpoint every connection goes through (its local path, punched paths and the relay), TCP/TLS where UDP is blocked, and NAT traversal (`punch`). Every connection yields one `Stream` type, which reports its path.      |
| `remotesync-coord`   | `coord/`     | Coordination protocol: wire types shared by server and client, device ID checks, capabilities, and the client that maintains a session with the server. Contains no application logic.                                                                        |
| `remotesync-core`    | `core/`      | Application engine, including `account/` (sign-in, devices and collaborators from the server).                                                                                                                                                                |
| `remotesync-input`   | `input/`     | Platform keyboard and mouse input.                                                                                                                                                                                                                            |
| `remotesync-desktop` | `desktop/`   | Input sharing and the Windows console agent, installed into the engine by the desktop app.                                                                                                                                                                    |
| `remotesync-server`  | `server/`    | Coordination server (accounts through GitHub OAuth, devices, presence, introductions, collaborations, enrollment keys) and the embedded relay. One binary, for Linux x86-64 and aarch64.                                                                      |
| `remotesync`         | `src-tauri/` | Desktop app and command-line interface.                                                                                                                                                                                                                       |
| `remotesync-cli`     | `cli/`       | Headless client: the engine without a graphical interface.                                                                                                                                                                                                    |

`net` and `coord` do not depend on `core`, so other Rust services can reuse them.
`net` uses iroh through `remotesync-iroh`, pinned to its exact version: iroh's, with the last number raised for each change published since.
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

Every connection to another device is one iroh connection, which moves between paths while it runs: a transfer, a remote desktop session or a tunnel continues across a change of path.
Its paths, in the order the path selector prefers them (`Order` in `net/src/remote/paths.rs`):

1. **Local**: the local path of RemoteSync's own (see [Local Path](#local-path)), to the device's addresses on this network.
2. **Internet**: a punched path of our own (see [Punched Paths](#punched-paths)), or iroh's direct, hole-punched path; the faster of them when there are several.
3. **Relay** (iroh relay over HTTPS, TCP 443): only when no other path answers.

Round-trip times are compared only within a class: a momentary delay on the local network never moves traffic onto the internet, and the relay, which every device shares, carries traffic only when nothing else answers.

**TCP+TLS** (`net/src/transport/tcp.rs`) remains apart from the iroh connection, for networks that block UDP: it is tried last, to the device's addresses on this network, and carries one operation.

**Layers.**
Services ask for a stream to a device and use it, whatever its path.
The endpoint layer (`core`: the account, mDNS, the addresses on record) knows the devices: who each is, where it may be, whether it may connect; it tells the transport.
The transport (`remotesync_net::remote::Remote`) turns a device's key and addresses into a connection, chooses and changes its paths, punches paths of its own, and reports the path.

**Connecting** (`Remote::open`; `Node::connect` checks the device's identity and remembers its address):

- A device found by mDNS, or with an address on record or listed with a local path, is tried over the local path first, for up to 3 s, so that one that does not answer (a firewall) leaves time for the rest.
- A device online through the account server is then reached through the account: a punched path first when it is not on this network, then iroh's own paths and the relay.
- TCP to the device's addresses follows.

**The endpoint** (`core/src/node/endpoint.rs`) is bound once, when RemoteSync starts: its local path takes the listening port over UDP, beside TCP on the same port.
Signing in gives it the account's relay (`Remote::set_relay`), and signing out, a refusal or a change of server takes the relay away again; the endpoint and its local paths stay.
It admits the devices of the account and collaborators' devices, as the server lists them or as recorded from before, so that devices on one network reach each other while the server is out of reach.
A one-off command binds its own endpoint on an OS-assigned port, and serves no connections.

**One connection per pair of devices.**
Each operation opens a stream on a connection either device opened (`Remote::connect` looks for one of each), so two devices share one connection.
The device that opened a connection serves the streams the other opens on it, as the other serves those it accepted.
A connection is kept until it fails or is unused for 90 seconds (`POOL_IDLE`); on each stream after the first, the two devices first exchange one byte.

**The path signal.**
Each stream reports its path (`Stream::path`, a `PathWatch`): its kind (`Kind`: local, punched, direct, relay or TCP), where the other device is (local, internet or relay), and its address, now and as it changes.
The transport pushes each change from iroh's path events; services that care wait for changes (the connection test) or read the current value (remote desktop for the relay's limit, keyboard and mouse sharing for local links, transfers and the device list for their labels).
The path in use is recorded with every transfer, and the UI shows where the other device is.
A connection that falls back from a direct path to the relay brings a punch attempt at once, even if the earlier punched path was heard from only a moment before, and the relayed connection moves to the punched path in place if one forms.

Endpoints are built with iroh's `Builder::empty()`, the RemoteSync relay only, and an in-memory address lookup filled by the coordination client.
No n0 DNS, pkarr or public relays are used.

### Local Path

The local path (`net/src/local.rs`) is a custom transport of iroh, on a UDP socket of RemoteSync's own with buffers of 8 MB: iroh's own sockets cannot be sized, and fast local links overflow the operating systems' defaults (768 KB/9 KB on macOS, 64 KB on Windows).
The iroh library is used through `remotesync-iroh`, which opens such paths after the handshake as well (`iroh/README.md`).

- **Addresses.**
  A device's local paths are its private IPv4 addresses with its listening port, from three sources:
  the addresses mDNS finds for it (the port mDNS announces is the listening port);
  the addresses it was last reached at, over a local path or TCP (up to 4, kept with its record);
  and its private addresses among those the account server lists for it, with the port of its local path, which the device announces with its presence (`PeerAddr::local_port`).
  The second and third serve networks where mDNS does not get through.
- **On a running connection.**
  A local address learnt while a connection runs becomes a path of that connection, on the device that opened it.
- **Change of path.**
  A local path is pinged every 0.5 s, and abandoned after 2 s without an answer.
  Its traffic then moves to another path of the same connection, and an operation in progress continues.
  The abandoned path is opened again every second, and traffic returns to it once it answers.
  iroh keeps one IP path open beside the local path, so that a direct path remains to move to.
- **Measured** between dragonfly and server on gigabit Ethernet: 116 MB/s, the link's limit; a local path cut during a transfer moved it to the direct path within about 2 s, and back to the local path about 0.5 s after the cut ended.
- `REMOTESYNC_NO_LOCAL_PATH=1` leaves the local path out, for comparison.

### Punched Paths

Punched paths (`remotesync_net::punch`, and when to punch in `net/src/remote/punching.rs`) are paths of our own across the internet, for networks that block QUIC (iroh's discovery and paths are QUIC) and for routers that change ports per destination.

- Packets are scrambled: 4 random bytes first, and the first 32 bytes of the packet masked with a keyed hash of them.
- The server's address responder (UDP 3478 and 3479, `ServerInfo::punch_ports`) reports each device's public address.
  Comparing the two answers shows whether the router keeps one port for all destinations.
- The transport reaches the account server through a signalling interface (`remote::Signal`), which the endpoint layer implements (`core/src/punched.rs`): offers, introductions, the address responders, and whether the server connection is up.
- Offers (`ClientMsg::Punch`, `ServerMsg::Punch`) carry these addresses and are forwarded under the same rules as introductions.
  Both peers then probe each other.
  An offer that does not say it carries punched paths on the iroh connection (`Offer::iroh`, from an earlier version) is declined.
- When one router changes ports, that peer opens 64 sockets towards the other peer's address, while the other peer sends to 4500 ports of its IP address, in random order, at about 3000 per second.
  A match occurs in 99% of attempts within 1.5 s (birthday paradox).
  Each port takes an entry in the connection table of the sending peer's router, so a device searches for one peer at a time.
  An attempt lasts up to 8 s.
- All attempts of a device share the 64 sockets (`punch::Pool`), because each probe names its attempt.
  The socket that meets leaves the pool, and a new one replaces it.
  The pool opens only after the offers show that a match is possible, and closes with the last attempt.
- The socket that meets becomes a path of the two devices' iroh connection, on both sides (`net/src/punch/path.rs`): all punched sockets are one custom transport of iroh, registered when the endpoint is built.
  A newer punch to the same device replaces the earlier socket.
- A punched path is pinged every 2.5 s, which also keeps the routers' mappings open, and abandoned after 6 s without an answer; its socket is let go after 60 s without a packet from the other device.
- The app and the daemon raise their limit on open files at startup, as a margin above the macOS default of 256.
- After the n-th failed attempt in a row, the next waits 5 s + 2 s × (n − 1)^1.5, up to 5 minutes: 5, 7, 11, 15, 21, 27, 34, 42 s and so on, each at most about one and a half times the one before, and 5 minutes from the 29th.
  A device that was starting up or moving answers again soon, so the first attempts follow closely.
  An attempt that cannot work however often it is made (both routers change ports per destination, or the other device is an earlier version) waits 5 minutes at once.
  An address query without an answer is repeated at once from another socket.
- While a connection this device opened runs over the relay, it repeats the attempt in the background, within the same back-off.
- When both routers change ports, no punched path is possible.

### Tuning on iroh Paths

- Window and MTU settings apply through iroh's `QuicTransportConfig`: windows of 32 MB per stream and 64 MB per connection.
- **Traffic classes.**
  Each stream on a connection belongs to a traffic class, set as its QUIC stream priority, and the streams of a higher priority are sent first when the connection has more to send than its window admits.
  Streams of one priority take turns.

  | Priority   | Class       | Streams                                                                                                         |
  | ---------- | ----------- | --------------------------------------------------------------------------------------------------------------- |
  | `i32::MAX` | Real-time   | Remote desktop, calls and their video and screen sharing, keyboard and mouse                                      |
  | 10 000     | Interactive | SSH tunnels, the instrument bus, chat messages and receipts, browsing and search, the reachability exchange, latency measurement, and the control services |
  | 1 000      | Instrument  | Instrument streams (`remotesync.stream/1`), of records and of files                                              |
  | 99         | Bulk        | File transfers, chat attachments, speed measurement, and the services of other programs                         |

  A stream starts as Bulk, above QUIC's default priority of 0.
  The device that opens a stream sets the class from its request when it sends the request (`protocol::write_request`), and the device that accepts it sets the same class when it reads the request.
  A service's class follows from its name, whatever its version (`service::class_of`).
  A tunnel is Interactive while it is light, and Bulk while it carries a lot, so that a large copy over SSH gives way to typing, instrument streams and other sessions, and is not held to the 1 MB that an Interactive stream may have unacknowledged.
  Each device decides for what it sends: the tunnel may send 1 MB at once and 1 Mbit/s steadily, and returns to Interactive after about 4 s of near silence (`Stream::yield_when_heavy`).
  An SSH connection that several sessions share is one tunnel.
- **Congestion control by traffic class** (`net/src/classes.rs`), through RemoteSync's fork of noq-proto ([noq-proto/README.md](../noq-proto/README.md)), which gives the controller each packet's priority and lets it admit packets by priority.
  The controller is noq's Cubic, with room in its window for each class.
  - Real-time and Interactive go first within the window: Instrument and Bulk leave room in it for what they send, and the streams' priorities send them first.
    The room is their peak rate over 100 ms spans of the last 2 s, for one smoothed round trip, with a quarter more and 4 packets, at most half the window, so that a latency measurement's small messages take little of a transfer's room.
  - Instrument and Bulk share the rest of the window, Instrument first.
  - Nothing goes beyond the window, because the path's bottleneck queues every packet alike: real-time data admitted beyond the window, by 80 % of the bandwidth-delay product, waited up to 17 s behind bulk data through an emulated path of 60 Mbit/s and 20 ms.
  - The same controller on noq's Bbr3 kept a standing queue of about 350 ms on the path from linux-host to a Mac, and a remote desktop's frames stalled there for 1 to 5 s; on Cubic, the same session ran without a stall.
    Bbr3 started afresh after any spell of less to send than it could (`REMOTESYNC_CC=bbr3`, the earlier default) stalled the same session for 2 to 12 s at keyframes.
  - The fork's noq-proto sends the paths of a connection in turn.
    Unpaced, a busy first path otherwise left a new path's validation no turn, and a connection that was busy from its start never moved to a local path that opened meanwhile.
- *Settings → Network → Local Connection* chooses Automatic (iroh, then TCP), UDP only (iroh) or TCP only.
- **Overrides**, read at startup: `REMOTESYNC_CC=bbr3`, `cubic` or `newreno` (the sender's setting applies), `REMOTESYNC_UDPBUF=<bytes>` (the local path's buffers) and `REMOTESYNC_MTU=<bytes>`.
  `REMOTESYNC_RELAY_ONLY=1` disables direct paths, for relay measurements.
- **Peer loss** is noticed once none of a connection's paths answers, and over TCP within about 30 s (keepalive probes).
  Cancellation is signalled to the peer.

## Coordination Server

- **Accounts.**
  Users sign in through GitHub OAuth.
  The web flow runs on the server, and the client secret is never sent to devices.
  Sign-in can be restricted to the members of the server's GitHub organizations, any of them (`read:org`, verified at every sign-in and every 6 hours; organizations and memberships are records of the server, see [SERVER.md](SERVER.md)).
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
- **Address responder** (UDP 3478 and 3479), for punched paths (see [Punched Paths](#punched-paths)).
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
