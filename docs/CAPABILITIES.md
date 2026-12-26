# Capabilities of Managed Devices

This document is intended for developers and administrators working with managed devices.
It defines the capabilities of managed devices, who sets them, how the server signs them, and how devices enforce them.
Streams, which the Stream In capability permits, are described in [STREAMS.md](STREAMS.md).

## Overview

A device enrolled with an enrollment key is a **managed device**.
Its **capabilities** define the operations other devices may perform on it.

- The **sponsor** is the account that created the enrollment key.
  The sponsor sets the capabilities.
  An Owner of the server may override them, or take over the device, removing the original sponsor.
- The **server** stores the capabilities and signs them with its capability signing key (CSK).
  Each device verifies the signature of every set of capabilities it uses.
- **Accept** determines which callers receive which capabilities.
  **SSH In** separately determines which collaborators may connect over SSH.

Devices signed in through GitHub (browser, device code or token), with the app or headless, are **user devices**, and capabilities do not apply to them.
Devices signed in with an enrollment key created by the server operator (`rsadmin key create`) have no capabilities either: their role and their local settings apply.

## Capabilities

| Capability      | Field       | Permits                                                                                              |
| --------------- | ----------- | ---------------------------------------------------------------------------------------------------- |
| Receive         | `receive`   | Receiving files from other devices: pushes and accepted offers                                       |
| Send            | `send`      | Sending files to other devices: pushes and offers                                                    |
| Browse          | `browse`    | Listing and reading the device's shared folders                                                      |
| Listening Ports | `tunnel`    | Connections from other devices to the listed ports on the device                                     |
| Incoming Ports  | `listen`    | Opening the listed ports on the device, forwarded back to the caller                                 |
| SSH Out         | `ssh_out`   | SSH from the device to other devices: *None*, *Any*, or a *Selection* of devices                     |
| Stream In       | `stream_in` | Streams from other devices into the device's stream repository ([STREAMS.md](STREAMS.md#acceptance)) |
| Services        | `services`  | Opening the listed application services on the device                                                |
| Topics          | `topics`    | Following the listed [live topics](BUS.md) of the device                                             |
| Commands        | `commands`  | Calling the listed [commands](BUS.md) of the device                                                  |
| Manage          | `manage`    | Enrolling and configuring a fleet of devices ([Managers and Fleets](#managers-and-fleets))           |
| Remote Desktop  | `desktop`   | Viewing the device's screen (*View*), or viewing and controlling it (*Control*)                      |

- **Hello** is the minimum an accepted caller receives: the greeting, the reachability check and the connection and speed tests.
  It is not a capability and cannot be disabled.
  A caller that is not accepted receives nothing.
- Services, Topics and Commands are each *None*, *Any*, or a list of names.
  Topics and commands match by prefix (`gps/` covers `gps/fix`).
  Services match by their whole name.
  RemoteSync provides no application services or message bus that check these capabilities.
- Manage is the device's capability alone: an Accept entry never gives it to a caller.
- Remote Desktop is *None*, *View* or *Control*, and a caller gets the lesser of its entry's and the device's.
  The sponsor's user devices control the screen whatever it says, as they may always SSH in.
  Only a host device has a screen to show.
- Managed devices do not support chat.
- Only the sponsor, or the device's manager, may rename a managed device.
- **Roles** are presets of capabilities: `both` is Receive, Send and Browse; `sender` is Send; `receiver` is Receive.

## Names

- A managed device's name is unique within its account.
  Names are compared as host labels, so `Lab NAS` and `lab-nas` are the same name.
  The server rejects a sign-in or rename that would repeat a name.
- A collaborator's device is always addressed as `name@sponsor`, in every command including `rss` (`rss [user@]lab-nas@bob`).
  In SSH, it is `name.sponsor.rs.internal`.
  An unqualified name refers to a device of the user's account.

## Who Sets Capabilities

- **The sponsor**, from any of their user devices.
  A device signed in with an enrollment key is never a sponsor, regardless of its capabilities.
- **The server's Owners** (accounts the server operator appoints) may change the capabilities of any managed device, overriding the sponsor.
  They may also take a device over: it moves to the administrator's account, the administrator becomes its sponsor, and only capabilities valid on that account are kept.
- **The device's manager**, for a device of its fleet ([Managers and Fleets](#managers-and-fleets)).
- **The device itself** cannot widen its capabilities.
  Its local settings only narrow them.
  A manager may change its Accept entries for devices of its fleet.

**Creating an enrollment key** requires a name, an expiry, and capabilities:

1. The key's capabilities page opens with *Basic* and *Advanced* views and nothing selected.
   A selection under *Basic* sets the corresponding capabilities under *Advanced*.
2. **Import** copies the capabilities of another managed device, to replicate a configuration.
   Entries that name the device being edited are dropped.
   Nothing is saved until *Save* or *Create Key*.
3. The server rejects a key with empty capabilities.
   `remotesync account key create --role` creates a key with the role's preset.

## Managers and Fleets

A **manager** is a managed device with Manage, such as a NASd system that receives the data of its instruments.
The devices signed in with enrollment keys that a manager creates form its **fleet**.

- The sponsor or an Owner of the server gives Manage.
  `rsadmin key create --manage` creates an enrollment key with the manager preset: Manage and Stream In.
- On a manager, `remotesync account key create` creates enrollment keys for its fleet.
  Such a key gives the role's capabilities, and an Accept entry that gives the manager everything they include.
  The fleet's devices belong to the manager's account.
- A manager may set the capabilities of its fleet's devices (`remotesync account caps <device> [json|-]`), within these limits:
  - Accept entries name only devices of the fleet or the manager.
    Accept *Any* and entries for people are not permitted.
  - SSH Out names only devices of the fleet or the manager.
  - Manage and SSH In are not permitted.
- A manager may also change its own Accept entries for devices of its fleet, for example to accept their streams.
  The rest of its capabilities remain as its sponsor set them.
- A manager may rename, and remove, devices of its fleet, and revoke the enrollment keys it created.
- When a manager is removed, or taken over by an Owner of the server, its fleet's devices remain on their account without a manager.
- A device's page shows its manager, and a manager's page lists its fleet.

## Signing and Storage

- The server stores each managed device's capabilities and signs them with the CSK (Ed25519) over the exact JSON text of their body.
  The body names the device, its account (the sponsor) and the time of issue.
- Devices receive the CSK's public key (`ServerInfo::caps_key`) and pin it at first sign-in.
  The server also proves on every connection that it holds the CSK, and devices reject a server that cannot ([PROTOCOL.md](PROTOCOL.md#device-to-server), 1.3).
- The server sends capabilities whenever they change, and with every device list.
- Devices keep capability fields of a later version that they do not know, so that editing capabilities on an older app does not remove them.
  The server rejects fields it does not know ([PROTOCOL.md](PROTOCOL.md#permitted-changes-in-a-minor-version)).
- Each device stores the signed capabilities of the devices it deals with in `state.redb`.
  A modified copy fails verification and is ignored.
- **Operation without the server.**
  The last signed capabilities remain valid for 7 days without confirmation from the server.
  After that, a managed device accepts no caller, SSH included, until the server confirms its capabilities again.
- **Replacing the CSK.**
  `remotesync-server rotate-caps-key` replaces the key.
  The previous key signs the new one.
  The server keeps the chain of these signatures (`ServerInfo::caps_handovers`), so devices accept the new key.
  A key not signed through the chain from the pinned key, such as after the loss of the server's database, is not accepted: the device rejects the server until it signs out and signs in again.
- A user with root access on a device is still able to modify its program.
  The protection for other devices is that each device verifies every caller.

## Accept

- **Any**: all of the sponsor's user devices, with all of the device's capabilities.
  The sponsor's managed devices are not included.
- **Selection**: no caller until entries are added.
  Each entry receives a subset of the device's capabilities:
  - **A person**, including the sponsor: that person's user devices, including devices added later.
    Other people must be collaborators of the sponsor.
  - **One of the sponsor's managed devices**, by name.

  For example: the sponsor receives Receive and Browse; `instrument-1` receives Receive; a collaborator receives Send.
- A collaborator's entry must grant at least one capability.
  A collaborator is never granted Hello alone.
- Managed devices reach a managed device only through entries, and only the sponsor's devices, one by one.
  A collaborator's managed devices never do.
- The server sends each person only the entries that apply to them.
  A managed device that does not accept a person is not listed to that person.
- Removing an entry, or ending the collaboration, closes open connections immediately.

## SSH

SSH is independent of Accept: Accept neither grants nor blocks SSH.

- **The sponsor** may always connect over SSH, from any of its devices.
- **SSH In** lists the collaborators who may also connect.
  A user device has no capabilities: its [collaborator access](GUIDE.md#collaborator-access) is set separately.
  The list is empty by default.
  There is no option for all collaborators.
- If the caller is a managed device, its SSH Out must name this device.
- The port on which the device's SSH server listens is treated as SSH, even if Listening Ports include it.
  A local service is recognized as an SSH server by its greeting (`SSH-`).
  SSH authentication still applies.

## Enforcement

- **The reached device decides.**
  It checks the caller's Accept entry, or SSH In for SSH, before any operation starts, and rejects the request with a short reason.
- **The caller checks first**, so that the UI does not offer operations that would be rejected.
- SSH Out is checked by both devices: the target rejects a caller whose SSH Out does not name it.
- No device relies on another device's claim about its permissions.
  Only signed capabilities are used.
- Transfers and tunnels in progress stop when the capabilities that permitted them are removed.
- A collaborator's push to a managed device always goes to its download folder, and never deletes files.

## Protocol

Capabilities are part of version 1.2 of the device-to-server protocol: `DeviceInfo::caps`, `ServerInfo::caps_key` and `caps_handover` (with `caps_handovers` and the server's proof in 1.3), `create_key.caps`, `set_caps`, `managed` and `take_over`.
Version 1.4 adds Stream In, Services, Topics, Commands and Manage, and managers' fleets (`DeviceInfo::manager`, `KeyInfo::manager`).
See [PROTOCOL.md](PROTOCOL.md#device-to-server).

## User Interface

- Headless devices are shown with a terminal icon, and have no keyboard and mouse arrangement.
- A device's page opens its capabilities on a separate page.
  The sponsor may edit them there, including Accept and SSH In.
- The server's Owners see every managed device on the server under *Settings → Managed Devices*, as `name@sponsor`.
  Each opens its complete capabilities for editing, with **Take Over**.
