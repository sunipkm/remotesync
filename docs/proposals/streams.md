# Streams

This document is a proposal, not yet implemented.
It is intended for developers working on RemoteSync.
It extends the capabilities of managed devices ([CAPABILITIES.md](../CAPABILITIES.md)).

A stream carries data from one device into files on another device.
A stream carries either records or whole files.
Records are small messages, such as a GPS fix every second or a temperature reading; the receiver collects them into files in the layout produced by the `datastor` crate.
Whole files, such as a camera's images, arrive as they are.
One device may open several streams, for example one for its camera and one for its GPS.

The receiver is intended to be NASd, whose archive takes finished files from an inbox and writes them to sequential storage.
For that reason, a file reaches the repository only when it is complete.

## Who Decides What

- The sender decides the inside of a stream: its name, its content, the record format, the boundaries, and the file names.
  Only the sender knows its data's cadence and meaning, and its files keep the same layout whichever device receives them.
- The receiver decides the outside: which streams it accepts, from which senders, within which limits, and where each stream's files go.
  The receiver never reads or reorganizes a stream's contents; it may refuse a stream, but it does not change the stream's boundaries.
- Neither side chooses which time groups the data; a fixed rule does ([Time](#time)).

## Opening a Stream

The sender opens a stream with:

- a name (its service); a device cannot open two streams with the same name;
- its content: records or whole files;
- a boundary, which groups the stream's data by time ([Time](#time)).

A stream of records also states:

- a format: binary (`FRME` frames), JSONL, or raw;
- its boundary: every UTC hour or day, every N records, every N bytes, or one file per record;
- whether finished days are packed into a tar.gz archive.

A stream of whole files states its boundary as a folder for every UTC day, a folder for every UTC hour, or none.
A camera's images, for example, start a new folder each day.

## Acceptance

- The receiver alone decides whether to accept a stream, through a new capability, `stream-in`, optionally limited to some senders, with limits on size and rate.
- Any device may attempt to open a stream.

## Time

Boundaries depend on each record's or file's time, and a sender's clock is not always correct.
An instrument may start without a network, and set its clock from GPS later, or never.
The approach follows comic-dashboard's `TimeSource`.

- The sender states, with every record and every file, its time and the source of its clock:
  - `network`: the clock is synchronized by NTP (on Linux, `timedatectl show -p NTPSynchronized` reports `yes`);
  - `gps`: the clock was set from a GPS fix; the program that set it reports this to RemoteSync, since the system cannot tell;
  - `unknown`: neither.
- A record's time is when the program sent it, or a time the program supplies.
  A file's time is its modification time, or a time the program supplies.
- The receiver groups by the sender's time when the source is `network` or `gps`, and by the time of arrival when it is `unknown`.
- The receiver's own clock must be synchronized; the receiver warns when it is not.
- Data held by the sender during a connection loss keeps its stated time and source, so with a known clock it is grouped by when it was produced, not by when it arrived.
  With an `unknown` clock, such data is grouped by its arrival.

## Storage

- The receiver has a repository (a folder) and a staging folder.
  The staging folder is `.staging` inside the repository unless set otherwise.
- Files are written in the staging folder while they are open.
  When a file closes, the receiver moves it into the repository.
- The move is atomic: a file appears in the repository either complete or not at all.
  When the staging folder is on another file system, the receiver copies the file under a temporary name in the repository, writes it to disk, and then renames it.
- Each stream's files go under `<repository>/<device name>@<device ID>/<name>/`, unless the receiver maps the stream elsewhere.
- The receiver may map a sender's streams, or one stream, to another folder inside the repository.
  NASd, for example, may map a device's streams to its archive dataset's inbox.
  The stream's own layout continues below that folder unchanged.

### Records

- A stream of records uses the `datastor` layout (`YYYYMMDD/YYYYMMDDHHMM.ext`, header frame first), so existing tools read the files.
- A file closes when a record from a later period arrives, or a set time after its period has ended by the receiver's clock.
- A record for a period whose file has already closed, for example one held by the sender during a connection loss, starts a new file for that period, named by the record's time.
  A moved file is never reopened.
- When finished days are packed, a day's files stay in the staging folder until the day ends, and its archive is moved instead.

### Whole Files

- A whole file keeps its path relative to the sender's folder and its modification time.
  The boundary adds a folder in front of that path: `YYYYMMDD/` for each UTC day, or `YYYYMMDD/YYYYMMDDHH0000/` for each UTC hour.
  Every folder name is a complete UTC date or date and time.
- A file closes once all of it has arrived and its BLAKE3 hash matches the one the sender stated.

RemoteSync's responsibility ends when a file is in the repository.
Further handling, such as NASd's mover taking files from its inbox, belongs to the receiver.

## Delivery

### Records

- Records are sent as they are produced, and the receiver collects them into files.
- Every record has a sequence number, a time, and the source of the sender's clock.
- **Outbox:** the sender keeps every record in the stream's outbox ([Outbox](#outbox)) until the receiver acknowledges it.
  Records not acknowledged form the stream's backlog.
- **Batching:** the sender combines records into batches, sent when a batch reaches a configured number of records or a configured delay (50 ms by default) has passed since its first record.
  A sensor producing 180 records per second therefore sends a few batches per second, not 180 packets.
  Batches are compressed.
- **Acknowledgement:** the receiver acknowledges records by number: once every configured number of records (for example 1,000), one acknowledgement covering all records received so far.
  - The receiver acknowledges a record only after writing it to disk, so an acknowledged record survives a crash of the receiver.
  - When fewer records than that number arrive within a configured time (one minute by default), the receiver acknowledges those received, so that a slow stream (for example, one temperature reading every ten minutes) does not keep its records on the sender indefinitely.
- After a connection loss, the sender resumes from the first unacknowledged record.
- Order is preserved, and the receiver discards duplicates by sequence number.

### Whole Files

- The sender offers each file with its relative path, size, time, clock source and BLAKE3 hash.
- The receiver answers with one of:
  - "have it": the file was already delivered, identical;
  - "continue from byte N": an earlier attempt stopped partway;
  - "start".
- The receiver acknowledges a file only after it is in the repository.
- The receiver keeps a list of the files each stream has delivered, so that a file sent again after a lost acknowledgement receives "have it" and is stored once.
- Files are offered in the order of their times, then their paths.

## Outbox

Each stream on the sender has an outbox, which holds records and files from their hand-off by the producing program until the receiver acknowledges them.
The outbox keeps data in memory, and writes it to disk only when necessary, which avoids writing every item to the instrument's storage (often an SD card) and reading it back.

- **Hand-off without copying (Linux):** a program writes a file into a memory-backed file (`memfd`) and passes its file descriptor to the RemoteSync daemon over the local socket (`SCM_RIGHTS`).
  The data is not copied between the processes.
  The daemon sends it from memory, and releases it when the receiver acknowledges it.
  Python supports the same through `os.memfd_create` and `socket.send_fds`.
  On other platforms, the data is sent over the local socket, with one copy.
- **Memory budget:** each stream has a memory budget, configured as a number of items or a size (for example, two images, or 300 MB).
  Items within the budget stay in memory until acknowledged.
- **Spilling:** when the budget is exceeded, typically while the connection is lost, the oldest unacknowledged items are written to the stream's backlog folder on disk, keeping memory available for new data.
- **Shutdown:** before the device shuts down, or the daemon stops, the daemon writes every unacknowledged item in memory to the backlog folder.
- An item is therefore written to disk only when memory spills or at shutdown.
  A power failure or a crash of the daemon loses the items in memory that were not yet acknowledged: with a working connection, a few seconds of data; during a connection loss, at most the memory budget.
- **Durability** (spilling and writing at shutdown) is on by default; a stream may turn it off.
  A stream without durability never writes to disk: when its memory budget is exceeded, the oldest unacknowledged items are dropped, and items in memory at shutdown are lost.
  Dropped items are counted and reported to the receiver, as for records dropped from the outbox.
- **Order:** items are delivered oldest first; after a connection loss, the backlog folder is delivered before the items in memory.
- **Backpressure:** the producing program is never blocked.
  When memory is full, items spill to disk; when the disk is full, the stream makes room if that setting is on ([Backlog and Retries](#backlog-and-retries)), and otherwise refuses new items, with the reason.
- After a restart, the daemon delivers the backlog folder, with the state of each file in progress.

## Backlog and Retries

A sender may be disconnected for hours or days, and the receiver may refuse files for a time (for example, when its repository is full).
Data produced meanwhile forms a backlog, which the sender delivers when possible.

### Whole Files

- The backlog consists of the stream's outbox and, for a stream fed from a watched folder, the files in that folder.
  A file stays in either until the receiver acknowledges it.
- By default, the sender never deletes an unacknowledged file, whatever the backlog's size.
  When the backlog exceeds a configured size or age, the sender reports it in its status and log, and as an alert once alerts exist.
- **Making room** is an opt-in setting of each stream: when free space on the file system holding the backlog falls below a configured amount, the sender deletes that stream's oldest unacknowledged files until it is restored.
  - Both policies have costs: without it, a full disk stops the instrument from producing data; with it, the oldest undelivered data is lost.
  - The file being delivered is never deleted.
  - When several streams make room on one file system, each stream has a priority; streams of lower priority are reduced first (for example, camera images before GPS data).
  - The sender records each deleted file (path, size, time and hash), reports the count with the stream's status, and sends the list to the receiver when connected, so the receiver knows which data is missing.
- The sender keeps, on disk, the state of each file in progress: offered, the number of bytes acknowledged, and acknowledged but not yet deleted.
  After a restart, it continues from that state.
- Files are delivered oldest first, in the order of their times, then their paths.
- A file that changes after it is offered is offered again from the start.

### Records

- The outbox holds unacknowledged records up to a configured size, in memory and on disk together; beyond it, the oldest are dropped.
- Dropped records are counted, the count is reported with the stream's status, and the ranges of dropped sequence numbers are sent to the receiver when connected, so the receiver knows which records are missing.

### Retries

- After a connection loss, the sender reconnects with an increasing delay, up to a configured maximum (one minute by default), and resumes: records from the first unacknowledged record, and a file in progress from the last acknowledged byte.
- When the receiver refuses a file or a record with a reason that may pass (repository full, rate limit), the sender retries it after the same delay, without skipping it.
- When the receiver refuses a stream permanently (the stream is not accepted), the sender stops that stream and reports the reason; the backlog is kept.
- An optional rate limit restricts the bandwidth a stream uses while it delivers its backlog.

### Status

Both the sender and the receiver report, for each stream: whether it is connected, the size of the backlog (files and bytes, or records), the age of the oldest unacknowledged item, the last delivery, the number of dropped records, and the last error.

## Senders

- A program sends records and files to a stream through the command line or the library; files are handed off through the outbox, from memory.
  Through the library it may supply each item's time, and report that it set the clock from GPS.
- For programs that write files to disk themselves, the sender watches a folder instead.
  It offers each file once the file is complete, and deletes the file, or moves it to a folder of sent files, only after the receiver acknowledges it.
- A file in the watched folder is complete when it has not changed for a set time, or when it is renamed to its final name, as rsync does.

## Protocol

- A new device-to-device service, `stream/1`: opening (name, content, boundary, and for records the format), records with sequence numbers, file offers and data, and acknowledgements.
  Every record and file offer carries its time and clock source.
- The `stream-in` capability is added to the signed capabilities.

## Commands

- On a receiver:
  - `remotesync stream repository <folder>` sets the repository, and incoming streams are listed;
  - `remotesync stream staging <folder>` sets the staging folder;
  - `remotesync stream map <device> [<name>] <folder>` maps a sender's streams, or one stream, to a folder inside the repository.
- On a sender:
  - `remotesync stream send <device> <name> --format <format> --every <boundary>` sends records read from its standard input;
  - `remotesync stream watch <device> <name> <folder> --every <day|hour>` sends the folder's whole files, with `--sent <folder>` to keep them after delivery instead of deleting them;
  - `--clock gps` on either command reports that the clock was set from GPS.

## Implementation

1. The `stream/1` service, the `stream-in` capability, and the receiver's mapping of streams to folders.
2. The clock source, and grouping by the sender's time or the time of arrival.
3. The staging folder and the atomic move into the repository.
4. The outbox: hand-off from memory, the memory budget, spilling and shutdown.
5. Records: batching, acknowledgement by number, and the writer for the `datastor` layout.
6. Whole files: offers, resumption, the list of delivered files, the boundary folders, and the folder watcher.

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

### Round 5

20. **Whole files and records (from the NASd ingest plan).** Instruments produce whole files, which a different protocol would deliver; streams carry records only?
No - instruments can produce whole files, as well as messages. e.g. an instrument can have a camera to take pictures, which are transmitted as whole files. It can also have a GPS, that reports once a second, temperature sensors, that report with some cadence. Those records would have to be aggregated to a temporary file somewhere and then moved to the sequential storage.

### Round 6

21. **Boundaries for whole files (from 20).** Whole files arrive individually, each keeping its path; no grouping?
Boundaries should apply to files too. Files are individual, but depending on their stamp (whether NTP/local GPS timestamp is available or not - this is something that remotesync has to learn how to do from comic-dashboard, rely on time on the file or time of arrival in nasd), we can group files - e.g. for camera images probably do a daily rollover to a new directory.

### Round 7

22. **Who decides on data organization, NASd or the instrument?** Proposed: the instrument decides the inside of a stream (names, format, boundaries, file names); NASd decides the outside (which streams it accepts, and from whom, within which limits, and where each stream's files go), never reading or reorganizing the contents.
Okay, let's agree on the split.

### Round 8

23. **Where records are aggregated into files.** On the sender, sending closed files (one delivery path, but delayed until each file closes), or on the receiver?
How about - records are sent immediately but a small log of records are kept on-device. Receiver acknoledges the records received on some cadence, not on every record (e.g. 180 Hz sensor does not overload the network with small packets). Some record throttling needs to happen on the side of the sender. Once the receiver acknowledges that a set number/set time (I prefer number) of records have been successfully received, you delete those records. Otherwise, that starts becoming the backlog.

### Round 9

24. **How files reach RemoteSync (from 23).** Does a program write each file to disk and ask RemoteSync to send it, so that it is read from disk again?
I would rather have the file in memory and only when a buffer (e.g. for images, 1 or 2 images - this is probably memory pre-allocated, however many fits in memory stays, once memory fills things start spilling into files)

25. **Default (from 24).** Memory first by default, with a durable setting per stream that writes every item to disk, or the reverse?
Memory-first by default, durable only when memory spills, or it's time to turn off and the files are not sent.
Durability should be opt-out, not opt-in
That risk is acceptable.
