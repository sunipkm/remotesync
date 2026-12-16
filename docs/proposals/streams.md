# Streams

This document is a proposal, not yet implemented.
It is intended for developers working on RemoteSync.
It extends the capabilities of managed devices ([CAPABILITIES.md](../CAPABILITIES.md)).

A stream carries messages from one device into files on another device, in the layout produced by the `datastor` crate.

## Opening a Stream

The sender opens a stream with:

- a name (its service); a device cannot open two streams with the same name;
- a format: binary (`FRME` frames), JSONL, or raw;
- a file boundary: every UTC hour or day, every N messages, every N bytes, or one file per message;
- whether finished days are packed into a tar.gz archive.

## Acceptance

- The receiver alone decides whether to accept a stream, through a new capability, `stream-in`, optionally limited to some senders, with limits on size and rate.
- Any device may attempt to open a stream.

## Storage

- The receiver has a repository (a folder).
  Each stream writes under `<repository>/<device name>@<device ID>/<name>/`, in the `datastor` layout (`YYYYMMDD/YYYYMMDDHHMM.ext`, header frame first), so existing tools read the files.
- RemoteSync's responsibility ends where `datastor`'s does today: writing messages into files in that layout.
  Further handling (writing to a temporary location first, or moving files elsewhere) is configured on the receiver, outside RemoteSync.

## Delivery

- Every message has a sequence number.
- The receiver acknowledges messages as it receives them; one acknowledgement can cover a range.
- The sender stores unacknowledged messages on disk, up to a limit; beyond the limit, the oldest are dropped.
- After a connection loss, the sender resumes from the first unacknowledged message.
- Order is preserved, and the receiver discards duplicates.

## Protocol

- A new device-to-device service, `stream/1`: opening (name, format, boundaries), messages with sequence numbers, and acknowledgements.
- The `stream-in` capability is added to the signed capabilities.

## Commands

- On a receiver: `remotesync stream repository <folder>` sets the repository, and incoming streams are listed.

## Implementation

1. The `stream/1` service and the `stream-in` capability.
2. The writer for the `datastor` layout.
3. The sender's on-disk queue and acknowledgements.

## Appendix: Design Questions and Answers

The questions and answers that led to this design and to the capabilities of managed devices ([CAPABILITIES.md](../CAPABILITIES.md)), unchanged.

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
