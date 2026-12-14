//! `remotesync-cli`: RemoteSync without a window, for servers, NAS boxes
//! and SSH sessions. Same engine and commands as the app's CLI; sign in
//! with an enrollment key (`login <server> --key …`) or by opening the
//! printed link on any device.

fn main() {
    remotesync_core::cli::main_terminal(env!("REMOTESYNC_COMMIT"));
}
