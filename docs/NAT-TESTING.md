# Hole punching on real networks

How to measure whether devices on different networks connect directly, how long that takes,
and throughput direct vs relayed. Results go in the table at the end.

**Status: not run yet.** The code paths are covered on one machine (`server/tests/e2e.rs` and
`core/tests/account.rs` connect devices directly and through the relay). The networks below need
the server deployed (docs/SERVER.md) and devices on them.

## Networks

Test at least these pairs (A ↔ B):

| # | A | B |
|---|---|---|
| 1 | home network 1 (consumer router) | home / lab network 2 |
| 2 | home network 1 | university network |
| 3 | lab network 2 | university network |
| 4 | any of the above | phone hotspot (carrier-grade NAT) |

For each network, note:
- the NAT type, if known: whether `REMOTESYNC_RELAY_ONLY` is off and a direct path forms, the
  log shows the public address seen;
- whether UPnP/NAT-PMP/PCP is enabled on the router (iroh uses it when available);
- whether outbound UDP is allowed at all (some university networks block it).

## Procedure

On both devices: sign in to the same account, approve one from the other, and make sure they're
*not* on the same LAN (otherwise the LAN path is used, which is what you want normally, but not
what's being measured). Keep B running (`remotesync daemon` or the app). On A:

```sh
# 1. Default: relay first, then direct if punching works.
RUST_LOG=remotesync_net=info remotesync probe <B> --mb 200

# 2. Relay only, for the relay's throughput.
REMOTESYNC_RELAY_ONLY=1 remotesync probe <B> --mb 200

# 3. The other direction (run on B, probing A).
```

`probe` prints:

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

With `RUST_LOG=remotesync_net=info`, the log also shows the path change and its timing:
`connection to FBDD-86D5: relay → direct (203.0.113.7:41641) after 1.9 s`.

Repeat each measurement 3 times. Note the time of day: shared networks vary.

## Results

| Pair | Direct? | Time to direct | Direct Mbit/s | Relay Mbit/s | Notes |
|---|---|---|---|---|---|
| 1 home 1 ↔ home/lab 2 | | | | | |
| 2 home 1 ↔ university | | | | | |
| 3 lab 2 ↔ university | | | | | |
| 4 … ↔ hotspot (CGNAT) | | | | | |

**What to expect.**
- **Two consumer NATs:** usually go direct within a couple of seconds.
- **Symmetric NAT on one side:** carrier-grade NAT and some university firewalls often behave like this. The pair usually stays on the relay unless the other side's router offers UPnP/NAT-PMP/PCP. iroh doesn't do port prediction.
- **Relay throughput:** capped by the VM's bandwidth (on the Always Free A1, measure it) and by `client_rate`.
