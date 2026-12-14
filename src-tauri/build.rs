include!("../build-support/commit.rs");

fn main() {
    stamp_build("v");
    tauri_build::build()
}
