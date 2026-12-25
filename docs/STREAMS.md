# Streams

This document is intended for developers of instrument software and for administrators of devices that send or receive streams.
It defines streams, how they are accepted, stored and delivered, and the commands and libraries that use them.
It builds on the capabilities of managed devices ([CAPABILITIES.md](CAPABILITIES.md)).
The questions and answers that led to this design are recorded in the development repository, in `docs/proposals/remotesync/streams-questions.md`.

A stream carries data from one device into files on another device.
A stream carries either records or whole files.
Records are messages, such as a GPS fix every second or a temperature reading; the receiver collects them into files in the layout of the `datastor` crate.
Whole files, such as a camera's images, arrive unchanged.
One device may open several streams, for example one for its camera and one for its GPS.

The intended receiver is NASd, whose archive takes finished files from an inbox and writes them to sequential storage.
For that reason, a file appears in the repository only when it is complete.

## Who Decides What

- The sender decides the inside of a stream: its name, its content, the record format, the boundaries, and the file names.
  Only the sender knows the cadence and meaning of its data, and its files keep the same layout whichever device receives them.
- The receiver decides the outside: which streams it accepts, from which senders, and where the streams' files are stored.
  The receiver never reads or reorganizes a stream's contents; it may reject a stream, but it does not change the stream's boundaries.
- Neither peer chooses the time that groups the data; a fixed rule does ([Time](#time)).

## Opening a Stream

The sender opens a stream with:

- A name, of letters, digits, `.`, `_` and `-`.
  A device has one stream of each name to a given receiver at a time.
- Its content: records or whole files.

A stream of records also states:

- Its format: binary (`FRME` frames, `.bin`), JSONL (`.json`), or raw (`.raw`).
- Its boundary, where the receiver ends a file: every UTC hour or day, every N records, once a file reaches N bytes, or one file per record.
- Whether finished days are packed into `YYYYMMDD.tar.gz`.
- Optionally, a header that describes the data, written at the start of each binary or JSONL file.

A stream of whole files states its boundary as a folder for every UTC day, a folder for every UTC hour, or none.
A camera's images, for example, start a new folder each day.

## Acceptance

The receiver alone decides whether to accept a stream; any device may attempt to open one.
The receiver accepts a stream when all of the following hold:

- The receiver has a repository (`remotesync stream repository <folder>`), or hands streams over to a program ([Handing Streams Over](#handing-streams-over)).
- If the receiver is a managed device, its Accept entry for the sender grants **Stream In** ([CAPABILITIES.md](CAPABILITIES.md#capabilities)).
- If the receiver is a user device, the sender is a device of the same account.
  Collaborators' devices are rejected.
- The sender has no other connection open for a stream of the same name.

A rejection reaches the sender with its reason, and the sender tries again later ([Retries](#retries)).

## Time

Boundaries depend on the time of each record or file, and a sender's clock is not always correct.
An instrument may start without a network, and set its clock from GPS later, or never.
The approach follows comic-dashboard's `TimeSource`.

- The sender states, with every record and every file, its time and the source of its clock:
  - `network`: the clock is synchronized by NTP (on Linux, `timedatectl show -p NTPSynchronized` reports `yes`; on other systems, the clock is assumed to be synchronized);
  - `gps`: the clock was set from a GPS fix; the program that set it reports this to RemoteSync, since the system cannot detect it;
  - `unknown`: neither.
- A record's time is when the daemon received it, or a time the program supplies.
  A file's time is its modification time, or a time the program supplies.
- The receiver groups by the sender's time when the source is `network` or `gps`, and by the time of arrival when it is `unknown`.
  The receiver's clock must therefore be synchronized.
- Data held by the sender during a connection loss keeps its stated time and source.
  With a known clock, such data is grouped by when it was produced, not by when it arrived; with an `unknown` clock, it is grouped by its arrival.

## Storage

- The receiver has a repository (a folder) and a staging folder.
  The staging folder is `.staging` inside the repository unless set otherwise (`remotesync stream staging <folder>`).
- Files are written in the staging folder while they are open.
  When a file is complete, the receiver moves it into the repository.
- The staging folder is organized as the repository.
  A file of records that will be `<stream folder>/X` is written at the same relative path in the staging folder while it is open, so a program reading the data finds the records still arriving by the same path.
  Each batch of records is written to the open file as it arrives; it is synchronized to disk before it is acknowledged.
- The move is atomic: a file appears in the repository either complete or not at all.
  When the staging folder is on another file system, the receiver copies the file under a temporary name in the repository, writes it to disk, and then renames it.
- An existing file is never overwritten: a file whose name is taken receives a suffix (`image~1.fits`).
- Each stream's files are stored under `<repository>/<device name>@<short device ID>/<stream name>/`.

RemoteSync's responsibility ends when a file is in the repository.
Further handling, such as NASd's mover taking files from its inbox, belongs to the receiver.

### Records

- A stream of records uses the `datastor` layout, so the tools that read `datastor` files read these:
  - Binary: frames of `FRME`, the frame's size (u32, little-endian), the data's size (u32, little-endian), the data, and 1 to 4 bytes of `0xFF` padding to a 4-byte boundary; the first frame holds the header;
  - JSONL: the line `{"header": …}`, then one record per line; each record must be one JSON value;
  - Raw: the records' bytes, one after another.
- Files are named by their period: `YYYYMMDD/YYYYMMDDHH0000.ext` for hourly files and `YYYYMMDD/YYYYMMDD000000.ext` for daily files.
  Files ended by a count, a size, or one per record are named by their first record's time: `YYYYMMDD/YYYYMMDDHHMMSS.nnnnnnnnn.ext`.
- A file ends at its boundary, when a record of a later period arrives, or one minute after its period has ended by the receiver's clock.
- A record for a period whose file has already moved, for example one held by the sender during a connection loss, starts another file for that period, beside the first (`~1`).
  A moved file is never reopened.
- With packing, a day's files stay in the staging folder until the day ends, and its archive is moved instead.

### Whole Files

- A whole file keeps its path relative to the sender's folder, and its modification time.
  The boundary adds a folder in front of that path: `YYYYMMDD/` for each UTC day, or `YYYYMMDD/YYYYMMDDHH0000/` for each UTC hour.
  Every folder name is a complete UTC date, or date and time.
- A file is complete once all of it has arrived and its BLAKE3 hash matches the hash the sender stated.

## Handing Streams Over

A receiver may hand its incoming streams over to a program on the same device, the consumer, instead of writing them into the repository.
The consumer places the data itself; NASd, for example, writes whole files directly into its archive's volumes.

- `remotesync stream handover on` enables handover.
  The consumer then connects to the stream socket with `consume` ([Stream Socket Protocol](#stream-socket-protocol)); one consumer is connected at a time.
  While none is connected, incoming streams are rejected with a reason, and senders try again later.
- The consumer decides whether to take each stream.
  The acceptance rules ([Acceptance](#acceptance)) apply first.
- **Whole files:** RemoteSync forwards each offer, with the file's path relative to the consumer's root (`<device name>@<short ID>/<stream>/<time folder>/<path>`).
  The consumer answers that it has the file, that it rejects the file, or with an open file, passed as a file descriptor, and the byte from which to write.
  RemoteSync writes the data from the network directly into that file, checks its BLAKE3 hash, writes it to disk, and reports it written.
  RemoteSync acknowledges the file to the sender only after the consumer reports it placed.
  For a file of at most 256 MiB, the consumer may instead ask for the file in memory (Linux).
  RemoteSync then receives the file into a sealed memory file, checks its hash, and passes its file descriptor to the consumer.
  Any number of programs read that memory without copying it, and none is able to change it.
  A transfer in memory that is interrupted starts again.
- **Records:** RemoteSync hands each batch to the consumer as it arrives, with the records' numbers and times (the sender's when its clock is known, else the time of arrival).
  The consumer reports the number of the last record on disk, and RemoteSync acknowledges up to it to the sender.
  When the stream opens, the consumer states the last record it has, and the sender resumes after it.
- Records the sender dropped, and files it deleted to make room, are reported to the consumer.
- RemoteSync writes into the consumer's storage only through the files the consumer passes it, so the RemoteSync user requires no other access to that storage.
- The consumer may use the `datastor` writer of the `remotesync-stream` library (feature `writer`) to write records in the layout the stream states.
- Handing streams over requires Linux or macOS.

## Delivery

### Records

- The sender numbers every record, and sends it with its time and the source of the sender's clock.
- **Outbox:** the sender keeps every record in the stream's outbox ([Outbox](#outbox)) until the receiver acknowledges it.
- **Batching:** the sender combines records into compressed batches.
  A batch ends at 1,000 records, at 1 MiB of record data, or after 50 ms, whichever comes first; a larger record travels alone.
  A sensor producing 180 records per second therefore sends a few batches per second, not 180 packets.
- **Acknowledgement:** the receiver acknowledges records by number, after writing them to disk, so that an acknowledged record survives a crash of the receiver.
  One acknowledgement covers every record received so far.
  The receiver acknowledges at 1,000 records, at 16 MiB of record data, or one minute after the first unacknowledged record, whichever comes first.
  A slow stream, such as one temperature reading every ten minutes, therefore does not keep its records on the sender indefinitely.
- **Window:** the sender stops sending while 100,000 records, or 64 MiB of record data, are unacknowledged.
- Records are written in order.
  The receiver keeps the number of the last record it wrote, discards repeated records, and tells a reconnecting sender where to resume.
- A record is at most 64 MiB; the receiver rejects a batch of more than 65 MiB, compressed or not.

### Whole Files

- The sender offers each file with its relative path, size, time, clock source and BLAKE3 hash.
- The receiver answers with one of:
  - "have it": the file was already delivered, identical;
  - "send from byte N": a previous attempt stopped partway (N is 0 for a new file);
  - A failure, which is either temporary (the sender retries later) or permanent (for example, an invalid path).
- The receiver acknowledges a file only after it is in the repository.
  The sender then deletes the file, or moves it to a folder of sent files.
- The receiver keeps the list of files each stream has delivered, so that a file sent again after a lost acknowledgement receives "have it" and is stored once.
- A partially received file stays in the staging folder under its hash, from which a later attempt resumes.
- Files are offered in the order of their times, then their paths, up to 1,000 per connection.
- A file whose size or modification time changes after the sender lists it is offered again later.

## Outbox

Each stream that a program feeds on the sender has an outbox, which holds records and files from their hand-off by the program until the receiver acknowledges them.
The outbox keeps data in memory, and writes it to disk only when necessary, which avoids writing every item to the instrument's storage (often an SD card) and reading it back.

- **Hand-off without copying (Linux):** a program writes a file into a memory-backed file (`memfd`) and passes its file descriptor to the RemoteSync daemon over the stream socket (`SCM_RIGHTS`).
  The data is not copied between the processes.
  The library seals the file, after which no program is able to change it.
  The daemon maps a sealed file, and its hash, its encryption and a spill to disk read the memory that the program wrote.
  It releases the memory when the receiver acknowledges the file.
  A program that passes its own memory file seals it with `shared::seal`; a file that is not sealed is read through a buffer.
  On other systems, the file's data is sent over the stream socket.
- **Memory budget:** each stream has a memory budget, which the program requests as a number of items, a size, or both, whichever is reached first (64 MiB by default).
  The device's owner limits the size a stream may hold (`remotesync stream memory <MiB>`, 512 MiB by default), and the program is told the budget granted.
- **Spilling:** when the budget is exceeded, typically while the connection is lost, the oldest unacknowledged items are written to disk until half the budget is free: records into numbered segments, and files into the stream's backlog folder.
- **Shutdown:** when the daemon stops (`SIGTERM`, or Ctrl+C), it writes every unacknowledged item in memory to disk.
  At the next start, it delivers what is on disk.
- An item is therefore written to disk only when memory spills or at shutdown.
  A power failure or a crash of the daemon loses the items in memory that were not yet acknowledged: with a working connection, a few seconds of data; during a connection loss, at most the memory budget.
- **Durability** (spilling and writing at shutdown) is enabled by default; a program may disable it for a stream.
  A stream without durability never writes to disk: when its memory budget is exceeded, the oldest unacknowledged items are dropped.
  Dropped records are reported to the receiver; dropped files are logged on the sender.
- Records on disk are limited to 1 GiB for each stream; beyond it, the oldest are dropped and reported.
- Record numbers increase across restarts, and are never reused.
- Items are delivered oldest first: after a connection loss, what is on disk is delivered before the items in memory.
- The program is never blocked: when memory is full, items spill to disk.
  When an item cannot be written to disk, the daemon rejects it with the reason, unless the stream makes room ([Making Room](#making-room)).

## Backlog and Retries

A sender may be disconnected for hours or days, and the receiver may reject files for a time (for example, when its repository is full).
Data produced meanwhile forms a backlog, which the sender delivers when possible.

- For a stream of whole files, the backlog is the stream's outbox or watched folder.
  For a stream of records, it is the outbox.
- By default, the sender never deletes undelivered data.
  A stream may make room instead ([Making Room](#making-room)).

### Making Room

Making room is an option the device's owner sets for each stream, disabled by default: `remotesync stream room <name> <MiB> [--priority N]`.
When free space on the file system holding the stream's backlog falls below the given amount, the sender deletes the stream's oldest undelivered data until free space is restored.

- Both policies have costs: without making room, a full disk prevents the instrument from storing new data; with it, the oldest undelivered data is lost.
  Making room is recommended for streams whose recent data matters more than their old data.
- For a stream of whole files, the oldest files are deleted; the file being sent is never deleted.
- For a stream of records, the oldest records on disk not yet sent are deleted, and reported to the receiver as dropped.
- When several streams on one file system need room, streams of lower priority are reduced first (for example, camera images before GPS data).
- The sender records each deleted file (path, size, time and hash), and sends the list to the receiver at its next connection.
  The receiver keeps the list, so that it knows which data is missing.

### Retries

- A program's stream stays open while the program is connected to the daemon, however long between records.
  Once the program has disconnected, the stream closes 30 seconds after the receiver has acknowledged everything, and opens again when the outbox holds data.
- After a failure, the sender tries again after a delay that doubles each time, up to one minute, and resumes: records from the first unacknowledged record, and a file in progress from the last byte received.
- A temporary failure (for example, a full repository) and a rejected stream are both retried, without skipping data.
  The reason is shown in the stream's status.
- A file rejected permanently is skipped: a file on disk (in a watched folder, or an outbox's backlog folder) until it changes, and a file in memory permanently.
- `remotesync stream rate <name> <KiB/s>` limits the bandwidth a stream uses.

### Status

`remotesync stream status` shows each stream:

- On the sender: whether it is sending, its backlog (items and bytes), the age of its oldest item, the last delivery, the records dropped and the files deleted to make room, its options, and the last error.
- On the receiver: whether it is receiving, the files delivered or the last record's number, the last delivery, the records dropped and the files deleted that the sender reported, and the last error.

NASd shows the status of incoming streams in its UI, which reads it from RemoteSync.

## Senders

- **Programs** hand records and files to the RemoteSync daemon through the stream socket, with the `remotesync-stream` library (Rust), its Python counterpart, or `remotesync stream send`.
  Through the library, a program may supply each item's time, and report that it set the clock from GPS.
  The stream socket is available on Linux and macOS.
- **Watched folders** serve programs that write files to disk themselves: `remotesync stream watch <device> <name> <folder>`.
  The sender offers each file once it has not changed for a set time (5 seconds by default), and deletes it, or moves it to a folder of sent files, only after the receiver acknowledges it.
  Hidden files (a leading `.`, as in rsync's temporary files) are not offered, so a file written under a hidden name and renamed when complete is offered once.
- A watched folder and a program stream cannot share a name.
  Several programs may feed one program stream, if they open it with the same content and receiver.

## Libraries

The `remotesync-stream` crate is the library for programs.
It depends only on `serde`, `serde_json` and `dirs` (and `rustix` on Unix).
Its `writer` feature, the writer of files of records for programs that receive streams, adds `anyhow`, `chrono`, `flate2`, `log` and `tar`.

```rust
use remotesync_stream::{Stream, proto::{Boundary, Format, Open}};

let mut gps = Stream::open(&Open::records("lab-nas", "gps", Format::Jsonl, Boundary::Hour))?;
gps.record(br#"{"lat":42.6,"lon":-71.3}"#)?;
gps.flush()?;
```

- `Stream::open` connects to the daemon's stream socket, `stream.sock` in RemoteSync's home folder (`REMOTESYNC_STREAM_SOCKET` sets another path), and opens the stream.
- `record` and `record_at` hand over a record; `file` and `file_fd` hand over a whole file; `flush` returns once the daemon holds everything handed over.
- `memory` returns the memory budget the daemon granted.
- `Consumer` takes over incoming streams ([Handing Streams Over](#handing-streams-over)): `receive` returns each message from the daemon, and `Answers` sends the answers, from any thread; `write_to` passes the file to write an offered file into.

`stream/python/remotesync_stream.py` provides the same in Python 3.9 or later, using only the standard library.

```python
from remotesync_stream import Stream

with Stream.files("lab-nas", "camera", every="day") as cam:
    cam.file("night/0001.fits", image_bytes)
```

### Stream Socket Protocol

The library and the daemon communicate over the stream socket, a Unix-domain socket in RemoteSync's home folder, which only the RemoteSync user may access.

- Each message is JSON, preceded by its length (u32, big-endian).
  A record's bytes, or a file's bytes sent without a file descriptor, follow its message.
  A file descriptor travels with its message (`SCM_RIGHTS`).
- The program sends `open`, and receives `opened` (with the daemon's protocol version and the memory budget granted) or `refused` (with the reason).
  Then it sends any number of `record` and `file` messages, and `flush`, which the daemon answers with `flushed`.
  The daemon answers `error` and closes the connection when a message is invalid.
- `open` carries the program's protocol version (`PROTOCOL` in `stream/src/proto.rs`).
  The daemon rejects a different version, and the rejection states which peer to update.
  An addition that older programs can ignore (a new field with a default) keeps the version; any other change increases it.
- A file sent without a file descriptor is at most 64 MiB.
- A consumer sends `consume` instead of `open`, and receives `consuming`.
  The daemon then sends it `Incoming` messages for each stream (`opened`, `offer`, `written`, `memory` with a file descriptor, `discard`, `records`, `dropped`, `lost`, `closed`), each naming the stream by a number, `sid`.
  The consumer answers with `Taken` messages (`accept`, `refuse`, `have`, `write_to` with a file descriptor, `memory`, `fail`, `placed`, `through`).
  `consuming` states whether the daemon passes files in memory.

- A program that serves a port of this device sends `caller` with the other end of a connection that it accepted.
  The daemon answers `caller` with the device behind the connection, and the GitHub login of its person, if the connection came through RemoteSync ([Port Forwarding](GUIDE.md#ssh-and-tunnels)).
  Without them, the connection is from a program on this device.
  The library function is `remotesync_stream::caller`.

The types are in `stream/src/proto.rs`.

## Protocol

Streams use the device-to-device service `remotesync.stream/1` ([PROTOCOL.md](PROTOCOL.md#services)), defined in `core/src/stream/wire.rs`.

- Control messages are JSON, each preceded by its length (u32, big-endian).
- The sender opens with `open` (the stream's name and content); the receiver answers `opened` (for records, the number of the last record it has) or `refused`.
- Whole files: per file, the sender's `offer`; the receiver's `have`, `from` (the sender then writes the rest of the file), or `fail`.
  After the data, the receiver's `ack` or `fail`.
  `lost` lists files the sender deleted to make room.
- Records: `batch` messages, each followed by its compressed records (Deflate, [RFC 1951](https://www.rfc-editor.org/rfc/rfc1951)), and `dropped` for records the sender lost.
  The receiver answers `acked` as it writes records to disk.
- The sender ends a connection with `done`.

## Commands

| Command                                                       | Effect                                                                             |
| ------------------------------------------------------------- | ---------------------------------------------------------------------------------- |
| `remotesync stream status`                                    | Outgoing and incoming streams, and their state                                     |
| `remotesync stream repository <folder>`, `--off`              | Accepts streams into the folder, or rejects them                                   |
| `remotesync stream staging <folder>`                          | Writes open files in this folder (default: `.staging` in the repository)           |
| `remotesync stream watch <device> <name> <folder>`            | Sends the folder's complete files as the stream `name`                             |
| `remotesync stream upload <device> <name> <folder>`           | Sends the folder's files once, and keeps them                                      |
| `remotesync stream unwatch <name>`                            | Stops sending the watched folder; its files remain                                 |
| `remotesync stream send <device> <name>`                      | Sends each line of standard input as a record                                      |
| `remotesync stream room <name> <MiB> [--priority N]`, `--off` | Makes room for the stream below that much free space ([Making Room](#making-room)) |
| `remotesync stream rate <name> <KiB/s>`, `--off`              | Limits the stream's bandwidth                                                      |
| `remotesync stream handover on`, `off`                        | Hands incoming streams over to a program, or writes them into the repository       |
| `remotesync stream memory <MiB>`                              | Limits the memory each program stream may hold                                     |

- `watch` takes `--every day|hour|none` (the folders the receiver groups files in), `--sent <folder>` (keeps sent files there instead of deleting them), `--settle <seconds>`, and `--gps-clock`.
- `upload` returns once the device has every file.
  It continues after a lost connection, and ends with the reason when the device rejects the stream or a file.
- `send` takes `--format jsonl|raw|binary`, `--every hour|day|records:N|bytes:N|each`, `--pack`, and `--gps-clock`.
- Every command except `send` runs in the user's running RemoteSync when there is one; `send` requires the daemon, through the stream socket.
