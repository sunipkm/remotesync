# remotesync-iroh-relay

This crate is [iroh-relay](https://github.com/n0-computer/iroh) 1.7.0, by n0, for [RemoteSync](https://github.com/sunipkm/remotesync).
Its source is unchanged.
It depends on `remotesync-noq` and `remotesync-noq-proto`, in place of noq and noq-proto, and is published under its own name so that RemoteSync's crates can depend on it from crates.io.
Its library keeps the name `iroh_relay`.
Its program, tests and development dependencies are left out.

Use iroh-relay itself unless you need `remotesync-noq-proto`.

## License

As iroh-relay, this crate is licensed under either of [Apache License, Version 2.0](LICENSE-APACHE) or [MIT license](LICENSE-MIT), at your option.
Parts derived from tailscale are under the license in [LICENSE-BSD3](LICENSE-BSD3).
