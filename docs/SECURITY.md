# Security Model

This document is intended for users and administrators assessing the security of RemoteSync.

## Architecture

RemoteSync is a peer-to-peer messaging system with a central directory.
It is intentionally not a virtual network.
Devices are not assigned network addresses that accept arbitrary traffic.
A device responds only to requests for which it has a handler (file transfer, chat, folder listing), and each handler authorizes the caller and the operation.
A defect in one handler therefore exposes only that handler's function.
A virtual private network, by contrast, makes every port of a host reachable, so a single misconfigured rule can expose all services on that host.

Two components are exceptions:

- **Tunnels and SSH** connect to a port on the device's loopback interface, where the service behind the port enforces security.
  Both are disabled by default and enabled per port.
  SSH authentication is performed by sshd, and open tunnels are closed when the rules change.
- **The coordination server** acts as the directory.
  It determines which devices belong to which account and signs the capabilities of managed devices.
  It never handles unencrypted data.

## Encryption and Identity

- Each device has an Ed25519 key and a self-signed certificate derived from it.
  The device ID is the certificate's BLAKE3 hash.
  The same key is also the device's iroh endpoint ID.
- All connections, on every path (local, direct, relay), use TLS 1.3 with mutual authentication.
  The relay forwards ciphertext only.
- Each connection must present the exact certificate the account lists for that device (certificate pinning), including on the local network.

## Access Control

| Caller                 | Permitted operations                                                                      |
| ---------------------- | ----------------------------------------------------------------------------------------- |
| Your devices           | Browse, search and read shared folders; write to writable folders; mirror                 |
| Collaborators' devices | Chat; offer files, which are accepted individually into a folder you choose. No deletion. |
| Managed devices        | As permitted by their signed capabilities ([CAPABILITIES.md](CAPABILITIES.md))            |
| Other devices          | None                                                                                      |

- A collaborator's user devices may also open tunnels to a device that gives the collaborator access: to its SSH server, to the ports listed, or both ([Collaborator Access](GUIDE.md#collaborator-access)).
  The device stores and enforces the list, which any user device of the account may change, and no managed device.
  SSH authentication still applies.
  Other services receive the connection from localhost, without authentication by RemoteSync.
- A collaborator receives from the server only what reaching you requires: each of your user devices' key, certificate, address and presence.
  Names, systems and times last seen go only to collaborators the device lets in, and a managed device is listed only to collaborators its capabilities name.
- The members of an organization receive from the server the login and name of each of its accounts that have signed in, page by page, on request.
  They receive no device, and not the other organizations of an account.
  The organization's Admins may limit this directory to Admins.
- Members of an organization may become collaborators without an invitation, by writing to each other, unless the organization's Admins require invitations.
  Such a collaboration has a collaborator's access: messages, and file offers accepted one by one.
  It ends when the two no longer share an organization.
- On a server with organizations, accounts become collaborators only within an organization they share, or with the server's Owners.
- An invitation by login is answered alike whether or not the person has signed in to the server, so it doesn't reveal who uses the server.
- An organization's invitation token, when the server's administrator provides one, can invite anyone to that organization on GitHub.
  It is kept in the server's database, used only to invite members, and checked to belong to an owner of the organization.
  Members ask for invitations; in a vetted organization, an Admin or Inviter approves each before GitHub receives it.
- Each device authorizes a caller from its local records, never from claims made by the caller.
- Remote paths are validated: `..`, absolute paths, drive prefixes and traversal through symbolic links are rejected.
- Input sharing is limited to devices of the same account on the local network, on devices with *Allow control from the account's devices* enabled.
- On macOS, a command that asks the running app to read or write a file must demonstrate read access to that file, so the app's access to protected folders is not extended to other programs.
- Remote desktop is enabled by default, for the devices of the account only (*Settings → Remote Desktop*).
  The screen locks when remote control ends, so that a session does not leave an unlocked computer behind.
  The node does this itself: a session interrupted because RemoteSync stopped on the controlled computer does not lock it.

## Trust in the Server

The coordination server and relay are self-hosted.
No third-party services are used.
The server and the user's GitHub account determine which devices belong to the user.

An operator in control of the server is able to:

- Deny or delay service.
- Observe which devices communicate, when, and from which addresses.
- Add a device to any account.
  Such a device may change the collaborators' access to the account's user devices.
- Change the capabilities of managed devices, which the server signs.

The server cannot read files, messages or keys.

Mitigations:

- Every new device is announced on the account's other devices, with an option to remove it.
- Devices signed in with a GitHub device code or token require approval on an existing device.
- Restricting sign-in to the server's GitHub organizations, and enabling two-factor authentication on GitHub, limit who can sign in.
- Removing a device revokes its session and relay access immediately.
  Organization membership is rechecked every few hours.
- Devices pin the server's capability signing key at first sign-in, and the server proves on every connection that it holds that key.
  A device rejects a server that cannot, so control of the server's domain, or a valid certificate for it, is not sufficient to impersonate the server.
- Managed devices accept only capabilities signed by the pinned key.
  A replacement key must be signed by the previous key.

The relay admits only signed-in devices, and authorizes devices individually rather than pairs.
Devices of unrelated accounts can therefore exchange packets through it, but each rejects the other during the TLS handshake.

Further detail is in [DESIGN.md](DESIGN.md#trust-model).
