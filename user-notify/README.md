# remotesync-user-notify

This crate is [user-notify](https://github.com/Simon-Laux/user-notify) 0.4.2, by Simon Laux and WofWca, with changes made for [RemoteSync](https://github.com/sunipkm/remotesync).
It is published under its own name so that RemoteSync's crates can depend on it from crates.io.
Its library keeps the name `user_notify`, so code written against user-notify 0.4.2 compiles against it unchanged.
It is licensed, as user-notify is, under the GNU Lesser General Public License, version 3 or later ([LICENSE.md](LICENSE.md)).
User-notify's own README is [README.upstream.md](README.upstream.md).

Use user-notify itself unless you need these changes.

## Changes

All changes are in `src/notification.rs`, `src/platform_impl/mac_os/builder.rs`, `src/platform_impl/windows.rs`, `src/platform_impl/xdg/mod.rs` and `Cargo.toml`, and are marked with comments that begin with `RemoteSync:`.

1. `NotificationBuilder::set_sound` sets whether a notification makes a sound.
   - **macOS**: the default sound (`UNNotificationSound.defaultSound`), or none.
   - **Windows**: the SMS sound, or `<audio silent="true" />`.
   - **Linux**: the `sound-name` hint `message-new-instant`, or the `suppress-sound` hint.

   Without it, each platform does as user-notify 0.4.2 does: macOS plays no sound, Windows plays the SMS sound, and on Linux the notification server decides.
2. The result of `notify_rust::handle_action` on Linux is ignored explicitly (`let _ =`), as it was implicitly, so that the crate builds without warnings as a path dependency.
