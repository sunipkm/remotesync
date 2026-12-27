# remotesync-noq

This crate is [noq](https://github.com/n0-computer/noq) 1.7.0, by n0, for [RemoteSync](https://github.com/sunipkm/remotesync).
Its source is unchanged.
It depends on `remotesync-noq-proto`, noq-proto with RemoteSync's changes, in place of noq-proto, and is published under its own name so that RemoteSync's crates can depend on it from crates.io.
Its library keeps the name `noq`.
Its examples, tests, benchmarks and development dependencies are left out.

Use noq itself unless you need `remotesync-noq-proto`.

## License

As noq, this crate is licensed under either of [Apache License, Version 2.0](LICENSE-APACHE) or [MIT license](LICENSE-MIT), at your option.
