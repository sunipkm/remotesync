include!("../build-support/commit.rs");

fn main() {
    stamp_commit();
    tauri_build::build()
}
