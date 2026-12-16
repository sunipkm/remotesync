# NAT Traversal Testing

This document is intended for developers measuring RemoteSync's connections between devices on different networks.
It defines the network pairs to test, the measurement procedure, and the table in which results are recorded.

Automated tests cover direct and relayed connections on one machine (`server/tests/e2e.rs`, `core/tests/account.rs`).
The measurements below require a deployed server ([SERVER.md](SERVER.md)) and devices on the networks under test.

## Networks

Test at least these pairs:

| #   | Device A                         | Device B                          |
| --- | -------------------------------- | --------------------------------- |
| 1   | Home network 1 (consumer router) | Home or lab network 2             |
| 2   | Home network 1                   | University network                |
| 3   | Lab network 2                    | University network                |
| 4   | Any of the above                 | Phone hotspot (carrier-grade NAT) |

For each network, record:

- whether its router changes ports per destination, as reported by the address responder: the log shows `hard NAT` (changes ports) or `easy NAT` (keeps one port) with `RUST_LOG=remotesync_core::punched=debug`;
- whether UPnP, NAT-PMP or PCP is enabled on the router (iroh uses them when available);
- whether outbound UDP is permitted (some university networks block it).

## Procedure

1. Sign both devices in to the same account.
2. Confirm that they are not on the same local network; otherwise the local path is used, which is the intended behavior but not what is being measured.
3. Keep device B running (`remotesync daemon` or the app).
4. On device A, run each measurement:

   ```sh
   # Default: the punched path first, then iroh (relay, upgraded to direct).
   RUST_LOG=remotesync_net=info,remotesync_core::punched=debug remotesync probe <B> --mb 200

   # iroh only, without the punched path.
   REMOTESYNC_PROBE_IROH=1 remotesync probe <B> --mb 200

   # Relay only, for the relay's throughput.
   REMOTESYNC_RELAY_ONLY=1 remotesync probe <B> --mb 200
   ```

5. Repeat the measurements in the other direction, probing A from B.
6. Repeat each measurement 3 times, and record the time of day: throughput on shared networks varies.

`probe` reports the connection time, the path, throughput per second, and when a direct path formed:

```
Probing bravo (linux x86_64) through the account
connected in 0.84 s over relay
    1.0 s      18.9 MB    151.2 Mbit/s  relay
    2.0 s      61.0 MB    336.9 Mbit/s  direct
...
200 MB in 6.1 s: 275.0 Mbit/s average
direct path from 1.9 s after starting to connect
  direct: 330.2 Mbit/s over 5.1 s
  relay: 151.2 Mbit/s over 1.0 s
```

With `RUST_LOG=remotesync_net=info`, the log also records each path change and its timing, for example `connection to FBDD-86D5: relay → direct (203.0.113.7:41641) after 1.9 s`.

## Expected Results

- **Two consumer routers** usually connect directly within a few seconds.
- **One router that changes ports per destination** (common with carrier-grade NAT and some university firewalls): the punched path usually connects, by port scanning from the other device; iroh alone usually remains on the relay unless the other router offers UPnP, NAT-PMP or PCP.
- **Two routers that change ports per destination** cannot connect directly, and remain on the relay.
- **Relay throughput** is limited by the server's bandwidth and by `client_rate`.

## Results

| Pair                                | Path | Time to direct | Direct Mbit/s | Relay Mbit/s | Notes |
| ----------------------------------- | ---- | -------------- | ------------- | ------------ | ----- |
| 1 Home 1 ↔ Home or lab 2            |      |                |               |              |       |
| 2 Home 1 ↔ University               |      |                |               |              |       |
| 3 Lab 2 ↔ University                |      |                |               |              |       |
| 4 Any ↔ Hotspot (carrier-grade NAT) |      |                |               |              |       |
