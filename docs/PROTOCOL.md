# Protocol Versioning

This document is intended for developers changing RemoteSync's wire protocols.
It defines how protocol versions are numbered, negotiated and protected by tests, and lists the changes in each version.

RemoteSync uses two protocols.
Each carries a `MAJOR.MINOR` version, independent of the release versions of the apps and the server.

| Protocol         | Between                                                                                    | Encoding                                                       | Defined in                              | Current |
| ---------------- | ------------------------------------------------------------------------------------------ | -------------------------------------------------------------- | --------------------------------------- | ------- |
| Device-to-device | Two devices (local QUIC or TCP, or iroh direct or relay)                                   | [postcard](https://postcard.jamesmunns.com/wire-format) frames | `core/src/protocol/mod.rs` (`PROTOCOL`) | 1.1     |
| Device-to-server | A device and the coordination server ([WebSocket](https://www.rfc-editor.org/rfc/rfc6455)) | JSON                                                           | `coord/src/proto/` (`PROTOCOL`)         | 1.8     |

The version type and the negotiation rule are defined in `coord/src/version.rs`.

Services carried by the device-to-device protocol, and the stream socket between programs and the RemoteSync daemon, are versioned separately ([Services](#services)).

## Rules

- A **minor** version is additive.
  Peers with the same major version always interoperate.
- A **major** version is breaking.
  Peers interoperate only if they share a major version.
- Each peer supports a range of major versions, `min_major..=current.major`.
  Peers use the newest major version both support, and the lower minor version when both are at that major version.
- A version that has not been released may still change.
  Every change made before its release belongs to it.
  Once released, its messages and fields are fixed.
- When peers share no major version, the user is told which peer to update.
  The failure is never silent, and never reported as a decoding error.

### Permitted Changes in a Minor Version

**Device-to-device (postcard).**
The postcard format encodes fields by position, without names, so:

- A new message kind is appended at the end of `Request` or `Msg`.
  An older device reads it as unknown and answers `Msg::Unsupported { version }`.
  The newer device then falls back, or tells the user to update the other device (`expect_msg` converts the answer into that error).
- Existing messages, and the structures they contain (`PushOffer`, `chat::Message` and others), never change.
  A new field requires a new message kind.
- A new reply kind may only answer a request kind added in the same version or later.
  An older device never sends that request, so it never receives a reply it cannot decode.

**Device-to-server (JSON).**

- New messages are permitted: an older peer reads an unknown `t` value as `Unknown` and ignores it.
- New fields must be optional (`#[serde(default)]`), so that an older peer ignores them.
- Capabilities (`Caps`, and an Accept entry and its part) keep the fields a device does not know, and send them back unchanged, so that a device editing capabilities does not remove a newer version's fields.
  The server rejects capabilities with fields it does not know, since it would sign permissions it cannot check.
  The server is therefore updated before the apps that use a new capability.
  A new kind of Accept entry, or any other new enum variant in capabilities, cannot be kept this way and requires a new major version.
- Renaming or removing a field or message, changing its meaning, or changing whether a field is required or optional, requires a new major version.

### Negotiation

**Device-to-device.**
Versions are negotiated in the TLS handshake, through [ALPN](https://www.rfc-editor.org/rfc/rfc7301).

1. Each device offers `remotesync/<major>` for every major version it supports, newest first.
2. The handshake selects the newest major version both offer, and every stream records it (`Stream::alpn`, `protocol::major_of`).
3. With no common major version, the handshake fails with TLS alert 120 (`no_application_protocol`).
   `transport::is_version_mismatch` recognizes the alert, and the app reports that the other device "runs a RemoteSync version that is incompatible with this one", and asks the user to "Update the older of the two".

The full version is also sent in `Hello` and in the [mDNS](https://www.rfc-editor.org/rfc/rfc6762) record (`v`).

**Device-to-server.**

1. The server's `challenge` carries its supported range (`info.protocol`, `info.protocol_min_major`).
2. The device checks the range before signing in.
   Without a common major version, it reports "the server does not support this version of RemoteSync: the server requires an update", or "the server requires a newer version of RemoteSync: update RemoteSync on this device".
3. The device keeps retrying, since either peer may be updated in the meantime.
4. The device's `hello` carries its supported range as well, and the server rejects a device outside its range.

### Tests

- `core/src/wire-v1.txt` pins the encoding of one sample of every device-to-device message kind.
  The test `wire_format_is_pinned` fails:
  - When a pinned line no longer matches, which indicates a breaking change and requires a new major version (and a new `wire-v2.txt`).
  - When a message kind has no pinned line.
    Append the printed lines and raise the minor version.
- `newer_messages_and_fields_are_tolerated` (`coord`) verifies that unknown JSON messages and fields are ignored.
- `versions_are_agreed_in_the_handshake` (`net`) verifies ALPN negotiation, and the reported failure, over QUIC and TCP.

### Raising the Major Version

1. Set `PROTOCOL.current` to `N.0`.
2. Keep `min_major` at the previous major version for as long as the previous messages remain supported.
   Peers then meet at the previous major version.
3. Raise `min_major` only when support for the previous major version ends.
4. Start `wire-vN.txt` for the new major version.

### Services

- A service opened over a device-to-device connection (`Request::Service`) carries its major version in its name: `remotesync.stream/1`, `remotesync.tunnel/1`, `remotesync.input/1`, `remotesync.rename/1`, `remotesync.guests/1`, `remotesync.bus/1` ([BUS.md](BUS.md)).
- A device that does not offer a service rejects it with "No service “<name>” present".
  The opening device reports the reason.
- A service changes within its version only in ways its older peers ignore.
  Any other change requires a new name, and a device that supports both versions registers both.
- The stream socket protocol, between programs and the RemoteSync daemon on one device, carries its version in its opening message ([STREAMS.md](STREAMS.md#stream-socket-protocol)).

## Changes

### Device-to-Device

**1.0**

- The first versioned protocol.
  Development builds counted up to 6, without negotiation.
- `Request::Service` opens streams for services of an application embedding the engine.

**1.1**

- `Request::Echo` echoes 8-byte pings, for latency measurement.
- `Request::Fill { bytes }` sends data, for download speed measurement.
- Both are limited to devices of the same account.

**Services**

- `remotesync.stream/1` carries streams of records and whole files from one device into files on another ([STREAMS.md](STREAMS.md#protocol)).

### Device-to-Server

JSON message names below are the values of the `t` field.

**1.0**

- The first versioned protocol.

**1.1**

- `ServerInfo`, in `challenge` and `welcome`, carries the server's release `version` and the `commit` it was built from, displayed under *Settings → About*.

**1.2**

*Sign-in and approval*

- `hello.login_with` requests sign-in with a GitHub device code or a GitHub token.
  For a device code, the server answers `login_code { url, code }`, which the user enters on GitHub, and then `logged_in`.
- Without `login_with`, the server sends the browser link.
- A device signed in with a device code or a token is `pending` until a user device of the account sends `approve { key }`, except for the account's first device.

*NAT traversal*

- `ServerInfo::punch_ports` and `punch { key | from, offer }` establish punched paths (scrambled UDP; see [DESIGN.md](DESIGN.md#punched-paths)); the device announces the UDP port of its local path in `presence` (`PeerAddr::local_port`).
  A device that does not answer is reached through iroh.

*Presence*

- `sleeping { asleep }`, and `hello.asleep` for reconnections during a dark wake, mark a device as asleep (`DeviceInfo::asleep`, with `online` false).
- `away { away }`, and `hello.away`, report that the device's user has been inactive for the account's away time (`DeviceInfo::away`).
  A device that sends neither counts as in use while online.
- `away_time { minutes }`, in both directions, carries the account's away time.
  The device sets it.
  The server stores it with the account and sends it after `welcome` and whenever it changes.
- `busy { until, reason }`, in both directions, carries Do Not Disturb: the end time (Unix milliseconds, at most 24 hours ahead; absent to end it) and an optional reason of at most 60 characters.
  The server stores it with the account, sends it to the account's devices after `welcome` and whenever it changes, and shows it to collaborators as `busy_until` and `busy_reason` on `Account`.

*Message size*

- The server sends each `DeviceInfo::cert` to each device once per connection, and omits it from later `devices`, `contacts` and `welcome` messages.
  The device restores it.
- Fields at their default value (false, 0, empty, `null`, role `both`) are omitted in both directions.

*Capabilities of managed devices* (`remotesync_coord::caps`; see [CAPABILITIES.md](CAPABILITIES.md))

- `DeviceInfo::caps` carries a managed device's capabilities, signed by the server with the key in `ServerInfo::caps_key`, over the exact JSON text of their body.
  The signed body names the device's account, which is its sponsor.
- `role` is derived from the capabilities.
- `create_key.caps` sets the capabilities granted by an enrollment key.
  A key without capabilities (from `rsadmin key create`) grants none: the device's role and settings apply.
- `set_caps { key, caps }` sets a managed device's capabilities.
  It is accepted from a user device of the device's account (its sponsor), or from a server administrator.
- `caps.accept` determines which callers receive which capabilities: `any` (the sponsor's user devices), or a `selection` of entries for people (their user devices) and for the sponsor's managed devices.
- `caps.ssh_in` lists the collaborators permitted to connect over SSH, in addition to the sponsor.
- A collaborator is sent a managed device only if an entry names them, signed again with only their part.
- `ServerInfo::caps_handover` carries the previous signing key's signature over the current one, after the administrator replaces the key.
  Devices follow a new key only with such a signature.

*Administration*

- `managed { accounts }` is sent to the user devices of server administrators: every managed device on the server, with its complete capabilities.
- `take_over { key }` moves a managed device, with its sessions, to the administrator's account.
  The device reconnects there.
  Only capabilities valid on that account are kept.

**1.3**

*Server identity*

- `challenge.server_proof` proves that the server holds its capability signing key (CSK): an Ed25519 signature by `ServerInfo::caps_key` over `SERVER_PROOF_CONTEXT` followed by 32 bytes exported from the TLS connection with the label `EXPORTER-remotesync-server-identity` ([RFC 8446, section 7.5](https://www.rfc-editor.org/rfc/rfc8446#section-7.5)).
  The exported bytes are unique to the connection, so a proof cannot be relayed to another connection.
- A device that has pinned a CSK verifies the proof before it sends `hello`, and rejects a server whose proof is missing or does not verify.
  Over plain TCP, which has no exported bytes, the server sends no proof and the device does not check one.
- `ServerInfo::caps_handovers` carries every handover, oldest first.
  Each handover vouches for the next handover's `prev`, and the last for `caps_key`.
  A device follows the chain from its pinned key, so it accepts a key replaced several times while it was offline.

**1.4**

*Capabilities* (see [CAPABILITIES.md](CAPABILITIES.md))

- `Caps` adds `stream_in`, `services`, `topics`, `commands` and `manage`.
  An Accept entry's part (`Gets`) adds `stream_in`, `services`, `topics` and `commands`.
- `services`, `topics` and `commands` are `none`, `any`, or `{"only": [...]}`, a list of at most 64 names of 1 to 64 bytes each, without spaces or control characters.
  Topics and commands match by prefix (`gps/` covers `gps/fix`).
  Services match by their whole name.

*Managers and fleets*

- A **manager** is a managed device with Manage.
  The devices signed in with enrollment keys it creates form its **fleet**.
- `DeviceInfo::manager` and `KeyInfo::manager` hold the key of the manager whose fleet the device or key belongs to.
- `create_key` from a manager creates a key for its fleet.
  The key requires capabilities, which may give Accept entries only to devices of the fleet or to the manager, and SSH Out only to devices of the fleet or the manager.
  They may not give Manage, SSH In, or Accept *Any*.
- `set_caps` is accepted from a manager for a device of its fleet, under the same rules, and for the manager itself, changing only its Accept entries for devices of its fleet.
- `revoke_key` from a manager revokes only keys it created.
  A `remove` from a manager removes only devices of its fleet.
- When a manager is removed or taken over, its fleet's devices remain on their account, without a manager.

**1.5**

*Collaborators*

- `contacts` gives a collaborator's user device whole only if the device lets the receiving person in, with `DeviceInfo::access`, that person's part.
  Any other user device of a collaborator carries only what messages and file offers require to reach it: `key`, `cert`, `status`, `online`, `away`, `addr` and `user`.
  Its `name` and `platform` are empty, and its `last_seen_ms` is 0.
- `guests` from a user device states every collaborator the device lets in, each as `{"account", "ssh", "ports"}`: SSH, other ports as text (`5432, 8000-8100`), or both.
  The device sends it after `welcome` and whenever the list changes.
  The server keeps the entries for collaborators of the device's account only, at most 256, each with at most 1024 bytes of ports.
  The server rejects `guests` from a managed device, whose capabilities state whom it lets in.
- The server sends `contacts` to a collaborator only when what that collaborator receives has changed.

**1.6**

*Owners*

- The administrator tag becomes the Owner role: `Account::admin` is now `owner`, and `admins` is now `owners`.
  Devices read the earlier names too.
  An Owner is an Admin of every organization, whom any user may invite, and who cannot be blocked.

*Organizations*

- `orgs` lists the GitHub organizations of the device's account on the server, sorted by login, each as `{"id", "login", "admin", "inviter", "invites", "settings", "staff"}`.
  `admin` states that the account is one of the organization's Admins: one of its owners on GitHub, appointed, or an Owner of the server.
  `inviter` states that the account is one of its Inviters.
  `invites` states that the server holds a token that invites members to it.
  `staff`, to an Admin only, lists its Admins and Inviters as `{"account", "admin", "inviter"}`.
  The server sends `orgs` after `owners` in the welcome, and again whenever the account's memberships, roles, or an organization's settings or token change.
- `settings` holds `direct_messages`, `everyone_group`, `groups_by_admins`, `directory_for_admins` and `vetted`.
  The server enforces `direct_messages`, `directory_for_admins` and `vetted`; the others are kept for later versions.
- `directory` from a user device asks for a page of an organization's members: `{"id", "org", "query", "page"}`, with pages counted from 0.
  The server answers with `directory` carrying the same `id`, the members as `{"account", "admin", "inviter"}`, and `more` when further pages follow.
  A page holds at most 50 members, sorted by login.
  The members listed are the accounts that have signed in, without service accounts, whose login or name contains `query` without regard to case.
  A query is at most 256 bytes.
- The server answers `directory` with `error` set, and no members, when the request comes from a managed device, when the account isn't a member of the organization, or when `directory_for_admins` is set and the account isn't an Admin.
- `set_role` from an Admin's user device gives a member a role, or none: `{"org", "account", "role"}`, with `role` `admin`, `inviter` or absent.
  An owner of the organization on GitHub is always an Admin.
- `org_settings` from an Admin's user device replaces an organization's settings: `{"org", "settings"}`.
  The server sends `orgs` to every member's devices afterwards.

*Collaborators*

- On a server with organizations, `invite` reaches only an account that shares an organization with the inviter, or an Owner; an Owner's reaches anyone signed in.
  The server answers alike for every other login, signed in or not.
- On a server without organizations, `invite` for a login that has not signed in is accepted as any other, if GitHub has a user with that login.
  The invitation waits for that user's first sign-in, and `contacts` lists it among `invites_out` meanwhile, with the account ID and login GitHub gives.
  The server answers the same whether or not the person has signed in, so that an invitation doesn't reveal who uses the server.
- `converse` from a user device begins a conversation with another member of an organization, without an invitation: `{"account", "org"}`.
  It is refused unless both accounts are members of `org` and its `direct_messages` is set.
  The two accounts become collaborators, and both receive `contacts`.
  If the other account blocked the sender, nothing happens, and the sender is not told.
- A collaboration begun with `converse` ends when the two accounts no longer share an organization, unless either of them also invited the other.
  Until then, its entry in `contacts` carries `org`, the ID of an organization the two share.
  An `invite` from either side removes `org` at once, and the collaboration then stays.
- An entry of `contacts` carries `admin` when that collaborator is an Admin of an organization both accounts belong to.

*Invitations to an organization*

- `invite_member` from a user device invites someone to an organization on GitHub: `{"id", "org", "invitee"}`, with `invitee` a GitHub login or an email address.
  The server answers with `invited` carrying the same `id`: sent to GitHub, `pending` (a request waiting for vetting), or refused with `error`.
- A member's invitation is sent at once when the organization's `vetted` is unset, or when the member is one of its Admins or Inviters.
  Otherwise it becomes a request.
- `requests` lists, after `orgs` in the welcome and whenever they change, the pending requests the account decides (`to_decide`) and those it asked for in the last 30 days (`mine`).
  A request is `{"id", "org", "from", "invitee", "created_ms", "state"}`, with `state` one of `{"s": "pending"}`, `{"s": "sent", "by"}`, `{"s": "declined", "by"}`, `{"s": "failed", "by", "why"}` and `{"s": "expired"}`.
- A request is decided by the organization's Admins and Inviters, or by the server's Owners when it has none.
- `decide` from one of them approves or declines a request: `{"request", "approve"}`.
  The first decision holds: the server applies decisions one at a time, and answers a later one with `error` naming who decided first.
  An approved request is sent to GitHub then; if GitHub refuses it, its state becomes `failed`, and the approver receives `error`.
- A request not decided within 30 days expires.

**1.7**

- `name { name }` from a user device sets the account's display name, at most 64 characters, or clears it when `name` is absent.
  The server trims it and removes control characters; a name left empty clears it.
- The server stores the display name with the account, apart from the GitHub profile name, which each sign-in renews.
- `Account::name` carries the display name when one is set, and the GitHub profile name otherwise, wherever an account appears.
- `name { name, github }` from the server carries the display name as set, and the GitHub profile name, to the account's devices after `busy` in the welcome and whenever the display name changes.
  The server then sends `contacts` to the account's devices and to its collaborators.

**1.8**

- A managed device's capabilities carry `desktop`, Remote Desktop: `none` (absent), `view` or `control`, in `Caps` and in each Accept entry's `Gets`.
  A caller gets the lesser of its entry's and the device's.
  The sponsor's user devices control the device's screen whatever `desktop` says.
- A server before 1.8 refuses capabilities that carry `desktop`, as it refuses every field it does not know.
- `hello` and `DeviceInfo` carry `host`: a host device, a managed device whose screen others view and control through remote desktop, with no app on it.
  The device states it each time it connects, as it states `cli`.
