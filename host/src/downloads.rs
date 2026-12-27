//! `remotesync host downloads`: where this host device's received files go,
//! and whose they are.
//!
//! The node runs as a system user in a unit that may write to its own
//! folder only. This writes an addition to the unit ([`DROP_IN`]) that lets
//! it write to the chosen folder too, names the folder and the owner in its
//! environment (see `remotesync_core::received`), and, for an owner, gives
//! it `CAP_CHOWN`, which reaches no further than the folders it may write
//! to.

use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Context, Result, bail};
use remotesync_core::received;

use crate::{HOME, USER, account};

const DROP_IN: &str = "/etc/systemd/system/remotesync-host.service.d/downloads.conf";
const UNIT: &str = "remotesync-host.service";
/// Where the unit puts them without the addition.
const DEFAULT: &str = "/srv/remotesync";

const USAGE: &str = "\
usage: sudo remotesync host downloads                       Shows the folder and the owner of received files
       sudo remotesync host downloads <folder> [--owner <user>[:<group>]]
       sudo remotesync host downloads --default             Restores /srv/remotesync

Without --owner, received files belong to the owner of the folder.";

/// Folders of the system's: neither they, nor what is in them, nor a folder
/// that holds one.
const SYSTEM: [&str; 13] = [
    "/bin", "/boot", "/dev", "/etc", "/lib", "/proc", "/root", "/sbin", "/sys", "/tmp", "/usr",
    "/var/tmp", HOME,
];

/// Groups that amount to an administrator: the node joins none of them.
const POWERFUL: [&str; 9] = [
    "root",
    "adm",
    "disk",
    "docker",
    "incus-admin",
    "libvirt",
    "lxd",
    "shadow",
    "sudo",
];

enum Asked {
    Show,
    Default,
    Set {
        folder: PathBuf,
        owner: Option<String>,
    },
}

fn parse(args: &[std::ffi::OsString]) -> Result<Asked> {
    let (mut folder, mut owner, mut default) = (None, None, false);
    let mut args = args.iter();
    while let Some(a) = args.next() {
        match a.to_str() {
            Some("--owner") => {
                let name = args.next().and_then(|o| o.to_str());
                owner = Some(name.context("--owner requires a user")?.to_string());
            }
            Some("--default") => default = true,
            Some(o) if o.starts_with('-') => bail!("{USAGE}"),
            Some(f) if folder.is_none() => folder = Some(PathBuf::from(f)),
            _ => bail!("{USAGE}"),
        }
    }
    match (folder, owner, default) {
        (None, None, false) => Ok(Asked::Show),
        (None, None, true) => Ok(Asked::Default),
        (Some(folder), owner, false) => Ok(Asked::Set { folder, owner }),
        _ => bail!("{USAGE}"),
    }
}

pub fn run(args: &[std::ffi::OsString]) -> Result<()> {
    match parse(args)? {
        Asked::Show => {
            let text = std::fs::read_to_string(DROP_IN).unwrap_or_default();
            show(&current(&text));
            Ok(())
        }
        Asked::Default => {
            leave(None);
            match std::fs::remove_file(DROP_IN) {
                Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
                    return Err(e).context(DROP_IN);
                }
                _ => {}
            }
            restart()?;
            show(&current(""));
            Ok(())
        }
        Asked::Set { folder, owner } => set(&folder, owner.as_deref()),
    }
}

/// The folder and the owner the addition `text` names.
fn current(text: &str) -> (PathBuf, Option<(u32, u32)>) {
    let value = |name: &str| {
        text.lines().find_map(|l| {
            l.strip_prefix(&format!("Environment=\"{name}="))?
                .strip_suffix('"')
        })
    };
    (
        value(received::FOLDER).unwrap_or(DEFAULT).into(),
        value(received::OWNER).and_then(received::owner),
    )
}

fn show((folder, owner): &(PathBuf, Option<(u32, u32)>)) {
    println!("Folder for received files: {}", folder.display());
    match owner {
        // The group only where it was chosen: some drives give every file
        // theirs.
        Some((user, group)) => {
            let (user, group) = (user_name(*user), group_name(*group));
            match user == group {
                true => println!("Owner of received files: {user}"),
                false => println!("Owner of received files: {user} (group: {group})"),
            }
        }
        None => println!("Access to received files: every user of this computer (read-only)"),
    }
}

/// Whether received files may go to `folder` (an absolute path without
/// links).
fn allowed(folder: &Path) -> Result<()> {
    let text = folder.to_str().context("the folder's name is not UTF-8")?;
    // What the unit's syntax gives a meaning.
    if text
        .chars()
        .any(|c| c.is_control() || matches!(c, '"' | '\\' | '%' | ':' | '$'))
    {
        bail!("the folder's path contains a character that systemd units do not support");
    }
    let run = folder.starts_with("/run") && !folder.starts_with("/run/media");
    if run
        || folder == Path::new("/home")
        || SYSTEM
            .iter()
            .any(|s| folder.starts_with(s) || Path::new(s).starts_with(folder))
    {
        bail!("{text} is a system folder, which cannot hold received files");
    }
    Ok(())
}

/// How the node comes to write to the folder.
#[derive(Debug, PartialEq, Eq)]
enum Access {
    Already,
    Group(u32),
    Acl,
}

fn access(mode: u32, owner: u32, group: u32, me: u32, powerful: bool) -> Access {
    if (owner == me && mode & 0o300 == 0o300) || mode & 0o003 == 0o003 {
        Access::Already
    } else if mode & 0o030 == 0o030 && !powerful {
        Access::Group(group)
    } else {
        Access::Acl
    }
}

/// The addition to the unit.
fn drop_in(place: &received::Place, group: Option<u32>) -> String {
    let folder = place.folder.display();
    let mut t = format!(
        "# Written by `remotesync host downloads`.\n[Service]\n\
         Environment=\"{}={folder}\"\n",
        received::FOLDER
    );
    if let Some((user, group)) = place.owner {
        t += &format!(
            "Environment=\"{}={user}:{group}\"\nAmbientCapabilities=CAP_CHOWN\n",
            received::OWNER
        );
    }
    if let Some(m) = &place.mount {
        t += &format!("Environment=\"{}={}\"\n", received::MOUNT, m.display());
    }
    if let Some(g) = group {
        t += &format!("SupplementaryGroups={g}\n");
    }
    // The unit hides every home: of them, it sees this folder alone.
    if place.folder.starts_with("/home") {
        t += &format!("ProtectHome=tmpfs\nBindPaths=\"-{folder}\"\n");
    }
    t += &format!("ReadWritePaths=\"-{folder}\"\n");
    t
}

fn set(folder: &Path, owner: Option<&str>) -> Result<()> {
    let folder = folder
        .canonicalize()
        .with_context(|| format!("{}", folder.display()))?;
    allowed(&folder)?;
    let meta = folder.metadata()?;
    if !meta.is_dir() {
        bail!("{} is not a folder", folder.display());
    }
    let (me, my_group) = account(USER).with_context(|| {
        format!("the user {USER}, which the remotesync-host package creates, does not exist")
    })?;
    let owner = match owner {
        Some(o) => Some(named(o)?),
        // The system's own, or the node's: everyone reads them instead.
        None if meta.uid() == 0 || meta.uid() == me => None,
        None => Some((meta.uid(), meta.gid())),
    };
    let powerful = POWERFUL.contains(&group_name(meta.gid()).as_str());
    let access = access(
        meta.permissions().mode(),
        meta.uid(),
        meta.gid(),
        me,
        powerful,
    );
    if access == Access::Acl {
        let done = Command::new("setfacl")
            .args(["-m", &format!("u:{USER}:rwx"), "--"])
            .arg(&folder)
            .output()
            .context("setfacl (the package acl)")?;
        if !done.status.success() {
            bail!(
                "access to {} cannot be granted to the user {USER}: {}",
                folder.display(),
                String::from_utf8_lossy(&done.stderr).trim()
            );
        }
    }
    let group = match access {
        Access::Group(g) => Some(g),
        _ => None,
    };
    // Under /home, the unit makes the folders above it.
    if !folder.starts_with("/home") {
        let groups = group.map_or("--clear-groups".to_string(), |g| format!("--groups={g}"));
        let writes = Command::new("setpriv")
            .args([
                format!("--reuid={me}"),
                format!("--regid={my_group}"),
                groups,
            ])
            .args(["test", "-w"])
            .arg(&folder)
            .status()
            .context("setpriv")?;
        if !writes.success() {
            bail!(
                "the user {USER} cannot access {}: a parent folder denies access to other users",
                folder.display()
            );
        }
    }
    leave(Some(&folder));
    let place = received::Place {
        mount: received::mount_of(&folder)?,
        folder,
        owner,
    };
    let file = Path::new(DROP_IN);
    if let Some(dir) = file.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let new = file.with_extension("new");
    std::fs::write(&new, drop_in(&place, group))?;
    std::fs::set_permissions(&new, std::fs::Permissions::from_mode(0o644))?;
    std::fs::rename(&new, file)?;
    restart()?;
    show(&(place.folder, place.owner));
    Ok(())
}

/// Takes the node's access to the folder set before away, unless it is
/// `next`.
fn leave(next: Option<&Path>) {
    let text = std::fs::read_to_string(DROP_IN).unwrap_or_default();
    let (before, _) = current(&text);
    if !text.is_empty() && Some(before.as_path()) != next {
        // Fails where no access was given this way: nothing to take away.
        let _ = Command::new("setfacl")
            .args(["-x", &format!("u:{USER}"), "--"])
            .arg(before)
            .output();
    }
}

/// The unit again, with its addition. One request to systemd, which finishes
/// it even if this command came through the connection that it ends.
fn restart() -> Result<()> {
    for args in [&["daemon-reload"][..], &["try-restart", UNIT][..]] {
        let done = Command::new("systemctl").args(args).status()?;
        if !done.success() {
            bail!("systemctl {} failed", args.join(" "));
        }
    }
    Ok(())
}

/// `<user>[:<group>]` as IDs; without a group, the user's own.
fn named(owner: &str) -> Result<(u32, u32)> {
    let (user, group) = match owner.split_once(':') {
        Some((u, g)) => (u, Some(g)),
        None => (owner, None),
    };
    let (uid, gid) = account(user)
        .with_context(|| format!("the user {user} does not exist on this computer"))?;
    let gid = match group {
        Some(g) => {
            group_id(g).with_context(|| format!("the group {g} does not exist on this computer"))?
        }
        None => gid,
    };
    Ok((uid, gid))
}

fn group_id(name: &str) -> Option<u32> {
    let name = std::ffi::CString::new(name).ok()?;
    // libc: NSS lookups; rustix provides no user database access.
    // SAFETY: null or a valid entry, read before any other call into the
    // group database (this program has one thread here).
    unsafe { libc::getgrnam(name.as_ptr()).as_ref() }.map(|g| g.gr_gid)
}

fn user_name(uid: u32) -> String {
    // SAFETY: as in `group_id`; the name is a C string of the entry's.
    unsafe {
        libc::getpwuid(uid).as_ref().map(|p| {
            std::ffi::CStr::from_ptr(p.pw_name)
                .to_string_lossy()
                .into_owned()
        })
    }
    .unwrap_or_else(|| uid.to_string())
}

fn group_name(gid: u32) -> String {
    // SAFETY: as in `user_name`.
    unsafe {
        libc::getgrgid(gid).as_ref().map(|g| {
            std::ffi::CStr::from_ptr(g.gr_name)
                .to_string_lossy()
                .into_owned()
        })
    }
    .unwrap_or_else(|| gid.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn folders_of_the_system_are_refused() {
        for bad in [
            "/",
            "/var",
            "/var/lib",
            "/etc/x",
            "/home",
            "/run/user/1",
            HOME,
            "/usr/share",
            "/mnt/a\"b",
            "/mnt/50%",
            "/mnt/a:b",
            "/mnt/a\nUser=root",
        ] {
            assert!(allowed(Path::new(bad)).is_err(), "{bad}");
        }
        for good in [
            "/srv/remotesync",
            "/home/ann/Downloads",
            "/media/a/My Films",
            "/run/media/ann/usb",
        ] {
            allowed(Path::new(good)).unwrap();
        }
    }

    #[test]
    fn the_node_joins_a_group_only_where_that_suffices() {
        // Jellyfin's drives: their group writes.
        assert_eq!(access(0o774, 1000, 1003, 127, false), Access::Group(1003));
        assert_eq!(access(0o774, 1000, 984, 127, true), Access::Acl);
        assert_eq!(access(0o755, 1000, 1000, 127, false), Access::Acl);
        assert_eq!(access(0o755, 127, 128, 127, false), Access::Already);
        assert_eq!(access(0o777, 0, 0, 127, true), Access::Already);
    }

    #[test]
    fn the_unit_says_what_was_set() {
        let place = received::Place {
            folder: "/home/ann/My Films".into(),
            owner: Some((1000, 1003)),
            mount: Some("/home".into()),
        };
        let text = drop_in(&place, Some(1003));
        assert_eq!(current(&text), (place.folder, place.owner));
        assert!(text.contains("BindPaths=\"-/home/ann/My Films\""));
        assert_eq!(current(""), (DEFAULT.into(), None));
    }
}
