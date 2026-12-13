use std::process::Command;

fn main() {
    // The commit this was built from, for Settings → About: the short ID,
    // with "-dirty" when there were uncommitted changes. REMOTESYNC_COMMIT
    // overrides it (builds without git); "unknown" when neither is there.
    println!("cargo:rerun-if-env-changed=REMOTESYNC_COMMIT");
    let git = |args: &[&str]| {
        Command::new("git")
            .args(args)
            .output()
            .ok()
            .filter(|o| o.status.success())
            .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
    };
    let commit = std::env::var("REMOTESYNC_COMMIT").ok().unwrap_or_else(|| {
        match git(&["rev-parse", "--short=7", "HEAD"]) {
            Some(id) => {
                let dirty = git(&["status", "--porcelain", "--untracked-files=no"])
                    .is_some_and(|s| !s.is_empty());
                if dirty { format!("{id}-dirty") } else { id }
            }
            None => "unknown".into(),
        }
    });
    println!("cargo:rustc-env=REMOTESYNC_COMMIT={commit}");
    // Again after a commit, a checkout or a change to tracked files.
    if let Some(dir) = git(&["rev-parse", "--absolute-git-dir"]) {
        println!("cargo:rerun-if-changed={dir}/HEAD");
        println!("cargo:rerun-if-changed={dir}/index");
        println!("cargo:rerun-if-changed={dir}/refs/heads");
    }
    tauri_build::build()
}
