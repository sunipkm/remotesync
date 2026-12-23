# Protocol Payload Survey

This document is intended for developers reviewing the names and sentences that RemoteSync's protocols send.
When this survey was written, protocol 1.2 had not been released, so a rename cost nothing.
Edit the **Proposed** column: leave it blank to keep the current form, or write `-` to remove the item.

Two wire formats are in use:

- **Device ↔ server:** JSON over a WebSocket, without compression.
  Message names, field names and sentences all travel as text.
- **Device ↔ device:** postcard, which is binary.
  Field and message names never travel.
  Only string values do: refusal sentences and service names.

## 1. Where the Bytes Go

Short names matter less than how often the large messages are sent.

| What | Now | Proposed |
|---|---|---|
| `devices` | Sends the whole list of an account's devices on every change to any one of them (sleep, away, online, address). The server has 23 call sites. | |
| `contacts` | Sends every contact's whole device list to every contact on any change to one of their devices. | |
| `cert` in each DeviceInfo | Hex DER, about 600 characters per device. It is sent in both lists above, every time. The device ID is its BLAKE3 hash. | Send it once (in `introduce` or on request), or base64 it (saves a third). |
| `key`, device IDs | 64 hex characters, repeated in `connect`, `punch`, `rename` and so on. | Keep: needed to tell devices apart. |
| `addr.direct` | Every local address, as text. | |

A possible change is to send only what changed, for example `device {key, asleep}`, instead of the full list.
That change is larger than any rename below.

## 2. Message Names (`"t"` Tag)

### Device → Server

| Now | Fields | Proposed |
|---|---|---|
| `hello` | protocol, protocol_min_major, cert, name, platform, cli, asleep, away, proof, session, enroll_key, login_with | |
| `presence` | addr {key, relay, direct} | |
| `connect` | key | |
| `rename` | key, name | |
| `remove` | key | |
| `sleeping` | asleep | |
| `away` | away | |
| `set_away_minutes` | minutes | `away_time`? |
| `set_busy` | until_ms, reason | `busy`? (the same name as the server's reply) |
| `approve` | key | |
| `punch` | key, offer {session, addrs, hard} | |
| `invite` | login | |
| `answer` | account, accept | |
| `remove_contact` | account | `unfriend`? `drop`? |
| `block` | account | |
| `unblock` | account | |
| `sign_out` | — | |
| `create_key` | id, label, hours, hash, role | |
| `revoke_key` | id | |

### Server → Device

| Now | Fields | Proposed |
|---|---|---|
| `challenge` | nonce, info | |
| `login_required` | url | `login`? |
| `login_code` | url, code | |
| `logged_in` | session | |
| `welcome` | account, me, info | |
| `devices` | devices | |
| `contacts` | contacts {accepted [{account, devices}], invites_in, invites_out, blocked} | |
| `introduce` | addr, own | |
| `punch` | from, offer | |
| `keys` | keys [{id, label, expires_ms, created_ms, role}] | |
| `key_created` | id | |
| `away_minutes` | minutes | `away_time`? (one name both ways) |
| `busy` | until_ms, reason | |
| `admins` | admins | |
| `denied` | reason | see §4 |
| `error` | message | see §4 |

## 3. Field Names

| Now | Where | Proposed |
|---|---|---|
| `protocol_min_major` | hello, ServerInfo | `min_major`? |
| `busy_until_ms` | Account | `busy_until`? (all times are ms) |
| `busy_reason` | Account | |
| `last_seen_ms` | DeviceInfo | `seen`? |
| `expires_ms`, `created_ms` | keys | `expires`, `created`? |
| `until_ms` | set_busy, busy | `until`? |
| `relay_url` | ServerInfo | `relay`? |
| `relay_quic_port` | ServerInfo | `quic_port`? |
| `punch_ports` | ServerInfo | |
| `github_org` | ServerInfo | `org`? |
| `invites_in`, `invites_out` | contacts | |
| `enroll_key` | hello | |
| `login_with` | hello | |
| `status` (`pending`/`approved`) | DeviceInfo | `approved: bool`? |
| `role` (`both`/`sender`/`receiver`) | DeviceInfo, keys | |
| `platform` | DeviceInfo | |
| `cli` | DeviceInfo | |

Fields with default values can be left out when unset (`skip_serializing_if`).
That saves more than shortening names: `false`, empty lists and `null` are sent today.

## 4. Server Sentences

All of these travel as English text in `error {message}` or `denied {reason}`, and the app shows some of them as is.
One option is to send a short code (for example `banned`) and keep the wording in the app, next to the other UI text.
Write a code in **Proposed**, or new wording, or `-`.

### Shown to the User

| Now                                                                                                              | Proposed                                                                 |
| ---------------------------------------------------------------------------------------------------------------- | ------------------------------------------------------------------------ |
| This device was removed from the account.                                                                        |                                                                          |
| That enrollment key isn't valid (unknown, used up or expired).                                                   | ... is not valid (unknown, used, or expired).                            |
| This account has too many devices. Remove one first.                                                             | Devices limit exceeded. Remove a device first.                           |
| This device waits for approval on one of your others                                                             | This device requires approval from another personal device.              |
| A device renames itself: update RemoteSync to rename it from here                                                | Update RemoteSync: Device name is assigned on-device only.               |
| Do not disturb is limited to 24 hours                                                                            |                                                                          |
| This account is banned from this server.                                                                         |                                                                          |
| This account was deleted by the server's administrator.                                                          |                                                                          |
| This account was banned by the server's administrator.                                                           | [Is this not redundant?]                                                 |
| Your account is no longer allowed on this server (organisation membership).                                      | Invalid account: Organization membership revoked.                        |
| Sign in again: GitHub no longer accepts this server's token, so your organisation membership can't be confirmed. | Sign in again: Authentication token expired.                             |
| too many sign-ins in progress; try again shortly                                                                 | sign-in attempt quota exceeded: retry shortly                            |
| sign-in timed out                                                                                                |                                                                          |
| {name} is offline                                                                                                |                                                                          |
| Not permitted to connect to that device                                                                          |                                                                          |
| only a device that both sends and receives can approve devices                                                   | Only a device with send/receive permissions can approve new devices.     |
| only a device that both sends and receives can create enrollment keys                                            | Only a device with send/receive permissions can  create enrollment keys. |
| a service account's keys come from the server's administrator                                                    | Server administrator assigns service account keys.                       |
| too many enrollment keys; revoke some first                                                                      | Enrollment key quota exceeded: Revoke unused keys.                       |
| no live enrollment key “{which}” on that account                                                                 |                                                                          |
| Close this tab and return to RemoteSync. *(sign-in web page, not the protocol)*                                  |                                                                          |

### Only a Buggy or Hostile Client Sees These

| Now                                               | Proposed |
| ------------------------------------------------- | -------- |
| no hello                                          |          |
| expected hello                                    |          |
| proof of key failed                               |          |
| account gone                                      |          |
| too many messages                                 |          |
| unexpected message                                |          |
| presence for another key                          |          |
| too many addresses                                |          |
| no such invitation                                |          |
| enrollment keys are handled on the connection     |          |
| not a key request                                 |          |
| malformed enrollment key                          |          |
| no such device on this account                    |          |
| account {account} is not banned *(admin command)* |          |
| message too large                                 |          |

## 5. Device ↔ Device Strings (postcard)

| Now | Where | Proposed |
|---|---|---|
| only its owner's devices can browse it | node.rs (browse) | personal device access only|
| not a device of this account or a collaborator | node.rs | not associated with this account or a collaborator|
| only the account's own devices can do that | node.rs | only personal devices can perform this action|
| declined | node.rs (send refused) | |
| no service “{name}” here | service.rs | no service "{name}" present|
| Not allowed there | kvm.rs | Not allowed|
| Needs permission there | kvm.rs | Input permissions required|
| No such forward | tunnel.rs | invalid endpoint|
| {name} lets only your app devices in: `remotesync tunnel allow on` there for all | tunnel.rs | {name} only  allows personal devices by default: execute `remotesync tunnel allow on` to allow CLI devices |
| Listening on port {port} is not permitted there | tunnel.rs | |
| Port {port} is not permitted there | tunnel.rs | |

"Too old: update RemoteSync there" in kvm.rs is created locally and never sent.

### Service Names

Each one is sent when a stream opens.

| Now                      | Proposed |
| ------------------------ | -------- |
| remotesync.input/1       |          |
| remotesync.layout/3      |          |
| remotesync.layout/2      |          |
| remotesync.tunnel/1      |          |
| remotesync.rename/1      |          |
| remotesync.desk-in-use/1 |          |

The `remotesync.` prefix could be dropped (`input/1`), because only RemoteSync devices communicate with each other.
