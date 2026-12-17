// Shared by the build scripts of the binaries (app, CLI, server), with
// include!: the build's version, derived from git tags as annoray does it,
// so test builds say what they are.
//
// Tags are `<prefix>X.Y.Z` (`v` for the apps, `server-v` for the server),
// or `<prefix>X.Y.Z-preN`. At a tag the version is the tag's. M commits
// after one it's
//   after X.Y.Z:       X.Y.(Z+1)-dev.M+g<commit>
//   after X.Y.Z-preN:  X.Y.Z-pre(N+1).dev.M+g<commit>
// with `.dirty` added to the build metadata when tracked files have
// uncommitted changes (at a tag: X.Y.Z+g<commit>.dirty). A dev build sorts
// after the release it follows and before the next one, so the updaters
// neither offer the old release to it nor miss the next. With no tag (or no
// git), 0.0.1-dev.M+g<commit>, M counting every commit; without git, the
// crate's version (0.0.0: the checked-in files leave versions to the tags).
//
// Sets, for the crate's code:
//   REMOTESYNC_VERSION  the version above (semver)
//   REMOTESYNC_COMMIT   the short commit, with "-dirty", or "unknown"
//   REMOTESYNC_BUILD    what version lines show: "0.1.1 (4ba08bb)" at a
//                       release, the version alone otherwise (it names the
//                       commit already)
// REMOTESYNC_VERSION and REMOTESYNC_COMMIT in the environment override the
// derivation (cross's container has no git: scripts/build-version.sh
// computes them on the host, by the same rules).

fn stamp_build(tag_prefix: &str) {
    use std::process::Command;
    println!("cargo:rerun-if-env-changed=REMOTESYNC_VERSION");
    println!("cargo:rerun-if-env-changed=REMOTESYNC_COMMIT");
    let git = |args: &[&str]| {
        Command::new("git")
            .args(args)
            .output()
            .ok()
            .filter(|o| o.status.success())
            .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
    };
    let env = |k: &str| std::env::var(k).ok().filter(|v| !v.is_empty());
    let crate_version = env("CARGO_PKG_VERSION").unwrap_or_else(|| "0.0.0".into());

    let (version, commit) = match env("REMOTESYNC_VERSION") {
        Some(v) => (
            v,
            env("REMOTESYNC_COMMIT").unwrap_or_else(|| "unknown".into()),
        ),
        None => match git(&["rev-parse", "--short=7", "HEAD"]) {
            None => (crate_version, "unknown".into()),
            Some(sha) => {
                // --no-optional-locks: status mustn't refresh .git/index,
                // which would rerun this script on the next build.
                let dirty = git(&[
                    "--no-optional-locks",
                    "status",
                    "--porcelain",
                    "--untracked-files=no",
                    // The workspace (each crate is one folder below it):
                    // in the monorepo, the rest is another project.
                    "--",
                    "..",
                ])
                .is_some_and(|s| !s.is_empty());
                // In the monorepo, release tags carry the project's folder:
                // `remotesync/v0.2.0`.
                let pattern = format!("{tag_prefix}[0-9]*");
                let in_mono = format!("{MONOREPO_TAG}{tag_prefix}[0-9]*");
                let version = git(&[
                    "describe", "--tags", "--long", "--match", &pattern, "--match", &in_mono, "HEAD",
                ])
                    .and_then(|d| from_describe(&d, tag_prefix, &sha, dirty))
                    .unwrap_or_else(|| {
                        // No tag yet: before the first release, counting
                        // every commit (as scripts/build-version.sh does).
                        let dirty = if dirty { ".dirty" } else { "" };
                        let count = git(&["rev-list", "--count", "HEAD"])
                            .unwrap_or_else(|| "0".into());
                        format!("0.0.1-dev.{count}+g{sha}{dirty}")
                    });
                let commit = if dirty { format!("{sha}-dirty") } else { sha };
                (version, commit)
            }
        },
    };
    let build = if version.contains('+') {
        version.clone()
    } else {
        format!("{version} ({commit})")
    };
    println!("cargo:rustc-env=REMOTESYNC_VERSION={version}");
    println!("cargo:rustc-env=REMOTESYNC_COMMIT={commit}");
    println!("cargo:rustc-env=REMOTESYNC_BUILD={build}");
    // Again after a commit, a checkout, a new tag or a change to tracked
    // files.
    if let Some(dir) = git(&["rev-parse", "--absolute-git-dir"]) {
        for p in ["HEAD", "index", "refs/heads", "refs/tags", "packed-refs"] {
            println!("cargo:rerun-if-changed={dir}/{p}");
        }
    }
}

/// The prefix of RemoteSync's release tags in the monorepo.
const MONOREPO_TAG: &str = "remotesync/";

/// The version from `git describe --long` output, e.g.
/// `v0.1.1-3-g4a29770`; None if the tag isn't `<prefix>X.Y.Z[-preN]`.
fn from_describe(described: &str, prefix: &str, sha: &str, dirty: bool) -> Option<String> {
    let mut parts = described.rsplitn(3, '-');
    let (_g, count, tag) = (parts.next()?, parts.next()?, parts.next()?);
    let count: u64 = count.parse().ok()?;
    let tag = tag.strip_prefix(MONOREPO_TAG).unwrap_or(tag);
    let tag = tag.strip_prefix(prefix)?;
    let (release, pre) = match tag.split_once("-pre") {
        Some((r, n)) => (r, Some(n.parse::<u64>().ok()?)),
        None => (tag, None),
    };
    let mut nums = release.split('.').map(|n| n.parse::<u64>().ok());
    let (major, minor, patch) = (nums.next()??, nums.next()??, nums.next()??);
    if nums.next().is_some() {
        return None;
    }
    let dirty = if dirty { ".dirty" } else { "" };
    Some(match (count, pre) {
        (0, _) if dirty.is_empty() => tag.to_string(),
        (0, _) => format!("{tag}+g{sha}{dirty}"),
        (m, Some(n)) => format!("{major}.{minor}.{patch}-pre{}.dev.{m}+g{sha}{dirty}", n + 1),
        (m, None) => format!("{major}.{minor}.{}-dev.{m}+g{sha}{dirty}", patch + 1),
    })
}
