include!("../build-support/commit.rs");

fn main() {
    stamp_build("v");
    println!("cargo:rerun-if-changed=windows.rc");
    println!("cargo:rerun-if-changed=../src-tauri/icons/icon.ico");
    // Nothing for other systems.
    let icon = embed_resource::compile("windows.rc", embed_resource::NONE);
    if let Err(e) = icon.manifest_optional() {
        println!("cargo:warning=the program has no icon: {e}");
    }
}
