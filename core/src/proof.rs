//! Proof that a front end may itself read the local paths it asks the
//! running RemoteSync to use (macOS's privacy folders).
//!
//! macOS asks each program before it reads Desktop, Documents, Downloads,
//! iCloud Drive, removable volumes and so on. Once RemoteSync may, any
//! program of the user's could otherwise have it read them on its behalf
//! (push `~/Documents` to another device and pull it back, say) through the
//! control socket. So every request that names local paths (a CLI command,
//! a front end's engine call, an answer to an offer) carries, for each,
//! a fingerprint of what's there: the start of a file, or a folder's
//! listing, hashed. Only a process that can read it can make one, and macOS
//! judges that process (the terminal, or whoever started it), not
//! RemoteSync. The running RemoteSync checks them before acting (macOS
//! only: elsewhere there are no such folders, and [`check`] passes).
//!
//! Paths are found loosely: every argument (relative to the directory the
//! command was typed in), and every string in an engine call that starts
//! with `/` or `~/`. Something that isn't a path costs a fingerprint of
//! its nearest existing parent, nothing more.

use std::collections::BTreeMap;
use std::io::Read;
use std::path::{Path, PathBuf};

use anyhow::{Result, bail};
use serde_json::Value;

/// Path (as resolved) → fingerprint.
pub type Proofs = BTreeMap<String, String>;

/// How much of a file is read for its fingerprint.
const PREFIX: usize = 4 << 10;

fn home_join(rest: &str) -> Option<PathBuf> {
    Some(dirs::home_dir()?.join(rest))
}

/// The local paths a CLI invocation may name: every argument after the
/// program, as typed in `cwd` (`--opt=VALUE` gives VALUE), and `cwd`.
pub fn from_args(args: &[String], cwd: &Path) -> Vec<PathBuf> {
    let mut out = vec![cwd.to_path_buf()];
    for a in args.iter().skip(1) {
        let a = match a.strip_prefix("--").and_then(|o| o.split_once('=')) {
            Some((_, v)) => v,
            None if a.starts_with('-') => continue,
            None => a.as_str(),
        };
        if let Some(rest) = a.strip_prefix("~/") {
            out.extend(home_join(rest));
        } else {
            out.push(cwd.join(a));
        }
    }
    out
}

/// The local paths in an engine call's arguments: strings that start with
/// `/` or `~/`.
pub fn from_json(v: &Value) -> Vec<PathBuf> {
    fn walk(v: &Value, out: &mut Vec<PathBuf>) {
        match v {
            Value::String(s) if s.starts_with('/') => out.push(PathBuf::from(s)),
            Value::String(s) => {
                if let Some(rest) = s.strip_prefix("~/") {
                    out.extend(home_join(rest));
                }
            }
            Value::Array(a) => a.iter().for_each(|v| walk(v, out)),
            Value::Object(o) => o.values().for_each(|v| walk(v, out)),
            _ => {}
        }
    }
    let mut out = Vec::new();
    walk(v, &mut out);
    out
}

/// The nearest existing path at or above `p`, and its fingerprint; `None`
/// if it can't be read.
fn fingerprint(p: &Path) -> Option<(String, String)> {
    let mut at = p;
    while std::fs::symlink_metadata(at).is_err() {
        at = at.parent()?;
    }
    let meta = std::fs::metadata(at).ok()?;
    let mut h = blake3::Hasher::new();
    if meta.is_dir() {
        let mut names: Vec<_> = std::fs::read_dir(at)
            .ok()?
            .filter_map(|e| e.ok().map(|e| e.file_name()))
            .collect();
        names.sort();
        for n in names {
            h.update(n.as_encoded_bytes());
            h.update(&[0]);
        }
    } else {
        let mut buf = Vec::with_capacity(PREFIX);
        std::fs::File::open(at)
            .ok()?
            .take(PREFIX as u64)
            .read_to_end(&mut buf)
            .ok()?;
        h.update(&buf);
        h.update(&meta.len().to_le_bytes());
    }
    Some((
        at.to_string_lossy().into_owned(),
        h.finalize().to_hex().to_string(),
    ))
}

/// A front end's proofs for `paths` (those it can read).
pub fn make(paths: &[PathBuf]) -> Proofs {
    paths.iter().filter_map(|p| fingerprint(p)).collect()
}

/// Whether the front end could read `paths` itself, as `proofs` show
/// (macOS; elsewhere, yes).
pub fn check(paths: &[PathBuf], proofs: &Proofs) -> Result<()> {
    if !cfg!(target_os = "macos") {
        return Ok(());
    }
    check_now(paths, proofs)
}

fn check_now(paths: &[PathBuf], proofs: &Proofs) -> Result<()> {
    for p in paths {
        // Not readable here either: whatever uses it fails by itself.
        let Some((at, fp)) = fingerprint(p) else {
            continue;
        };
        if proofs.get(&at) != Some(&fp) {
            bail!(
                "RemoteSync cannot confirm that this program may read {at} (macOS privacy \
                 settings). Run it from a terminal that has this permission, or try again if the \
                 setting just changed."
            );
        }
    }
    Ok(())
}

/// macOS: a command started through LaunchServices (`open --args …`, its
/// parent launchd) would have RemoteSync's own privacy permissions, not
/// its caller's: only the app itself and the background agent run that way.
pub fn launched_by_launchd() -> bool {
    #[cfg(target_os = "macos")]
    {
        rustix::process::getppid() == Some(rustix::process::Pid::INIT)
    }
    #[cfg(not(target_os = "macos"))]
    {
        false
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;

    #[test]
    fn only_a_reader_can_prove() {
        let dir = tempfile::tempdir().unwrap();
        let docs = dir.path().join("Documents");
        std::fs::create_dir(&docs).unwrap();
        std::fs::write(docs.join("secret.pdf"), b"secret").unwrap();
        let args: Vec<String> = ["remotesync", "push", "Documents/secret.pdf", "laptop:Home"]
            .map(String::from)
            .to_vec();
        let paths = from_args(&args, dir.path());
        let proofs = make(&paths);
        assert!(check_now(&paths, &proofs).is_ok());
        // Without them (a program that couldn't read the folder), no.
        assert!(check_now(&paths, &Proofs::new()).is_err());
        // Nor with another file's.
        let mut forged = proofs.clone();
        for fp in forged.values_mut() {
            *fp = "0".repeat(64);
        }
        assert!(check_now(&paths, &forged).is_err());
        // A destination that isn't there yet: its folder's listing.
        let paths = from_args(
            &[
                "remotesync".into(),
                "pull".into(),
                "laptop:x".into(),
                "Documents/new/".into(),
            ],
            dir.path(),
        );
        assert!(check_now(&paths, &make(&paths)).is_ok());
        assert!(check_now(&paths, &Proofs::new()).is_err());
    }

    #[test]
    fn finds_paths_in_engine_calls() {
        let v = serde_json::json!({"peer": "abc", "paths": ["/tmp/a", "~/Documents/b"], "dest": null, "text": "hello"});
        let p = from_json(&v);
        assert_eq!(p.len(), 2);
        assert_eq!(p[0], PathBuf::from("/tmp/a"));
        assert!(p[1].ends_with("Documents/b"));
    }
}
