# Server Identity Check

This document is a proposal intended for developers working on RemoteSync.
It describes how devices verify that they are connected to the coordination server they signed in to, using the Capability Signing Key (CSK) they already pin.

## Problem

Devices authenticate the coordination server only through its TLS certificate, verified against the public certificate authorities.
Whoever controls the server's domain, through DNS, routing or the hosting account, can usually obtain a valid certificate for it within minutes.
A network that intercepts TLS with a locally installed root certificate can do the same without controlling the domain.

The devices then accept everything the impostor sends:

- any session token is accepted, so every device stays signed in;
- the account's device list can include a device the impostor controls, which the account's devices then treat as a personal device, with access to shared folders, SSH and tunnels, and copies of conversations;
- each device can be sent a different device list, so the new device is not announced where the user would see it.

Devices already pin the CSK at first sign-in (`next_caps_key` in `core/src/account.rs`), and an impostor cannot produce a handover signed by the pinned key.
The pin does not currently identify the server:

- a different key without a valid handover is logged as a warning, and the device continues;
- a server that sends no key is not challenged;
- a fresh sign-in (`ServerMsg::LoggedIn`) clears the pin, so an impostor can request a sign-in and supply a new key.

## Design

The server proves possession of the pinned CSK on every connection, and a device that pins a key refuses a server that cannot.

### Proof

The proof is bound to the TLS connection through a keying material exporter ([RFC 8446, section 7.5](https://www.rfc-editor.org/rfc/rfc8446#section-7.5); [RFC 5705](https://www.rfc-editor.org/rfc/rfc5705) for TLS 1.2), which is unique to each connection and cannot be relayed to another.

1. Both peers derive 32 bytes from the connection with a fixed label, `EXPORTER-remotesync-server-identity`, and no context.
2. The server signs a fixed context string followed by those bytes with the CSK.
3. The server sends the signature in its first message, `ServerMsg::Challenge`, as a new optional field `server_proof`.
4. The device verifies the signature against its pinned key before it sends `ClientMsg::Hello` or acts on any server message.

Binding to the TLS connection requires the server to terminate TLS itself, which is the only supported deployment.
Both the server and the device use `tokio-rustls`, which provides `export_keying_material` on the connection.

If the exporter is not available on a platform, a device nonce is the alternative: `ClientMsg::Hello` carries a nonce, and the server signs it together with its own challenge nonce before sending any other message.
This costs one message and leaves the device's `Hello` unverified until the proof arrives.

### Pinning

- The pin is set at the first sign-in of a device, by trust on first use, as it is today.
- The pin is kept across later sign-ins; `ServerMsg::LoggedIn` no longer clears it.
- The pin is removed only when the user signs out, which already removes the device's account records.
- A device records that its server has proven its identity once (`server_proves`).
  From then on, a missing or invalid proof is a refusal, so an impostor cannot claim to be an older server.

### Key Rotation

- `rsadmin rotate-caps-key` continues to publish a handover signed by the previous key, and the server signs the proof with the new key.
- A device accepts the new key when the handover from its pinned key verifies, and then verifies the proof against the new key.
- A device offline across two rotations cannot follow a single handover.
  The server keeps the chain of handovers, and `ServerInfo` carries every handover since the oldest key any registered device may still pin.

### Refusal

A device that refuses the server:

- disconnects, and retries with backoff, since the cause may be temporary (DNS, a captive portal, a network that intercepts TLS);
- keeps working with devices it already knows on the local network, as it does when the server is unavailable;
- shows the user that the server could not prove its identity, with the server's address;
- offers to sign out and sign in again, which accepts the server's current key, with a warning that this is required only after the server's database or key was lost.

Command-line devices log the refusal, and report it in `remotesync account status`.

## Protocol

The change is additive, in device-to-server protocol 1.3:

- `ServerMsg::Challenge` gains the optional field `server_proof` (hex Ed25519 signature).
- `ServerInfo` gains the optional field `caps_handovers`, the chain of handovers, alongside `caps_handover`.
- A 1.2 device ignores both fields.
- A 1.3 device connecting to a 1.2 server receives no proof; it continues as today until it has seen a proof from that server once.

Servers are updated first.
Devices begin refusing only after they have seen a proof, so updating devices before the server does not disconnect them.

## Scope

The check protects against:

- control of the server's domain, routing or hosting account, without the server's database;
- certificates issued to someone other than the server operator;
- networks that intercept TLS with a locally installed root certificate.

The check does not protect against:

- the server operator, who holds the CSK and determines account membership;
- theft of the server's database, which contains the CSK.

Account membership that the operator cannot change requires devices to sign the keys of new devices, and peers to verify those signatures instead of the server's device list.
That is a separate proposal.

## Operational Consequences

- Losing the server's database, or its CSK, requires every device to sign out and sign in again.
  The loss of the database already requires this, as described in [SERVER.md](../SERVER.md#backups).
- Backups of the database (`rsadmin backup`) therefore also preserve the server's identity, and must be protected accordingly.
- Moving the server to another host keeps its identity when the database moves with it.

## Implementation

1. **Server**: derive the exporter from the accepted TLS connection, sign it with the CSK, and send `server_proof` in `Challenge`; serve the handover chain.
2. **Device**: derive the exporter from the WebSocket's TLS connection, verify the proof before `Hello`, keep the pin across sign-ins, record `server_proves`, and follow the handover chain.
3. **Refusal**: the user notice, the sign-out and sign-in path, and `account status`.
4. **Tests**: an end-to-end test with an impostor server holding a valid certificate and a different CSK, which the device must refuse; rotation across two keys; a 1.2 server.
5. **Documentation**: SECURITY.md (the mitigation), PROTOCOL.md (1.3), SERVER.md (backups and moving the server).
