// Release Windows builds are GUI-subsystem executables (no console window
// when launched from Explorer); CLI subcommands attach to the parent
// terminal instead (see `remotesync_core::cli`).
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod app;
mod appicon;
mod commands;
mod media;
mod update;

fn main() {
    if let Some(code) =
        remotesync_desktop::call::main_if_call(&std::env::args().collect::<Vec<_>>())
    {
        std::process::exit(code);
    }
    if let Some(code) = remotesync_desktop::remote::main_if_view() {
        std::process::exit(code);
    }
    remotesync_desktop::install();
    remotesync_core::cli::main(Box::new(app::run), env!("REMOTESYNC_BUILD"));
}
