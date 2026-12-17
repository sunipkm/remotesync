# Integration with NASd

This document is a proposal, not yet implemented.
It is intended for developers working on RemoteSync and NASd.
It extends the capabilities of managed devices ([CAPABILITIES.md](../CAPABILITIES.md)) and builds on streams ([streams.md](streams.md)).

NASd is a storage server.
It receives instrument data as streams, replicates between a primary and a standby system, and is administered through its web UI.
This proposal defines how RemoteSync runs on a NASd system, what kind of device that system is, and how NASd's links between systems move to RemoteSync.

## RemoteSync Beside NASd

- RemoteSync runs on the NASd system as its own service, `remotesync@remotesync`, under a dedicated unprivileged user.
  NASd itself runs as root and does not link RemoteSync's crates.
- NASd controls the service through the daemon's local control socket, with the same JSON interface the app uses (`core/src/api`): calls, a state snapshot, and events.
  NASd's web UI presents RemoteSync's state and settings through this interface.
- The RemoteSync user writes only to the stream staging folder and the stream repository.
  The repository is the archive's inbox, so NASd's mover takes each file after RemoteSync moves it into the repository.
- NASd's apt repository carries the `remotesync-cli` package, and the `nasd` package depends on it.
- RemoteSync and NASd are released separately.

Linking RemoteSync's crates into NASd remains possible later.
It would avoid one copy of each file (from the inbox into an archive volume), at the cost of running RemoteSync in a root process and coupling the two projects' dependencies and releases.

## The NASd System as a Device

A NASd system's UI registers new devices and sets their permissions.
Today only personal devices, signed in through GitHub, can create enrollment keys and set capabilities.
A personal device, however, holds its account's full authority: someone with root on the NASd system, or with administrator access to NASd's web UI, could approve devices into the account and reach every device it sponsors.

The NASd system is therefore a managed device, signed in with an enrollment key, with a new capability: **Manage**.

### Manage

- **Who grants it:** the sponsor, from a personal device, or a server administrator.
  For a service account, the server operator grants it with the enrollment key (`rsadmin key create <account> --manage`).
- **Manager:** a device with Manage.
- **Fleet:** the devices enrolled with keys that the manager created.
  Fleet devices belong to the sponsor's account and are addressed like any other managed device.
- **What a manager can do, within its fleet:**
  - create and revoke enrollment keys;
  - set capabilities, including Accept entries that name itself or other devices of its fleet;
  - rename and remove devices;
  - add entries for its fleet devices to its own Accept, within the capabilities its sponsor granted it.
- **What it cannot do:**
  - approve personal devices, or create keys outside its fleet;
  - grant entries that name people, such as the sponsor's personal devices or collaborators;
  - change devices outside its fleet, or connect to them over SSH;
  - grant Manage.
- **The sponsor remains in control.**
  The sponsor and server administrators see the fleet, can override any of its capabilities, and can take over any fleet device.
  Withdrawing Manage leaves the fleet in place, under the sponsor's control.
- **Enforcement:** the server accepts key creation, capability changes, renames and removals from a manager only within its fleet.
  The server signs capabilities with its capability signing key (CSK) as before, so fleet devices check them without knowing which device manages them.

A compromised NASd system can then affect its fleet, but not the rest of its sponsor's account.

### Accounts

- **A system owned by one person:** the NASd system is enrolled into that person's account with Manage.
- **A system shared by several administrators:** the NASd system and its instruments belong to a service account, and the server operator grants the system Manage.
  Instruments are then registered from NASd's UI, and no person's account is exposed.

## Streams on NASd

- `stream-in` is a capability of the NASd system, granted by its sponsor; the system may narrow it to individual fleet devices through its own Accept entries.
- The stream repository is the archive's inbox, a scratch directory organized as the archived files are (`<device name>@<device ID>/<name>/…`), with the staging folder inside it.
  NASd's mover moves each file from the inbox into the open archive volume at the same relative path.
- The division of decisions in [streams.md](streams.md#who-decides-what) applies: the instrument decides each stream's layout, and NASd decides acceptance and placement.

## Links Between NASd Systems

NASd's links (`crates/nasd-link`) carry replication between a primary and a standby system, and cloning from another NASd system.
They use identity and transport code copied from FileSync: a link identity per system, pairing by a 6-digit code, pinned mutual TLS, and QUIC or TCP on port 47822.
They move entirely to RemoteSync:

- **Identity and pairing:** each system is a RemoteSync device; the link identity, the pairing code and port 47822 are removed.
- **Permission:** each system's Accept entry names the other system, with a new capability for NASd's link service.
- **Application streams:** a new feature of the RemoteSync daemon.
  A local program registers a service name; the daemon connects each incoming stream for that service, from a permitted device, to the program, and states the calling device's ID.
  The program opens outgoing streams to a device and service through the control socket.
- **Operations:** NASd's link protocol keeps its operations: a request frame, an answer, and for some operations raw bytes, such as a `zfs send` stream.
- **Relay:** replication refuses a connection through the relay, whose bandwidth is far below what replication requires.
- **Throughput, to be measured before this change:** FileSync measured about 1.1 GB/s over TCP and 260 MB/s over QUIC on a LAN, which is why NASd links default to TCP.
  RemoteSync's local connections race QUIC against TCP; replication must reach comparable throughput on a 10 GbE pair.

Cloning from a TrueNAS system is unaffected: TrueNAS pushes with its own replication engine over SSH, which does not use NASd's links.
TrueNAS cloning and configuration import remain supported.

## Capabilities Added

This proposal and [streams.md](streams.md) add three capabilities to the table in [CAPABILITIES.md](../CAPABILITIES.md#capabilities).

| Capability | Field       | Applies to       | Permits                                                                                         |
| ---------- | ----------- | ---------------- | ----------------------------------------------------------------------------------------------- |
| Stream In  | `stream_in` | Callers (Accept) | Opening streams to the device, within limits on size and rate                                   |
| Services   | `services`  | Callers (Accept) | Streams to the listed application services on the device, such as NASd's link service          |
| Manage     | `manage`    | The device       | Enrolling and configuring a fleet of devices ([Manage](#manage))                                |

- Stream In and Services are granted per caller, through Accept entries, like Receive or Listening Ports.
- Manage is a property of the device itself, like SSH Out, and is never granted to callers.
- The *Basic* view of the capabilities page gains matching choices, and roles may gain presets, such as one for a NASd system.
- Devices running a version without these capabilities ignore them; a device does not grant a capability it does not know.

## Implementation

1. The new capability fields in the signed capabilities, and the Manage capability: server checks, key creation and capability changes from a manager, and the fleet in the sponsor's and administrators' views.
2. Packaging: `remotesync-cli` in NASd's apt repository, the service user, and enrollment from NASd's UI.
3. NASd's UI for RemoteSync, through the control socket.
4. Streams ([streams.md](streams.md)), with the archive's inbox as the stream repository.
5. Application streams, the throughput measurement, and NASd's links over RemoteSync.

## Appendix: Design Questions and Answers

The questions and answers that led to this design, unchanged.

1. **Integration.** RemoteSync runs beside NASd as its own service, controlled by NASd (A), or NASd links RemoteSync's crates (B)? Proposed: A.
I like (A). Also - we can replace FileSync's transport code completely with RemoteSync for NAS-to-NAS links. Now that TrueNAS migration is complete and TrueNAS has been taken offline, that usecase is gone.

2. **TrueNAS.** With the migration complete, remove TrueNAS cloning and configuration import from NASd?
Let's not get rid of TrueNAS - if someone else wants to use nasd, they could benefit from it.

3. **Kind of device.**
We also integrate RemoteSync into NASd UI. What kind of device should NASd be? I was thinking that it could be a CLI client. But it also makes sense for NASd to have UI to be able to set permissions, register a new device etc. So I think NASd will have to be a traditional device on admin's account. Do you agree?

4. **A third kind of device (from 3).** A personal device holds the admin's whole account. Instead, a managed device with a Manage capability over its own fleet?
So - should we have a third kind of device?
Yes.

5. **Capabilities (from 4).**
This will probably mean an expansion in capabilities.
