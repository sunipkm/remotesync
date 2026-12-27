# remotesync-noq-proto

This crate is [noq-proto](https://github.com/n0-computer/noq) 1.7.0, by n0, with changes made for [RemoteSync](https://github.com/sunipkm/remotesync).
It is published under its own name so that RemoteSync's crates can depend on it from crates.io, and its library keeps the name `noq_proto`.
The crates noq, iroh-relay and iroh use it through `remotesync-noq`, `remotesync-iroh-relay` and `remotesync-iroh`.

Use noq-proto itself unless you need these changes.

## Changes

All changes are in `src/congestion.rs`, `src/config/transport.rs`, `src/connection/mod.rs`, `src/connection/paths.rs`, `src/connection/spaces.rs`, `src/connection/packet_builder.rs`, `src/connection/streams/mod.rs`, `src/connection/streams/send.rs` and `src/connection/streams/state.rs`, and are marked with comments that begin with `RemoteSync:`.
Changes 1 to 5 leave the behavior of noq-proto's own congestion controllers and configuration unchanged.

1. Each packet records the highest priority among its stream frames, or `i32::MAX` when it carries datagrams (`SentPacket::priority`).
   A packet with neither records `None`.
2. A path counts its bytes in flight by that priority as well as in total (`InFlightByPriority`), through the same accounting of each packet sent, acknowledged, lost or abandoned.
3. The congestion controller receives the priority with each packet sent and with each acknowledgement (`Controller::on_packet_sent_with_priority` and `Controller::on_ack_with_priority`).
   They default to `on_packet_sent` and `on_ack`.
4. The controller decides whether a packet may be sent (`Controller::admit`): with any stream's data, only with the data of streams of a priority or higher and datagrams, or not at all (`Admit`).
   The default admits any packet while the bytes in flight stay within the congestion window, which is noq-proto's own check.
   A packet admitted for a priority carries only the streams of that priority or higher, and is held back unless such a stream or a datagram has data waiting.
5. A send stream may be limited in the data it holds unacknowledged, by its priority (`TransportConfig::send_buffer_by_priority`): a write at the limit is blocked until acknowledgements take the stream back under it, which gives its writer back pressure.
   noq-proto 1.7.0 bounds the data of all streams together only (`TransportConfig::send_window`).
6. A connection sends from its paths in turn, starting each time from the path after the one that sent last (`Connection::poll_transmit`).
   noq-proto 1.7.0 starts from the first path every time, so that a path with data always ready, under a congestion controller that does not pace it, leaves the others no turn: a new path's validation is never sent.

Everything else is noq-proto 1.7.0 as published.
Its benchmarks are left out.
Its tests run in this folder (`cargo test`).

## License

As noq-proto, this crate is licensed under either of [Apache License, Version 2.0](LICENSE-APACHE) or [MIT license](LICENSE-MIT), at your option.
