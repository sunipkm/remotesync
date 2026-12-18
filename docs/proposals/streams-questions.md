# Streams: Design Questions and Answers

This document is intended for developers of RemoteSync.
It records the questions that led to the design of streams ([STREAMS.md](../STREAMS.md)) and of the capabilities of managed devices ([CAPABILITIES.md](../CAPABILITIES.md)).
Each question is followed by the maintainer's answer, quoted as given.
The reference documents state the resulting design; where they differ from an answer here, the reference documents apply.

## Round 1

1. **Streams.** For a NAS sink, is a "stream" data piped into something on the sink (a socket, or a command's input) rather than files?
   That would be a separate service, with a separate capability.

   > A stream receives messages (periodically or otherwise) that are then aggregated into files when some quota is met (periodic, aggregate number, aggregate size).
   > Streams are unidirectional.
   > If two devices want to send such messages to each other, sender will open the stream and send data to the receiver.
   > The stream will be opened with how the stream will be concatenated and split into files.
   > The receiver of a stream is ideally NASd.
2. **Grants to a person or to devices?** This draft grants to the person.
   Per-device grants are finer, but require a new grant each time the person adds a device.

   > Grant to a person.
   > Device-to-device grants apply to CLI devices only.
3. **Who edits capabilities?** This draft says only the owner's app devices (and the admin for service accounts).
   Should a command-line device with `both` be able to edit others from a terminal?

   > CLI device sponsor/network admin edits capabilities.
4. **Defaults for new command-line devices.** The default is `both`, with tunnels from app devices.
   Should that default remain?

   > I suppose so - or, just open a menu with "basic" and "advanced", with nothing checked under basic.
   > Selecting something on basic marks those for advanced.
   > Starts empty - so user has to make a selection to save/apply.
5. **Chat on a command-line device.** Chat on a command-line device has no reader.
   Should the presets omit it?

   > Yes - I don't think CLI devices need chat.

## Round 2

6. **Rules kept on the device.** Kept on disk, the device works when it starts while the server is down; a grant revoked meanwhile still applies until it reconnects.
   Kept in memory only, it does nothing after a restart until the server answers.
   Proposed: on disk, unused past 7 days without the server.

   > Sure - on disk.
   > May be with an asymmetric key (will be weird - allowed to decrypt but not encrypt) to prevent intentional/accidental tampering.

7. **Sponsor.** Proposed: the account that made the enrollment key, from any of its app devices; the network admin is the server's administrator, for any device.
   Should the sponsor also edit from a command-line device with full rights (a terminal)?

   > Yes.
   > Sponsor on-boards the device, so they have full rights.
   > But those can be overridden by the admin.
   > The admin may also choose to remove the original sponsor and assign themselves as the sponsor, at which point the original sponsor can not change any settings.

8. **Which port is SSH.** Proposed: the port the device finds its SSH server on (as `rss` does now).
   Anything reaching that port needs `ssh-in`, even if the port is also granted as a tunnel.

   > Yes.

9. **Stream capabilities.** Proposed: `stream-in` on the receiver (optionally limited to some senders) and `stream-out <devices>` on the sender, like `ssh-out`.
   When the receiver finishes a file: hand it to the file handling of the sink (NASd's intake), or only write it into a folder?

   > I think - stream capabilities should only be decided by the receiver.
   > Anyone can try to create a stream - as long as the receiver allows it, it's good.
   > The sender's job is only to send messages and pre-define the boundary conditions.
   > Stream is basically a more elegant version of my `datastor` crate.

10. **Outgoing limits for files.** `ssh-out` limits the sender.
   The same for files, e.g. `send-to <devices>` (an instrument that may push only to its NAS)?
   Or are the receivers' rules enough?

   > Receivers' rules should be enough.
   > SSH is a more sensitive scenario, sending files is often harmless.

## Round 3

11. **Tamper-proof rules (from 6).** "Allowed to decrypt but not encrypt" is a signature: the server signs each device's rules with a signing key; devices check the signature with the server's public key, learned at first sign-in and kept.
   An edited file fails the check and is ignored.
   In addition, a device can show its signed rules to another device, which checks them even when the server is down.
   A user with root access to a device can still change its program; the protection that matters is that each device checks the others.
   Should the rules be signed rather than encrypted?

   > Yes.

12. **Which admin (from 7)?** The server's operator (the admin command on the server), the accounts tagged as admins in the app, or both?

   > Server's operator has the power to tag and untag admins, so server admin does not need this capability.

13. **Admin as sponsor (from 7).** When the admin takes over a device, does it stay in the original account's device list (only its settings leave the sponsor's hands), or move to the admin's account?

   > Move to the admin's account.

14. **Streams like `datastor` (from 9).** The sender opens a stream with: a name, a format (binary `FRME` frames, JSONL, raw), and where files end (every UTC hour or day, every N messages, every N bytes, one per message), plus whether finished days are packed into a tar.gz.
   The receiver decides: who may open streams, where the files go, and limits (size, rate).
   Keep `datastor`'s on-disk layout exactly (`YYYYMMDD/YYYYMMDDHHMM.ext`, header frame first), so existing tools read the files?

   > Yes, keep datastor's on-disk layout.
   > The "receiver" implementation of the stream will define a "repository" for where the stream outputs are stored.
   > The receiver will store it in that location, under <device>/<service>/{datastor organization}.
   > Every stream has to be named (service), and one device cannot open two streams with the same service.

15. **Streams when the link drops.** Best effort (messages sent while the link is down are lost), or every message arrives once: the sender keeps unsent messages (in memory or on disk, up to a limit) and sends them again, and the receiver drops repeats by sequence number?

   > Sender keeps unsent messages (on disk, up to a limit).
   > Every "message" on the stream has to be acknowledged by the receiver (especially because of the UDP stream).
   > The messages have to also maintain order.

## Round 4

16. **Any.** Proposed: "Any" under Accept means every device of the sponsor's account, with all the capabilities; collaborators are only ever in a Selection.
   Or should "Any" include collaborators?

   > "Any" means every non-CLI device of the sponsor's account.
   > "Selection" would mean none by default, and everything has to be specified.
   > Sponsor's desktop or CLI devices + collaborators.

17. **The person's devices under Selection.** Listed like any other entry ("you: Receive, Browse"), or a fixed "My devices" entry that is always present and can only be narrowed?

   > Listed like any other entry.

18. **Devices as entries.** Round 1 said device-level rules are for command-line devices.
   Should Accept and SSH In then permit a person as a whole, and a single device only if it is a command-line device?

   > A person can be picked as a whole, but only from their non-CLI devices.
   > Only sponsor's CLI devices get to talk to their, other CLI devices.

19. **SSH In for collaborators.** Selection only, or also "Any collaborator"?

   > Selection only.

## Round 5

20. **Whole files and records (from the NASd ingest plan).** Instruments produce whole files, which a different protocol would deliver; streams carry records only?

   > No - instruments can produce whole files, as well as messages. e.g. an instrument can have a camera to take pictures, which are transmitted as whole files.
   > It can also have a GPS, that reports once a second, temperature sensors, that report with some cadence.
   > Those records would have to be aggregated to a temporary file somewhere and then moved to the sequential storage.

## Round 6

21. **Boundaries for whole files (from 20).** Whole files arrive individually, each keeping its path; no grouping?

   > Boundaries should apply to files too.
   > Files are individual, but depending on their stamp (whether NTP/local GPS timestamp is available or not - this is something that remotesync has to learn how to do from comic-dashboard, rely on time on the file or time of arrival in nasd), we can group files - e.g. for camera images probably do a daily rollover to a new directory.

## Round 7

22. **Who decides on data organization, NASd or the instrument?** Proposed: the instrument decides the inside of a stream (names, format, boundaries, file names); NASd decides the outside (which streams it accepts, and from whom, within which limits, and where each stream's files go), never reading or reorganizing the contents.

   > Okay, let's agree on the split.

## Round 8

23. **Where records are aggregated into files.** On the sender, sending closed files (one delivery path, but delayed until each file closes), or on the receiver?

   > How about - records are sent immediately but a small log of records are kept on-device.
   > Receiver acknoledges the records received on some cadence, not on every record (e.g. 180 Hz sensor does not overload the network with small packets).
   > Some record throttling needs to happen on the side of the sender.
   > Once the receiver acknowledges that a set number/set time (I prefer number) of records have been successfully received, you delete those records.
   > Otherwise, that starts becoming the backlog.

## Round 9

24. **How files reach RemoteSync (from 23).** Does a program write each file to disk and ask RemoteSync to send it, so that it is read from disk again?

   > I would rather have the file in memory and only when a buffer (e.g. for images, 1 or 2 images - this is probably memory pre-allocated, however many fits in memory stays, once memory fills things start spilling into files)

25. **Default (from 24).** Memory first by default, with a durable setting per stream that writes every item to disk, or the reverse?

   > Memory-first by default, durable only when memory spills, or it's time to turn off and the files are not sent.
   > Durability should be opt-out, not opt-in
   > That risk is acceptable.
