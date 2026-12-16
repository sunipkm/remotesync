# Command-line devices: capabilities, sharing and streams

Design, for review. Steps 1–5 of §10 are built; streams (step 6) aren't. The
questions and answers that led to it are in the appendix, unchanged.

## Summary

- A device's **capabilities** say what may be done with it. They replace
  roles.
- The **sponsor** (the account that signed the device in) sets them; an
  **admin** can override them or take the device over.
- The **server** holds and signs them. Devices keep their signed rules, and
  each device checks the others'.
- **Accept** says who gets which of them: the sponsor's devices, other
  devices, collaborators. **SSH** is apart: the sponsor always, and the
  collaborators it picks.
- A **stream** carries messages from one device into files on another, laid
  out as `datastor` lays them out.

## 1. Capabilities

What the device can do at most. Who gets which of them is "Accept" (§4);
SSH is apart (§5).

| Capability | Meaning |
|---|---|
| `receive` | Takes files in (pushes, accepted offers). |
| `send` | Sends files out (pushes, offers). |
| `browse` | Its shares can be listed and read. |
| `tunnel <ports>` | Listening Ports: others may connect to these ports on it. |
| `listen <ports>` | Incoming Ports: others may open these ports on it, leading back to theirs. |
| `stream-in` | Others may open streams into it (see §7). |
| `ssh-out <devices>` | It may SSH into these devices; `none` or `any`. |

- **Hello** is the least an accepted device has: a hello, the reachability
  check-in, the connection and speed tests. It isn't a capability to switch
  off; a device not accepted at all gets nothing, not even a hello.
- **No chat** on command-line devices: no capability allows it.
- **Renaming** a command-line device is for its sponsor only.
- **Roles become presets**, and are still listed for 1.1 apps:
  `both` = receive, send, browse; `sender` = send; `receiver` = receive.
- **Naming devices** (`ssh-out`, Accept entries) is for command-line devices;
  people are picked as a whole (their app devices).

## Names

- A managed device's name is unique on its account (compared as host
  labels: `Lab NAS` and `lab-nas` are the same name); the server refuses
  a sign-in or rename that would repeat it.
- A collaborator's device is always written `name@sponsor`, in every
  command, `rss` included (`rss [user@]lab-nas@bob`); ssh sees it as
  `name.sponsor.rs.internal`. A bare name is one of your own devices.

## 2. Who sets them

- **The sponsor**: the account that made the enrollment key, from any of
  its personal devices: signed in through GitHub, app or terminal, without
  capabilities. A device signed in with a key is never a sponsor, whatever
  its capabilities.
- **Admins**: the accounts the server's operator tags as admins. They can
  change any device's capabilities, overriding the sponsor, and can take a
  device over: it moves to the admin's account, the admin becomes its
  sponsor, and the original sponsor can no longer change anything.
- **The device itself can't.** Settings on the device can only narrow its
  capabilities (refuse more), never widen them.
- **A new key**: a name and when it expires, then its capabilities page
  ("Basic" and "Advanced", nothing chosen; choosing under Basic marks the
  matching ones under Advanced). No key is made without capabilities: the
  server refuses empty ones, and the terminal command gives its role's.
- **Import** copies another command-line device's capabilities into the
  page (for a device or a new key), to replicate one instrument's setup on
  another; nothing is saved until Save or Create Key. Accept entries naming
  the device being edited are dropped.

## 3. Held by the server, signed

- The server keeps each device's capabilities and signs them with a key of
  its own (Ed25519). Devices learn the server's public key at first sign-in
  and keep it.
- The server sends changes as they're made; a device asks for its rules when
  it starts.
- A device keeps its signed rules on disk (`state.redb`), and the signed
  rules of the devices it deals with, as the server lists them. An edited
  copy fails the check and is ignored. Without the server, the last rules
  hold for up to 7 days; then the device takes no one in, SSH included,
  until the server confirms them again.
- Rules change only through the server, so devices don't show each other
  theirs: each already has the others' from the server's lists. A device
  it was never told about is refused.
- **A new key.** The server's administrator changes it with
  `remotesync-server rotate-caps-key`: the old key vouches for the new one,
  devices follow, and the server signs with it from its next restart. A
  key nothing vouches for (a lost database) isn't followed: until a device
  signs in again (the person, or a new enrollment key), capabilities
  signed with it aren't believed.
- Someone with root on a device can still change its program. What protects
  the others is that each device checks the device reaching it.

## 4. Accept: who gets which

- **Any**: the sponsor's app devices (not its command-line ones), with all
  the device's capabilities.
- **Selection**: nothing until chosen. Each entry gets its own subset of the
  device's capabilities:
  - **a person**, the sponsor included: their app devices, including ones
    added later. Others must be collaborators;
  - **one of the sponsor's command-line devices**, by name.

  For example: you: Receive, Browse; `instrument-1`: Receive; @alice: Hello
  only.
- **Command-line devices** reach a command-line device only as entries: the
  sponsor's own, one by one. A collaborator's command-line devices never do.
- The server sends each person only the entries that apply to them. A device
  that doesn't accept them doesn't appear for them at all.
- Removing an entry, or ending the collaboration, closes open connections at
  once.

## 5. SSH

Apart from Accept: what Accept says doesn't open or close SSH.

- **The sponsor** can always SSH in, from any of its devices.
- **SSH In** picks which collaborators can too: a Selection, none at first.
  There's no "any collaborator".
- The caller's `ssh-out` must name this device, if the caller has
  capabilities.
- The port the device's SSH server listens on (found as `rss` finds it) is
  SSH, even if Listening Ports cover it. SSH's own sign-in still applies.

## 6. Enforcement

- **The reached device decides.** It checks its Accept entry for the
  caller (or SSH In, for SSH) before anything opens, and refuses with a
  short reason.
- **The caller checks first**, so the UI doesn't offer what would be
  refused.
- `ssh-out` is checked on both sides: the target refuses a caller whose
  `ssh-out` doesn't name it.
- No device takes another's word for its permissions: only signed rules.

## 7. Streams

A stream carries messages from one device into files on another: `datastor`,
over the network.

- **Opening.** The sender opens a stream with:
  - a name (its service); one device can't have two streams of the same name
    open;
  - a format: binary (`FRME` frames), JSONL, or raw;
  - where files end: every UTC hour or day, every N messages, every N bytes,
    or one file per message;
  - whether finished days are packed into a tar.gz.
- **The receiver decides** whether to accept: `stream-in`, optionally limited
  to some senders, and limits on size and rate. Anyone may try.
- **Where files go.** The receiver has a repository (a folder). Each stream
  writes under `<repository>/<device name>@<device ID>/<name>/`, in
  `datastor`'s layout (`YYYYMMDD/YYYYMMDDHHMM.ext`, header frame first), so
  existing tools read the files.
- **Scope.** RemoteSync goes as far as `datastor` does today: messages into
  files in that layout. What the receiver does with them next (writing to a
  temporary place first, moving them elsewhere) is the receiver's own
  configuration, outside RemoteSync.
- **Delivery.** Every message has a sequence number. The receiver
  acknowledges messages as it receives them (one acknowledgement can cover
  a run of them). The sender keeps unacknowledged messages on
  disk, up to a limit; past it, the oldest are dropped. After a dropped
  link it resumes from the first unacknowledged one. Order is kept; the
  receiver drops repeats.

## 8. Protocol

All of it is part of 1.2, which is unreleased.

- **Device to server.**
  - `DeviceInfo` gains the signed capabilities and the sponsor; `role` stays,
    derived, for 1.1 apps.
  - `ServerInfo` carries the server's public signing key.
  - New messages: `set_caps {key, caps}` (Accept and SSH In are part of
    `caps`); `take_over {key}` (admins).
  - Contacts' device lists carry the Accept entries that apply to the person
    receiving them.
- **Device to device.**
  - Signed rules shown on connecting.
  - A new service, `stream/1`: open (name, format, boundaries), messages
    with sequence numbers, acknowledgements.

## 9. UI and commands

- Command-line devices show a terminal icon, and no keyboard and mouse
  arrangement (done).
- A device's page shows its capabilities, on a page of their own. For its
  sponsor: editing them, and Accept and SSH In (person or device, and what
  each gets).
- For admins, Settings → Managed Devices lists every managed device on the
  server as `name@sponsor`; each opens its whole capabilities, to edit, and
  Take Over (it moves to the admin's account; only capabilities valid there
  are kept).
- The new-key dialog with Basic and Advanced (§2).
- In a terminal, for the sponsor: `remotesync device caps <device> …` and
  `remotesync device accept <device> <person> …`.
- On a receiver: `remotesync stream repository <folder>`, and the streams
  coming in.

## 10. Build order

Each step its own commits, with tests, usable on its own.

1. **Capabilities on the server:** stored, signed, listed; roles derived;
   sponsor recorded.
2. **Enforcement** for files, browsing, tunnels and SSH, from the signed
   rules.
3. **Editing:** sponsor and admins, in the app and the terminal; admins'
   takeover; the new-key dialog.
4. **Accept and SSH In:** entries per person or device, collaborators
   included; renaming for the sponsor only; no chat on command-line
   devices.
5. **Signed rules on disk** (working without the server for 7 days), and
   a new signing key, vouched for by the old.
6. **Streams:** the service, the `datastor`-layout writer, the sender's
   on-disk queue and acknowledgements.

## Appendix: questions and answers

### Round 1

1. **Streams.** For a NAS sink, is a "stream" data piped into something on the sink (a socket, or a command's input) rather than files? That's a new service, with its own capability.
A stream receives messages (periodically or otherwise) that are then aggregated into files when some quota is met (periodic, aggregate number, aggregate size). Streams are unidirectional. If two devices want to send such messages to each other, sender will open the stream and send data to the receiver. The stream will be opened with how the stream will be concatenated and split into files. The receiver of a stream is ideally NASd.
2. **Grants to a person or to devices?** This draft grants to the person. Per-device grants are finer, but need re-granting each time they add a device.
Grant to a person. Device-to-device grants apply to CLI devices only.
3. **Who edits capabilities?** This draft says only the owner's app devices (and the admin for service accounts). Should a command-line device with `both` be able to edit others from a terminal?
CLI device sponsor/network admin edits capabilities.
4. **Defaults for new command-line devices.** Today's default is `both`, with tunnels from app devices. Keep that?
I suppose so - or, just open a menu with "basic" and "advanced", with nothing checked under basic. Selecting something on basic marks those for advanced. Starts empty - so user has to make a selection to save/apply.
5. **Chat on a command-line device.** No one reads it there. Leave it out of the presets?
Yes - I don't think CLI devices need chat.

### Round 2

6. **Rules kept on the device.** Kept on disk, the device works when it starts while the server is down; a grant revoked meanwhile still applies until it reconnects. Kept in memory only, it does nothing after a restart until the server answers. Proposed: on disk, unused past 7 days without the server.
Sure - on disk. May be with an asymmetric key (will be weird - allowed to decrypt but not encrypt) to prevent intentional/accidental tampering.

7. **Sponsor.** Proposed: the account that made the enrollment key, from any of its app devices; the network admin is the server's administrator, for any device. Should the sponsor also edit from a command-line device with full rights (a terminal)?
Yes. Sponsor on-boards the device, so they have full rights. But those can be overridden by the admin. The admin may also choose to remove the original sponsor and assign themselves as the sponsor, at which point the original sponsor can not change any settings.

8. **Which port is SSH.** Proposed: the port the device finds its SSH server on (as `rss` does now). Anything reaching that port needs `ssh-in`, even if the port is also granted as a tunnel.
Yes. 

9. **Stream capabilities.** Proposed: `stream-in` on the receiver (optionally limited to some senders) and `stream-out <devices>` on the sender, like `ssh-out`. When the receiver finishes a file: hand it to the sink's own file handling (NASd's intake), or only write it into a folder?
I think - stream capabilities should only be decided by the receiver. Anyone can try to create a stream - as long as the receiver allows it, it's good. The sender's job is only to send messages and pre-define the boundary conditions. Stream is basically a more elegant version of my `datastor` crate. 

10. **Outgoing limits for files.** `ssh-out` limits the sender. The same for files, e.g. `send-to <devices>` (an instrument that may push only to its NAS)? Or are the receivers' rules enough?  
Receivers' rules should be enough. SSH is a more sensitive scenario, sending files is often harmless.

### Round 3

11. **Tamper-proof rules (from 6).** "Allowed to decrypt but not encrypt" is a signature: the server signs each device's rules with a key of its own; devices check the signature with the server's public key, learned at first sign-in and kept. An edited file fails the check and is ignored. A bonus: a device can show its signed rules to another device, which checks them even when the server is down. (Someone with root on a device can still change its program; the protection that matters is that each device checks the others.) Sign rather than encrypt?
Yes.

12. **Which admin (from 7)?** The server's operator (the admin command on the server), the accounts tagged as admins in the app, or both? 
Server's operator has the power to tag and untag admins, so server admin does not need this capability.

13. **Admin as sponsor (from 7).** When the admin takes over a device, does it stay in the original account's device list (only its settings leave the sponsor's hands), or move to the admin's account?
Move to the admin's account.

14. **Streams like `datastor` (from 9).** The sender opens a stream with: a name, a format (binary `FRME` frames, JSONL, raw), and where files end (every UTC hour or day, every N messages, every N bytes, one per message), plus whether finished days are packed into a tar.gz. The receiver decides: who may open streams, where the files go, and limits (size, rate). Keep `datastor`'s on-disk layout exactly (`YYYYMMDD/YYYYMMDDHHMM.ext`, header frame first), so existing tools read the files?
Yes, keep datastor's on-disk layout. The "receiver" implementation of the stream will define a "repository" for where the stream outputs are stored. The receiver will store it in that location, under <device>/<service>/{datastor organization}. Every stream has to be named (service), and one device cannot open two streams with the same service.

15. **Streams when the link drops.** Best effort (messages sent while the link is down are lost), or every message arrives once: the sender keeps unsent messages (in memory or on disk, up to a limit) and sends them again, and the receiver drops repeats by sequence number?
Sender keeps unsent messages (on disk, up to a limit). Every "message" on the stream has to be acknowledged by the receiver (especially because of the UDP stream). The messages have to also maintain order.

### Round 4

16. **Any.** Proposed: Accept "Any" means every device of the sponsor's account, with all the capabilities; collaborators are only ever in a Selection. Or should "Any" include collaborators?
"Any" means every non-CLI device of the sponsor's account. "Selection" would mean none by default, and everything has to be specified. Sponsor's desktop or CLI devices + collaborators. 

17. **Your own devices under Selection.** Listed like any other entry ("you: Receive, Browse"), or a fixed "My devices" entry that's always there and can only be narrowed?  
Listed like any other entry.

18. **Devices as entries.** Round 1 said device-level rules are for command-line devices. So: in Accept and SSH In, a person can be picked as a whole, and a device only if it's a command-line device?
A person can be picked as a whole, but only from their non-CLI devices. Only sponsor's CLI devices get to talk to their, other CLI devices.

19. **SSH In for collaborators.** Selection only, or also "Any collaborator"?
Selection only.
