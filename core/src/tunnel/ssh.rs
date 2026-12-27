//! The ssh entries that reach the account's devices through tunnels
//! (`~/.ssh/remotesync.conf`).

use std::sync::atomic::Ordering;

use anyhow::{Context, Result};

use crate::Locked;
use crate::node::Node;

impl Node {
    /// This process is the app or daemon: it keeps the ssh entries (see
    /// [`Node::devices_changed`]).
    pub fn keep_ssh_entries(&self) {
        self.tunnel.keeps_ssh.store(true, Ordering::Relaxed);
    }

    /// The account's devices changed (one joined, with a key or by
    /// signing in; one left or its key was revoked; one was renamed; or
    /// the list came at start-up): the ssh entries follow, written if
    /// there are none yet. Only by the app or daemon (not one-off commands
    /// or tests), and never over a `remotesync.conf` it didn't write.
    pub(crate) fn devices_changed(&self) {
        if !self.tunnel.keeps_ssh.load(Ordering::Relaxed) || !ssh_entries_ours() {
            return;
        }
        if let Err(e) = self.write_ssh_entries(false) {
            log::info!("ssh entries: {e:#}");
        }
    }

    /// Writes `~/.ssh/remotesync.conf` (a `Host <name>.rs.internal` entry per own
    /// device, through `remotesync tunnel`) and includes it from
    /// `~/.ssh/config`; or, `print`ing, returns the entries.
    pub fn ssh_config(&self, print: bool) -> Result<String> {
        let (text, hosts, file, config) = self.write_ssh_entries(print)?;
        if print {
            return Ok(text);
        }
        Ok(match hosts.first() {
            None => {
                "No devices. Run the command again after your other devices have signed in.".into()
            }
            Some(first) => format!(
                "Wrote {} and included it from {}.\nYour devices: {}\nTo connect, run: ssh {first}",
                file.display(),
                config.display(),
                hosts.join(", ")
            ),
        })
    }

    /// The ssh entries' host names after writing them (see
    /// [`Node::ssh_config`]).
    pub fn ssh_hosts(&self) -> Result<Vec<String>> {
        Ok(self.write_ssh_entries(false)?.1)
    }

    /// The entries' text and host names; written unless `print`, with the
    /// file's path and ssh's config's.
    #[allow(clippy::type_complexity)]
    fn write_ssh_entries(
        &self,
        print: bool,
    ) -> Result<(String, Vec<String>, std::path::PathBuf, std::path::PathBuf)> {
        let exe = crate::fsutil::current_exe().context("finding this program")?;
        #[cfg(unix)]
        let exe = exe.canonicalize().unwrap_or(exe);
        // The account's devices, and collaborators' that let this one SSH
        // in (written `name.sponsor`: theirs may share a name).
        let devices: Vec<(String, String)> = {
            let cfg = self.config.locked();
            cfg.peers
                .iter()
                .filter_map(|p| match cfg.relation(&p.id) {
                    Some(crate::config::Relation::Device) => {
                        Some((p.id.clone(), host_alias(&p.name)))
                    }
                    Some(crate::config::Relation::Contact) => {
                        let lets_in = cfg.collaborator_access(&p.id).is_some_and(|a| a.ssh);
                        let sponsor = cfg.person_of(&p.id).map(|x| x.name.clone())?;
                        lets_in
                            .then(|| (p.id.clone(), device_host(&format!("{}@{sponsor}", p.name))))
                    }
                    None => None,
                })
                .collect()
        };
        let mut used = std::collections::HashSet::new();
        let mut renamed: Vec<(String, String)> = Vec::new();
        let mut text = String::from(
            "# Written by `remotesync ssh-config`: your devices, reached through RemoteSync.\n\
             # RemoteSync rewrites it when your devices change: changes made here are lost.\n",
        );
        let mut hosts = Vec::new();
        for (id, alias) in devices {
            let mut alias = alias;
            if alias.is_empty() || !used.insert(alias.clone()) {
                alias = format!("{alias}-{}", crate::identity::short_id(&id).to_lowercase());
                used.insert(alias.clone());
            }
            renamed.push((format!("{alias}.rs"), ssh_host(&alias)));
            let alias = ssh_host(&alias);
            text.push_str(&format!(
                "\nHost {alias}\n    HostKeyAlias {alias}\n    ProxyCommand \"{}\" tunnel {id} %p\n",
                exe.display()
            ));
            hosts.push(alias);
        }
        if print {
            return Ok((text, hosts, Default::default(), Default::default()));
        }
        let ssh = dirs::home_dir().context("no home directory")?.join(".ssh");
        std::fs::create_dir_all(&ssh)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&ssh, std::fs::Permissions::from_mode(0o700));
        }
        let file = ssh.join("remotesync.conf");
        // Unchanged: left alone (it's checked every minute).
        if std::fs::read_to_string(&file).ok().as_deref() != Some(text.as_str()) {
            std::fs::write(&file, &text)?;
            // Hosts once named `<name>.rs`: the keys ssh trusted for them
            // go on to the new names, so nobody's asked again.
            for (old, new) in &renamed {
                carry_known_host(old, new);
            }
        }
        // Included first: an Include after a Host line only applies inside it.
        let config = ssh.join("config");
        let current = std::fs::read_to_string(&config).unwrap_or_default();
        let line = "Include remotesync.conf";
        if !current.lines().any(|l| l.trim() == line) {
            std::fs::write(&config, format!("{line}\n\n{current}"))?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let _ = std::fs::set_permissions(&config, std::fs::Permissions::from_mode(0o600));
            }
        }
        Ok((text, hosts, file, config))
    }
}

/// Whether `~/.ssh/remotesync.conf` may be written: there's none, or it's
/// one RemoteSync wrote.
fn ssh_entries_ours() -> bool {
    let Some(file) = dirs::home_dir().map(|h| h.join(".ssh").join("remotesync.conf")) else {
        return false;
    };
    match std::fs::read_to_string(&file) {
        Ok(t) => t.starts_with("# Written by `remotesync ssh-config`"),
        Err(e) => e.kind() == std::io::ErrorKind::NotFound,
    }
}

/// Copies `old`'s entries in ~/.ssh/known_hosts to `new`, unless `new`
/// has some already (best effort: ssh-keygen finds them, hashed or not).
fn carry_known_host(old: &str, new: &str) {
    let found = |host: &str| -> Vec<String> {
        std::process::Command::new("ssh-keygen")
            .args(["-F", host])
            .output()
            .ok()
            .filter(|o| o.status.success())
            .map(|o| {
                String::from_utf8_lossy(&o.stdout)
                    .lines()
                    .filter(|l| !l.starts_with('#') && !l.trim().is_empty())
                    .map(String::from)
                    .collect()
            })
            .unwrap_or_default()
    };
    if !found(new).is_empty() {
        return;
    }
    let lines: Vec<String> = found(old)
        .iter()
        .filter_map(|l| {
            // HOST KEYTYPE KEY [comment]
            let mut f = l.split_whitespace();
            let (_, kind, key) = (f.next()?, f.next()?, f.next()?);
            Some(format!("{new} {kind} {key}\n"))
        })
        .collect();
    if lines.is_empty() {
        return;
    }
    let Some(file) = dirs::home_dir().map(|h| h.join(".ssh").join("known_hosts")) else {
        return;
    };
    let mut text = std::fs::read_to_string(&file).unwrap_or_default();
    if !text.is_empty() && !text.ends_with('\n') {
        text.push('\n');
    }
    text.extend(lines);
    if std::fs::write(&file, text).is_ok() {
        log::info!("ssh: {old}'s known host key now also for {new}");
    }
}

/// The ssh host name for a device's alias: under `.internal`, which ICANN
/// keeps for private use, so it can't be a real host.
pub fn ssh_host(alias: &str) -> String {
    format!("{alias}.rs.internal")
}

/// A device's name as an ssh host name: lowercase letters, digits and
/// dashes.
pub fn host_alias(name: &str) -> String {
    remotesync_coord::names::alias(name)
}

/// The host label for a device as written: `name`, or a collaborator's
/// `name@sponsor` as `name.sponsor`.
pub fn device_host(device: &str) -> String {
    match remotesync_coord::names::split(device) {
        Some((n, s)) => format!("{}.{}", host_alias(n), host_alias(s)),
        None => host_alias(device),
    }
}
