# remotesync-iroh

This crate is [iroh](https://github.com/n0-computer/iroh) 1.7.0, by n0, with changes made for [RemoteSync](https://github.com/sunipkm/remotesync).
It is published under its own name so that RemoteSync's crates can depend on it from crates.io.
Its library keeps the name `iroh`, so code written against iroh 1.7.0 compiles against it unchanged.

Use iroh itself unless you need these changes.

## Changes

All changes are in `src/socket/remote_map/remote_state.rs`, `src/socket.rs`, `src/endpoint.rs`, `src/socket/transports.rs`, `src/socket/transports/relay.rs`, `src/socket/transports/relay/actor.rs` and `src/endpoint/quic.rs`, and are marked with comments that begin with `RemoteSync:`.

1. When a connection is added, the client opens a path to every known address of the remote other than a relay.
   iroh 1.7.0 opens a path to a custom transport's address only when that address carries the handshake.
2. A custom transport's path that is abandoned is opened again after one second.
   iroh 1.7.0 does not open it again.
3. One IP path stays open when the selected path is not an IP path.
   iroh 1.7.0 counted the IP paths once before closing the unselected ones, and so closed all of them when a custom path was selected.
4. A custom transport's path is pinged every 0.5 s and abandoned after 2 s without an answer, so that its traffic moves to another path promptly, unless change 6 sets other timers for its transport.
   iroh 1.7.0 pings a quiet path every 5 s and abandons it after 15 s (relay paths later still), which remains so for the other paths.
5. `Endpoint::add_remote_addrs` gives the endpoint more addresses of a remote endpoint without connecting.
   A custom transport's or a relay's address among them becomes a path of the connections already open to it, on the side that opened them.
6. `transports::set_custom_path_timers` sets the ping interval and idle timeout of one custom transport's paths, in place of the 0.5 s and 2 s of change 4.
7. A change of the machine's network interfaces leaves custom transports' paths open, as it does relay paths.
   iroh 1.7.0 counted them unrecoverable, and closed every one of them on any change, even an interface coming or going that they do not use.
8. A change of the relay map closes each relay connection whose relay was removed or whose authorization token changed, and the home relay is connected again with its new token.
   iroh 1.7.0 read a relay's token only when its connection started, so a token replaced with `Endpoint::insert_relay` was not used until that connection stopped for another reason, and the relay refused the old token on every attempt until then.
   A home relay that is no longer in the relay map is not connected again.
9. `QuicTransportConfig::send_buffer_by_priority` sets the most data a send stream may hold unacknowledged, by its priority, through RemoteSync's noq-proto (`remotesync/noq-proto/README.md`).
   iroh 1.7.0 has no such setting, and noq-proto 1.7.0 bounds the data of all streams together only.

Everything else is iroh 1.7.0 as published: its source, its build script and its features.
Its examples and integration tests are left out.

## License

As iroh, this crate is licensed under either of [Apache License, Version 2.0](LICENSE-APACHE) or [MIT license](LICENSE-MIT), at your option.
Parts derived from tailscale are under the license in [LICENSE-BSD3](LICENSE-BSD3).
