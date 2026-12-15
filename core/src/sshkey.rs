//! `rss copy-id DEVICE`: puts an ssh public key in your `authorized_keys`
//! on one of your own devices, over RemoteSync (ssh-copy-id needs a way in
//! first, and doesn't work towards Windows).
//!
//! Only the account's own devices may (as for tunnels), and only while that
//! device allows tunnels (without them, ssh through RemoteSync can't reach
//! it anyway). The key must be one plain public key line: no options such
//! as `command=`, which would change what the key may do.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{Result, bail};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};

use crate::Locked;
use crate::node::Node;
use crate::service::{Flow, Who};

pub const SERVICE: &str = "remotesync.sshkey/1";
/// Longest key line accepted (RSA 16384 is about 2.8 KB).
const MAX: usize = 8 << 10;

const TYPES: &[&str] = &[
    "ssh-ed25519",
    "ssh-rsa",
    "ecdsa-sha2-nistp256",
    "ecdsa-sha2-nistp384",
    "ecdsa-sha2-nistp521",
    "sk-ssh-ed25519@openssh.com",
    "sk-ecdsa-sha2-nistp256@openssh.com",
];

/// The key's type and data (what identifies it), if `line` is one plain
/// public key: `TYPE BASE64 [comment]`.
pub fn parse_key(line: &str) -> Result<(String, String)> {
    let line = line.trim();
    if line.contains('\n') || line.contains('\r') || line.len() > MAX {
        bail!("not a single public key line");
    }
    let mut parts = line.split_whitespace();
    let (Some(kind), Some(data)) = (parts.next(), parts.next()) else {
        bail!("not a public key (TYPE KEY [comment])");
    };
    if !TYPES.contains(&kind) {
        bail!("not a public key type ssh takes plainly: {kind}");
    }
    if data.len() < 16
        || !data
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "+/=".contains(c))
    {
        bail!("the key's data isn't base64");
    }
    Ok((kind.to_string(), data.to_string()))
}

/// This user's `authorized_keys`.
fn authorized_keys() -> Result<PathBuf> {
    let Some(home) = dirs::home_dir() else {
        bail!("no home folder");
    };
    Ok(home.join(".ssh").join("authorized_keys"))
}

/// Adds `line` to `file` unless that key is there already. What happened.
pub fn add_key(file: &Path, line: &str) -> Result<String> {
    let (kind, data) = parse_key(line)?;
    let existing = std::fs::read_to_string(file).unwrap_or_default();
    let present = existing.lines().any(|l| {
        let mut p = l.split_whitespace();
        // Options may come first in lines others wrote: look for the pair.
        let words: Vec<&str> = p.by_ref().collect();
        words.windows(2).any(|w| w[0] == kind && w[1] == data)
    });
    if present {
        return Ok(format!("The key is already in {}", file.display()));
    }
    if let Some(dir) = file.parent() {
        std::fs::create_dir_all(dir)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))?;
        }
    }
    let mut text = existing;
    if !text.is_empty() && !text.ends_with('\n') {
        text.push('\n');
    }
    text.push_str(line.trim());
    text.push('\n');
    std::fs::write(file, text)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(file, std::fs::Permissions::from_mode(0o600))?;
    }
    Ok(format!("Added the key to {}", file.display()))
}

/// Windows' ssh server reads administrators' keys from one shared file.
#[cfg(windows)]
pub const ADMIN_FILE: &str = r"C:\ProgramData\ssh\administrators_authorized_keys";

/// Whether Windows' ssh server reads administrators' keys from
/// [`ADMIN_FILE`] (its default `Match Group administrators` block).
#[cfg(windows)]
fn sshd_uses_admin_file() -> bool {
    match std::fs::read_to_string(r"C:\ProgramData\ssh\sshd_config") {
        Ok(cfg) => cfg.lines().any(|l| {
            l.trim()
                .to_lowercase()
                .starts_with("match group administrators")
        }),
        // Unreadable: assume the default.
        Err(_) => true,
    }
}

/// The key, for this user's logins by ssh: their `authorized_keys`, and on
/// Windows, for an administrator, the shared file the ssh server reads for
/// them instead (which the RemoteSync service writes, if it's there).
fn add_for_ssh(line: &str) -> Result<String> {
    let done = add_key(&authorized_keys()?, line)?;
    #[cfg(windows)]
    if crate::winservice::i_am_admin() && sshd_uses_admin_file() {
        return Ok(match crate::winservice::add_admin_key_via_service(line) {
            Ok(more) => format!("{done}, and {more}"),
            Err(e) => format!(
                "{done}. But this account is an administrator, and Windows' ssh server reads \
                 their keys from {ADMIN_FILE}, which only an administrator can change ({e:#}): \
                 turn on Keep running when signed out there (RemoteSync then adds it), or add the \
                 key to that file as an administrator"
            ),
        });
    }
    Ok(done)
}

impl Node {
    /// Takes keys from the account's other devices (see the module).
    pub fn start_ssh_keys(self: &Arc<Self>) {
        let me = Arc::downgrade(self);
        self.register_service(SERVICE, Flow::Any, Who::Own, move |conn| {
            let me = me.clone();
            async move {
                let Some(node) = me.upgrade() else { return };
                let mut stream = conn.stream;
                let mut line = String::new();
                let read = BufReader::new((&mut stream).take(MAX as u64 + 2))
                    .read_line(&mut line)
                    .await;
                let answer = match read {
                    Err(e) => format!("error: {e}"),
                    Ok(_) if !node.config.locked().tunnel.allow => {
                        "error: Tunnels are off there, so ssh through RemoteSync can't reach it: turn them on first".to_string()
                    }
                    Ok(_) => match add_for_ssh(&line) {
                        Ok(done) => {
                            node.log(format!("ssh: {} added a key ({})", conn.peer_name, line.split_whitespace().nth(2).unwrap_or("no comment")));
                            format!("ok: {done}")
                        }
                        Err(e) => format!("error: {e:#}"),
                    },
                };
                let _ = stream.write_all(format!("{answer}\n").as_bytes()).await;
                stream.finish().await;
            }
        });
    }

    /// Puts the public key `line` in `device`'s `authorized_keys`.
    pub async fn copy_ssh_key(&self, device: &str, line: &str) -> Result<String> {
        parse_key(line)?;
        let mut stream = match self.open_service(device, SERVICE, Flow::Any).await {
            Ok(s) => s,
            Err(e) => {
                if let Some(r) = e.downcast_ref::<crate::service::Rejected>()
                    && r.0.starts_with("no service")
                {
                    bail!("Too old: update RemoteSync there");
                }
                return Err(e);
            }
        };
        stream
            .write_all(format!("{}\n", line.trim()).as_bytes())
            .await?;
        let mut answer = String::new();
        BufReader::new(&mut stream).read_line(&mut answer).await?;
        match answer.trim().split_once(": ") {
            Some(("ok", done)) => Ok(done.to_string()),
            Some(("error", e)) => bail!("{e}"),
            _ => bail!("no answer (is RemoteSync there up to date?)"),
        }
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;

    const KEY: &str = "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIGk6bZ9xr2vT0n5qO1uY me@laptop";

    #[test]
    fn only_plain_keys() {
        assert!(parse_key(KEY).is_ok());
        assert!(parse_key(&format!("command=\"rm -rf /\" {KEY}")).is_err());
        assert!(parse_key("ssh-ed25519 not*base64*at*all").is_err());
        assert!(parse_key(&format!("{KEY}\nssh-rsa AAAAB3NzaC1yc2EAAAADAQABAAABAQ")).is_err());
        assert!(parse_key("").is_err());
    }

    #[test]
    fn adds_once_with_tight_permissions() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join(".ssh").join("authorized_keys");
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(&file, "ssh-rsa AAAAB3NzaC1yc2EAAAADAQABAAAB other").unwrap();
        assert!(add_key(&file, KEY).unwrap().starts_with("Added"));
        assert!(
            add_key(&file, &format!("{KEY} again"))
                .unwrap()
                .contains("already")
        );
        let text = std::fs::read_to_string(&file).unwrap();
        assert_eq!(text.lines().count(), 2, "{text}");
        assert!(text.starts_with("ssh-rsa") && text.ends_with("me@laptop\n"));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode(&file), 0o600);
            assert_eq!(mode(file.parent().unwrap()), 0o700);
        }
    }
}
