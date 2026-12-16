# Protocol versions

RemoteSync speaks two protocols. Each has its own version, `MAJOR.MINOR`, independent of the
app's and the server's release versions:

| Protocol | Between | Encoding | Defined in | Now |
|---|---|---|---|---|
| Device-to-device | two devices (LAN QUIC/TCP, or iroh direct/relay) | postcard frames | `core/src/protocol.rs` (`PROTOCOL`) | 1.1 |
| Device-to-server | a device and the coordination server (WebSocket) | JSON | `coord/src/proto.rs` (`PROTOCOL`) | 1.2 |

The version type and the agreement rule are in `coord/src/version.rs`.

## The rules

- A **minor** version only adds. Sides with the same major always talk.
- A **major** version breaks. Sides talk only if they share a major. Each side speaks a window
  of majors, `min_major..=current.major`. They use the newest major both speak, and the
  smaller minor when both are at that major.
- When two sides share no major, the user is told which one to update. Nothing fails silently,
  and the error isn't an obscure decoding failure.

### What a minor version may do

**Device-to-device (postcard).** postcard encodes by position, with no field names, so:

- a new message kind is appended at the end of `Request` (or `Msg`). An older device reads it
  as unknown and answers `Msg::Unsupported { version }`. The newer device then knows to fall
  back, or tells the user to update the other device (`expect_msg` turns it into that error).
- existing messages, and the structs inside them (`PushOffer`, `chat::Message`, …), never
  change. A new field means a new message kind.
- replies a 1.0 device doesn't know may only answer requests it doesn't know either.

**Device-to-server (JSON).**

- New messages are fine: an older side reads an unknown `t` as `Unknown` and ignores it.
- New fields must be optional (`#[serde(default)]`): an older side ignores them.
- Renaming or removing a field or message, or changing what one means, is a new major.

### How versions are agreed

**Device-to-device.** In the TLS handshake (ALPN): each side offers `remotesync/<major>` for
every major it speaks, newest first, and the handshake picks the newest both offer. Every
stream records it (`Stream::alpn`, `protocol::major_of`). With no common major, the handshake
fails with TLS alert 120. `transport::is_version_mismatch` recognises that, and the app says:
"… runs a RemoteSync that can't talk to this one: update the older of the two". The full
version travels in `Hello` and in the mDNS record (`v`).

**Device-to-server.** The server's `Challenge` carries its window (`info.protocol`,
`info.protocol_min_major`). The device checks it before signing in, and if there's no common
major it keeps retrying with a clear message: "the server is too old …, ask its administrator
to update it", or "… update this app". Either side may be updated meanwhile, so it keeps
trying. The device's `Hello` carries its window too, and the server refuses a device outside
its own.

### What guards the rules

- `core/src/wire-v1.txt` pins the encoding of one sample of every device-to-device message
  kind. The test `wire_format_is_pinned` fails:
  - when a pinned line no longer matches: a breaking change, which needs a new major (and a new
    `wire-v2.txt`);
  - when a message kind isn't pinned yet: append the printed lines and raise the minor version.
- `coord`'s `newer_messages_and_fields_are_tolerated` checks that unknown JSON messages and
  fields are skipped.
- `net`'s `versions_are_agreed_in_the_handshake` checks the ALPN agreement, and the plain
  failure, over QUIC and TCP.

### Raising a major

Bump `PROTOCOL.current` to `N.0`. Keep `min_major` at the old major for as long as the old
messages are still understood (both sides then meet at the older major), and only raise it
when support for the old major ends. Start `wire-vN.txt` for the new major.

## Changes

### Device-to-device

- **1.0**: the first versioned protocol (development builds counted up to 6, unnegotiated).
  Includes `Request::Service`, streams for a host program's own services.

- **1.1**: `Request::Echo` (8-byte pings echoed, for latency) and `Request::Fill { bytes }`
  (download speed), for speed tests. Own devices only; a 1.0 device answers `Unsupported`.

### Device-to-server

- **1.0**: the first versioned protocol.
- **1.1**: `ServerInfo` (in `Challenge` and `Welcome`) also carries the server's release
  `version` and the `commit` it was built from, for the app's *Settings → About*. Empty from
  1.0 servers; 1.0 apps ignore them.
- **1.2**: `Hello.login_with` asks to sign in with a GitHub device code (the server answers
  `LoginCode { url, code }` for the person to enter, then `LoggedIn`) or a GitHub token. A
  device signed in either way is `Pending` until an approved device of the account sends
  `Approve { key }` (the account's first device excepted); only 1.2 apps are shown pending
  devices. `ServerInfo::punch_ports` and `Punch { key | from, offer }` set up direct paths of
  the devices' own (scrambled UDP; see `docs/DESIGN.md`); a device that doesn't answer (older)
  is simply reached through iroh. `Sleeping { asleep }` (and `Hello.asleep`, for a dark wake's
  reconnection) marks a device asleep: `DeviceInfo::asleep`, and `online` false, so older apps
  just see it offline.
  Absent from older apps, so they get the browser link; a 1.1 server ignores it, so a newer
  app asking it for a code gets a link instead.
  `Away { away }` (and `Hello.away`) says a device's user hasn't used it for the account's away
  time (`DeviceInfo::away`), kept with the account: `away_time { minutes }` both ways (set by
  the device; sent by the server after `welcome` and when it changes). Apps that don't say count
  as in use while online. `busy { until, reason }` both ways: Do not disturb until then (Unix
  ms, at most 24 h ahead; absent to end it), with an optional reason of at most 60 characters.
  The server keeps it with the account, sends it to the account's devices after `welcome` and
  when it changes, and shows it to contacts as `Account` `busy_until` and `busy_reason`. A
  server that sends neither `away_time` nor `busy` doesn't keep them: apps then don't offer
  them.
  To a 1.2 device the server sends each `DeviceInfo::cert` once per connection, leaving it out
  of later `devices`, `contacts` and `welcome` messages; the device fills it back in. Fields at
  their default (false, 0, empty, `null`, role `both`) are left out, both ways; every such field
  was already optional in 1.1.
  Command-line devices have capabilities (`remotesync_coord::caps`; docs/proposals/cli-devices.md):
  `DeviceInfo::caps`, signed by the server with the key in `ServerInfo::caps_key`, over the exact
  JSON text of their body. `role` is derived from them, for 1.1 apps. An enrollment key gives
  `CreateKey.caps`; a key without (and devices signed in before) has none: its role and the
  device's own settings decide, as before. `set_caps {key, caps}` sets them on a command-line
  device, from a full device of the account other than the device itself (its sponsor), or an
  admin. The signed body names the device's account (its sponsor). `caps.accept` says who gets
  which (`any`: the sponsor's app devices; or a `selection` of entries for people and the
  sponsor's command-line devices), and `caps.ssh_in` the collaborators who may SSH in besides the
  sponsor. A collaborator is sent a command-line device only if it names them, signed again with
  only their part. `ServerInfo::caps_handover`: the previous signing key's signature over the
  current one, after the administrator changed it; devices follow only such a key. To an admin's
  personal devices: `managed {accounts}`, every managed device on the server with its whole
  capabilities; `take_over {key}` moves one to the admin's account (its sessions too: it
  reconnects there), keeping only capabilities valid on that account.
