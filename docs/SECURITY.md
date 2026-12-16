# Security model

## What RemoteSync is

RemoteSync is peer-to-peer messaging with a central directory, not a network. Devices have no
address that arbitrary traffic can reach. A device acts only on requests it has a handler for
(a file, a chat message, a folder listing), and each handler checks who is asking and what
they may do. A flaw in one handler exposes only what that handler does. A VPN such as
WireGuard or Tailscale reaches every port, so a single wrong rule exposes all of them.

Two parts are exceptions:

- **Tunnels and SSH** connect to a port on a device's localhost, where the program behind the
  port is in charge. They are off by default and allowed port by port. SSH relies on sshd's
  own authentication, and open tunnels close as soon as the rules change.
- **The server is the directory.** It decides which devices belong to which account and signs
  what managed devices allow. Data never passes through it unencrypted.

## Encryption and identity

- Every device has an Ed25519 key and a self-signed certificate made from it. The device ID is
  the certificate's BLAKE3 hash; the same key is the device's iroh endpoint ID.
- Every connection, on every path (local, direct, relay), is TLS 1.3 with mutual
  authentication. The relay carries only ciphertext.
- Every connection must present exactly the certificate the account lists for that device
  (pinning), on the local network too.

## Access

| Caller | May |
|---|---|
| Your devices | Browse, search and pull from your shared folders; push into writable ones; mirror |
| Collaborators' devices | Chat, and offer files that you accept, to a folder you choose. They never delete anything. |
| Managed devices | What their signed capabilities allow ([cli-devices.md](cli-devices.md)) |
| Anyone else | Nothing |

- Each device decides from its own record of the caller, never from what the caller claims.
- Remote paths are validated: no `..`, absolute paths, drive prefixes or traversal through
  symlinks.
- Keyboard and mouse control is only between your own devices, on the local network, and only
  where *Allow control from my devices* is on.
- On macOS, a command asking the running app to read or write a file must prove it could read
  that file itself, so the app's access to protected folders isn't lent to other programs.

## Trust in the server

The coordination server and relay are self-hosted; no third-party services are used. As with
Parsec, the server and your GitHub account say which devices are yours.

**The server can:**

- refuse or delay service;
- see which devices talk to each other, when, and from which addresses;
- add a device to any account;
- change what managed devices allow, since it signs their capabilities.

**The server can't** read files, chat or keys.

Mitigations:

- Your devices announce every new device, with a button to remove it.
- A device signed in with a GitHub code or token waits for approval on one of your devices.
- Limiting sign-in to a GitHub organization, and 2FA on GitHub, narrow who can sign in.
- Removing a device ends its session and relay access at once. Organization membership is
  rechecked every few hours.
- Managed devices accept only capabilities signed by the server's key, pinned at first
  sign-in. A new key must be signed by the old one.

The relay admits only signed-in devices, but authorizes devices, not pairs. Devices of
accounts that don't collaborate could exchange packets through it; each refuses the other at
the TLS handshake.

More detail: [DESIGN.md](DESIGN.md#trust-model).
