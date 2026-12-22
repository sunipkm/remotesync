# remotesync-iroh

This crate is [iroh](https://github.com/n0-computer/iroh) 1.7.0, by n0, with changes made for [RemoteSync](https://github.com/sunipkm/remotesync).
It is published under its own name so that RemoteSync's crates can depend on it from crates.io.
Its library keeps the name `iroh`, so code written against iroh 1.7.0 compiles against it unchanged.

Use iroh itself unless you need these changes.

## Changes

All changes are in `src/socket/remote_map/remote_state.rs`, and are marked with comments that begin with `RemoteSync:`.

1. When a connection is added, the client opens a path to every known address of the remote other than a relay.
   iroh 1.7.0 opens a path to a custom transport's address only when that address carries the handshake.
2. A custom transport's path that is abandoned is opened again after one second.
   iroh 1.7.0 does not open it again.
3. One IP path stays open when the selected path is not an IP path.
   iroh 1.7.0 counted the IP paths once before closing the unselected ones, and so closed all of them when a custom path was selected.

Everything else is iroh 1.7.0 as published: its source, its build script and its features.
Its examples and integration tests are left out.

## License

As iroh, this crate is licensed under either of [Apache License, Version 2.0](LICENSE-APACHE) or [MIT license](LICENSE-MIT), at your option.
Parts derived from tailscale are under the license in [LICENSE-BSD3](LICENSE-BSD3).
