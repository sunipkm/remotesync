//! Where a host device's received files go, and whose they are.
//!
//! A host device's node runs as a system user of its own, whose home nobody
//! else opens. Its unit names a folder outside it ([`FOLDER`]), which
//! `remotesync host downloads` changes, and the files' owner ([`OWNER`]).
//! A transfer that is complete is handed over: to the owner, or, without
//! one, made readable by everyone on the computer.
//!
//! The node holds `CAP_CHOWN` for this, and the folder may belong to a user
//! who changes it meanwhile. So nothing is reached by a path: each entry is
//! opened from its folder without following links, and only what this node
//! owns is changed. A folder is handed over after everything in it, so that
//! its new owner cannot exchange an entry before.

use std::os::fd::{AsFd, BorrowedFd};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use rustix::fs::{AtFlags, Dir, FileType, Gid, Mode, OFlags, Uid};

/// The folder, in the unit's environment.
pub const FOLDER: &str = "REMOTESYNC_DOWNLOADS";
/// The files' owner there, as `<user ID>:<group ID>`.
pub const OWNER: &str = "REMOTESYNC_DOWNLOADS_OWNER";
/// The mount point of the drive the folder is on, unless it is the
/// system's.
pub const MOUNT: &str = "REMOTESYNC_DOWNLOADS_MOUNT";

/// The place for received files.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Place {
    pub folder: PathBuf,
    pub owner: Option<(u32, u32)>,
    pub mount: Option<PathBuf>,
}

/// An owner as in [`OWNER`].
pub fn owner(text: &str) -> Option<(u32, u32)> {
    let (user, group) = text.split_once(':')?;
    Some((user.parse().ok()?, group.parse().ok()?))
}

/// The place this process's environment names, if it does (a host device).
pub fn place() -> Option<Place> {
    let path = |name| {
        std::env::var_os(name)
            .map(PathBuf::from)
            .filter(|p| p.is_absolute())
    };
    Some(Place {
        folder: path(FOLDER)?,
        owner: std::env::var(OWNER).ok().as_deref().and_then(owner),
        mount: path(MOUNT),
    })
}

/// The mount point of the drive `folder` is on; None: the system's.
pub fn mount_of(folder: &Path) -> Result<Option<PathBuf>> {
    let dev = folder.metadata()?.dev();
    let mut at = folder;
    while let Some(parent) = at.parent() {
        if parent.metadata()?.dev() != dev {
            return Ok(Some(at.to_path_buf()));
        }
        at = parent;
    }
    Ok(None)
}

/// Whether a drive is mounted at `at`.
fn mounted(at: &Path) -> bool {
    let dev = |p: &Path| p.metadata().ok().map(|m| m.dev());
    match (dev(at), at.parent().and_then(dev)) {
        (Some(here), Some(above)) => here != above,
        _ => false,
    }
}

impl Place {
    /// Whether files can go there now: without its drive, they would fill
    /// the system's.
    pub fn check(&self) -> Result<()> {
        if self.mount.as_deref().is_some_and(|m| !mounted(m)) {
            bail!("the drive for received files is not mounted on that device");
        }
        if !self.folder.is_dir() {
            bail!("the folder for received files does not exist on that device");
        }
        Ok(())
    }

    /// Hands over what a complete transfer put there, by its top-level
    /// names.
    pub fn hand_over(&self, names: &[String]) -> Result<()> {
        let folder = rustix::fs::open(
            &self.folder,
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
            Mode::empty(),
        )?;
        let me = rustix::process::geteuid();
        for name in names {
            // A single name, as the transfer made it: no path.
            if name.is_empty() || name == "." || name == ".." || name.contains('/') {
                bail!("{name}: not a name");
            }
            let name = std::ffi::CString::new(name.as_str())?;
            give(folder.as_fd(), &name, self.owner, me)
                .with_context(|| format!("{}", name.to_string_lossy()))?;
        }
        Ok(())
    }
}

/// Hands `name`, in the folder `within`, over with everything in it.
fn give(
    within: BorrowedFd<'_>,
    name: &std::ffi::CStr,
    owner: Option<(u32, u32)>,
    me: Uid,
) -> Result<()> {
    let ids = owner.map(|(u, g)| (Uid::from_raw(u), Gid::from_raw(g)));
    let seen = rustix::fs::statat(within, name, AtFlags::SYMLINK_NOFOLLOW)?;
    // Another's already: some drives give every file one owner.
    if seen.st_uid != me.as_raw() {
        return Ok(());
    }
    match FileType::from_raw_mode(seen.st_mode) {
        FileType::Symlink => {
            if let Some((user, group)) = ids {
                rustix::fs::chownat(
                    within,
                    name,
                    Some(user),
                    Some(group),
                    AtFlags::SYMLINK_NOFOLLOW,
                )?;
            }
            return Ok(());
        }
        FileType::RegularFile | FileType::Directory => {}
        _ => return Ok(()),
    }
    let file = rustix::fs::openat(
        within,
        name,
        OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
        Mode::empty(),
    )?;
    // What was opened counts, not what was seen before.
    let stat = rustix::fs::fstat(&file)?;
    let folder = match FileType::from_raw_mode(stat.st_mode) {
        FileType::Directory => true,
        // One with another name elsewhere is not the transfer's alone.
        FileType::RegularFile if stat.st_nlink == 1 => false,
        _ => return Ok(()),
    };
    if stat.st_uid != me.as_raw() {
        return Ok(());
    }
    if folder {
        for entry in Dir::read_from(&file)? {
            let entry = entry?;
            let name = entry.file_name();
            if name.to_bytes() != b"." && name.to_bytes() != b".." {
                give(file.as_fd(), name, owner, me)?;
            }
        }
    }
    match ids {
        Some((user, group)) => rustix::fs::fchown(&file, Some(user), Some(group))?,
        None => {
            let readable = if folder { 0o555 } else { 0o444 };
            let mode = Mode::from_raw_mode(stat.st_mode & 0o7777 | readable);
            rustix::fs::fchmod(&file, mode)?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::{PermissionsExt, symlink};

    use super::*;

    fn mode(p: &Path) -> u32 {
        p.metadata().unwrap().permissions().mode() & 0o777
    }

    fn private(p: &Path, mode: u32) {
        std::fs::set_permissions(p, std::fs::Permissions::from_mode(mode)).unwrap();
    }

    #[test]
    fn an_owner_is_a_user_and_a_group() {
        assert_eq!(owner("1000:1003"), Some((1000, 1003)));
        assert_eq!(owner("1000"), None);
        assert_eq!(owner("a:b"), None);
    }

    #[test]
    fn files_without_an_owner_are_readable_by_everyone_and_links_are_not_followed() {
        let dir = tempfile::tempdir().unwrap();
        let folder = dir.path().join("in");
        let outside = dir.path().join("identity.key");
        std::fs::create_dir_all(folder.join("Film/subs")).unwrap();
        std::fs::write(folder.join("Film/subs/a.srt"), "a").unwrap();
        std::fs::write(folder.join("other"), "b").unwrap();
        std::fs::write(&outside, "secret").unwrap();
        for p in ["Film/subs/a.srt", "other"] {
            private(&folder.join(p), 0o600);
        }
        private(&folder.join("Film/subs"), 0o700);
        private(&outside, 0o600);
        symlink(&outside, folder.join("Film/link")).unwrap();
        std::fs::hard_link(&outside, folder.join("Film/hard")).unwrap();
        symlink(dir.path(), folder.join("swapped")).unwrap();
        let place = Place {
            folder: folder.clone(),
            owner: None,
            mount: None,
        };
        place.hand_over(&["Film".into(), "swapped".into()]).unwrap();
        assert_eq!(mode(&folder.join("Film/subs")), 0o755);
        assert_eq!(mode(&folder.join("Film/subs/a.srt")), 0o644);
        assert_eq!(mode(&folder.join("other")), 0o600, "not this transfer's");
        assert_eq!(mode(&outside), 0o600, "reached through a link");
        assert!(place.hand_over(&["../identity.key".into()]).is_err());
    }

    #[test]
    fn a_missing_drive_or_folder_takes_no_files() {
        let dir = tempfile::tempdir().unwrap();
        let mut place = Place {
            folder: dir.path().to_path_buf(),
            owner: None,
            mount: None,
        };
        place.check().unwrap();
        // An empty mount point: a folder of the drive above it.
        let empty = dir.path().join("drive");
        std::fs::create_dir(&empty).unwrap();
        place.mount = Some(empty);
        assert!(place.check().unwrap_err().to_string().contains("drive"));
        place.mount = None;
        place.folder = dir.path().join("gone");
        assert!(place.check().is_err());
    }
}
