// Shared by the build scripts of the binaries (app, CLI, server), with
// include!: records the commit a build is from as REMOTESYNC_COMMIT, for
// their version lines. The short ID, with "-dirty" when tracked files had
// uncommitted changes. REMOTESYNC_COMMIT in the environment overrides it
// (builds without git, e.g. the server's inside cross's container);
// "unknown" when neither is there.

fn stamp_commit() {
    use std::process::Command;
    println!("cargo:rerun-if-env-changed=REMOTESYNC_COMMIT");
    let git = |args: &[&str]| {
        Command::new("git")
            .args(args)
            .output()
            .ok()
            .filter(|o| o.status.success())
            .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
    };
    let commit = std::env::var("REMOTESYNC_COMMIT")
        .ok()
        .filter(|c| !c.is_empty())
        .unwrap_or_else(|| match git(&["rev-parse", "--short=7", "HEAD"]) {
            Some(id) => {
                // --no-optional-locks: status mustn't refresh .git/index,
                // which would rerun this script on the next build.
                let dirty = git(&[
                    "--no-optional-locks",
                    "status",
                    "--porcelain",
                    "--untracked-files=no",
                ])
                .is_some_and(|s| !s.is_empty());
                if dirty { format!("{id}-dirty") } else { id }
            }
            None => "unknown".into(),
        });
    println!("cargo:rustc-env=REMOTESYNC_COMMIT={commit}");
    // Again after a commit, a checkout or a change to tracked files.
    if let Some(dir) = git(&["rev-parse", "--absolute-git-dir"]) {
        println!("cargo:rerun-if-changed={dir}/HEAD");
        println!("cargo:rerun-if-changed={dir}/index");
        println!("cargo:rerun-if-changed={dir}/refs/heads");
    }
}
