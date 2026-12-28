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
// The release is the highest tag behind HEAD, and M counts the commits
// since it that changed RemoteSync's folder. In the monorepo, release tags
// are `remotesync/<tag>` and sit on the commits `git subtree split` made
// for the public repository, which aren't in the monorepo's history: such
// a tag stands for the newest monorepo commit whose `remotesync/` folder
// holds exactly the tagged files. So a commit gets the same version in
// either repository.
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
    println!("cargo:rerun-if-env-changed=REMOTESYNC_VERSION");
    println!("cargo:rerun-if-env-changed=REMOTESYNC_COMMIT");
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
                let version = latest_release(tag_prefix)
                    .map(|(tag, count)| dev_version(&tag, count, &sha, dirty))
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
    for p in ["HEAD", "index", "refs/heads", "refs/tags", "packed-refs"] {
        // Where git keeps it (a linked worktree has only some of its own).
        // Cargo takes one that is missing as changed, at every build:
        // packed-refs, until git packs the refs. That removes them from
        // refs/, which is noticed there.
        if let Some(path) = git(&["rev-parse", "--path-format=absolute", "--git-path", p])
            && std::path::Path::new(&path).exists()
        {
            println!("cargo:rerun-if-changed={path}");
        }
    }
}

/// Runs git (in the crate's folder) and returns its output, trimmed; None
/// if it fails. `input` is written to its standard input.
fn git_with(args: &[&str], input: Option<&str>) -> Option<String> {
    use std::io::Write;
    use std::process::{Command, Stdio};
    let mut child = Command::new("git")
        .args(args)
        .stdin(if input.is_some() { Stdio::piped() } else { Stdio::null() })
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    if let (Some(text), Some(mut stdin)) = (input, child.stdin.take()) {
        stdin.write_all(text.as_bytes()).ok()?;
    }
    let out = child.wait_with_output().ok()?;
    out.status
        .success()
        .then(|| String::from_utf8_lossy(&out.stdout).trim().to_string())
}

fn git(args: &[&str]) -> Option<String> {
    git_with(args, None)
}

/// The prefix of RemoteSync's release tags in the monorepo.
const MONOREPO_TAG: &str = "remotesync/";

/// A release tag's version: `<prefix>X.Y.Z` or `<prefix>X.Y.Z-preN`, with
/// or without [`MONOREPO_TAG`] before it. The fourth number is the
/// pre-release (`u64::MAX` for a release, which sorts after its
/// pre-releases).
fn parse_tag(tag: &str, prefix: &str) -> Option<[u64; 4]> {
    let tag = tag.strip_prefix(MONOREPO_TAG).unwrap_or(tag);
    let tag = tag.strip_prefix(prefix)?;
    let (release, pre) = match tag.split_once("-pre") {
        Some((r, n)) => (r, n.parse::<u64>().ok()?),
        None => (tag, u64::MAX),
    };
    let mut nums = release.split('.').map(|n| n.parse::<u64>().ok());
    let (major, minor, patch) = (nums.next()??, nums.next()??, nums.next()??);
    if nums.next().is_some() {
        return None;
    }
    Some([major, minor, patch, pre])
}

/// The highest release tag behind HEAD (without [`MONOREPO_TAG`]), and how
/// many commits since it changed RemoteSync's folder.
fn latest_release(prefix: &str) -> Option<(String, u64)> {
    // RemoteSync's folder in the repository: `remotesync` in the monorepo,
    // the top in its own (the build script runs one folder below it).
    let folder = git(&["-C", "..", "rev-parse", "--show-prefix"])?;
    let folder = folder.trim_end_matches('/').to_string();
    let path = format!(":/{folder}");
    let names = git(&[
        "tag",
        "-l",
        &format!("{prefix}[0-9]*"),
        &format!("{MONOREPO_TAG}{prefix}[0-9]*"),
    ])?;
    let mut tags: Vec<([u64; 4], &str)> = names
        .lines()
        .filter_map(|t| Some((parse_tag(t, prefix)?, t)))
        .collect();
    tags.sort_unstable_by_key(|t| std::cmp::Reverse(t.0));
    // The monorepo's commits that changed the folder, by the folder's
    // contents (newest first): made at most once, for a split tag.
    let mut by_tree: Option<Vec<(String, String)>> = None;
    for (_, tag) in tags {
        let Some(at) = git(&["rev-parse", &format!("{tag}^{{commit}}")]) else {
            continue;
        };
        let source = if git(&["merge-base", "--is-ancestor", &at, "HEAD"]).is_some() {
            Some(at)
        } else if folder.is_empty() {
            None
        } else {
            git(&["rev-parse", &format!("{tag}^{{tree}}")]).and_then(|tree| {
                let commits = by_tree.get_or_insert_with(|| folder_trees(&path, &folder));
                commits.iter().find(|(_, t)| *t == tree).map(|(c, _)| c.clone())
            })
        };
        let count = source
            .and_then(|s| git(&["rev-list", "--count", &format!("{s}..HEAD"), "--", &path]))
            .and_then(|n| n.parse().ok());
        if let Some(count) = count {
            let tag = tag.strip_prefix(MONOREPO_TAG).unwrap_or(tag);
            return Some((tag.to_string(), count));
        }
    }
    None
}

/// The commits behind HEAD that changed `folder` (newest first), each with
/// the folder's tree.
fn folder_trees(path: &str, folder: &str) -> Vec<(String, String)> {
    let Some(commits) = git(&["rev-list", "HEAD", "--", path]) else {
        return Vec::new();
    };
    let commits: Vec<&str> = commits.lines().collect();
    let query: String = commits.iter().map(|c| format!("{c}:{folder}\n")).collect();
    let Some(trees) = git_with(&["cat-file", "--batch-check=%(objectname)"], Some(&query)) else {
        return Vec::new();
    };
    commits
        .iter()
        .zip(trees.lines())
        .map(|(c, t)| (c.to_string(), t.to_string()))
        .collect()
}

/// The version `count` commits after the release `tag` (`<prefix>X.Y.Z` or
/// `<prefix>X.Y.Z-preN`).
fn dev_version(tag: &str, count: u64, sha: &str, dirty: bool) -> String {
    let version = tag.trim_start_matches(|c: char| !c.is_ascii_digit());
    let dirty = if dirty { ".dirty" } else { "" };
    let nums = parse_tag(version, "").unwrap_or([0, 0, 0, u64::MAX]);
    let [major, minor, patch, pre] = nums;
    match (count, pre) {
        (0, _) if dirty.is_empty() => version.to_string(),
        (0, _) => format!("{version}+g{sha}{dirty}"),
        (m, u64::MAX) => format!(
            "{major}.{minor}.{}-dev.{m}+g{sha}{dirty}",
            patch.saturating_add(1)
        ),
        (m, n) => format!(
            "{major}.{minor}.{patch}-pre{}.dev.{m}+g{sha}{dirty}",
            n.saturating_add(1)
        ),
    }
}
