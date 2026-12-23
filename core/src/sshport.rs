//! "Port 22" in a tunnel means this device's ssh server, wherever it
//! listens (see `tunnel.rs`): `rss DEVICE`, and ssh through the ssh-config
//! entries, need no `-p` when sshd is on another port. When nothing answers
//! on 22, the ports sshd's own configuration names are tried; an explicit
//! other port (`rss -p 2222`) is taken as it is.

use std::path::{Path, PathBuf};

use anyhow::{Result, bail};
use tokio::net::TcpStream;

/// sshd's configuration file here.
fn config_file() -> PathBuf {
    if cfg!(windows) {
        let data = std::env::var_os("ProgramData")
            .map_or_else(|| PathBuf::from(r"C:\ProgramData"), PathBuf::from);
        data.join(r"ssh\sshd_config")
    } else {
        PathBuf::from("/etc/ssh/sshd_config")
    }
}

/// The ports sshd's configuration (`file`, and the files it includes)
/// listens on, first first: `Port N`, and `ListenAddress host:port`.
pub fn configured_ports(file: &Path) -> Vec<u16> {
    let mut out = Vec::new();
    read(file, &mut out, 0);
    out.dedup();
    out
}

fn read(file: &Path, out: &mut Vec<u16>, depth: usize) {
    if depth > 4 {
        return;
    }
    let Ok(text) = std::fs::read_to_string(file) else {
        return;
    };
    let dir = file.parent().unwrap_or(Path::new("/"));
    for line in text.lines() {
        let line = line.trim();
        if line.starts_with('#') {
            continue;
        }
        let mut words = line.split_whitespace();
        let (Some(key), Some(value)) = (words.next(), words.next()) else {
            continue;
        };
        match key.to_ascii_lowercase().as_str() {
            "port" => out.extend(value.parse::<u16>().ok()),
            "listenaddress" => {
                // host:port, [v6]:port; a bare host uses Port.
                if let Some((host, port)) = value.rsplit_once(':')
                    && (!host.contains(':') || host.ends_with(']'))
                {
                    out.extend(port.parse::<u16>().ok());
                }
            }
            "include" => {
                for pattern in std::iter::once(value).chain(words) {
                    for f in expand(dir, pattern) {
                        read(&f, out, depth + 1);
                    }
                }
            }
            // A Match block's settings are for some connections only.
            "match" => break,
            _ => {}
        }
    }
}

/// An `Include` pattern's files (relative ones are in sshd's folder), in
/// order; `*` matches within a name.
fn expand(dir: &Path, pattern: &str) -> Vec<PathBuf> {
    let path = if Path::new(pattern).is_absolute() {
        PathBuf::from(pattern)
    } else {
        dir.join(pattern)
    };
    let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
        return Vec::new();
    };
    if !name.contains('*') {
        return vec![path];
    }
    let (pre, post) = name.split_once('*').unwrap_or((name, ""));
    let mut files: Vec<PathBuf> = path
        .parent()
        .and_then(|p| std::fs::read_dir(p).ok())
        .into_iter()
        .flatten()
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| {
            p.file_name().and_then(|n| n.to_str()).is_some_and(|n| {
                n.starts_with(pre) && n.ends_with(post) && n.len() >= pre.len() + post.len()
            })
        })
        .collect();
    files.sort();
    files
}

/// Connects to this device's ssh server for a tunnel to port 22: on 22,
/// else on the ports `ports` (sshd's configuration) name. The connection
/// and the port it's on.
pub async fn connect(
    ports: &[u16],
    connect: impl AsyncFn(u16) -> Result<TcpStream>,
) -> Result<(TcpStream, u16)> {
    for p in std::iter::once(22).chain(ports.iter().copied().filter(|&p| p != 22)) {
        if let Ok(s) = connect(p).await {
            return Ok((s, p));
        }
    }
    bail!("no ssh server answers")
}

/// sshd's ports here (see [`configured_ports`]).
pub fn ports() -> Vec<u16> {
    configured_ports(&config_file())
}

/// What to say when there's no ssh server on device `name`.
pub fn none_here(name: &str) -> String {
    let how = if cfg!(target_os = "macos") {
        "turn on System Settings → General → Sharing → Remote Login"
    } else if cfg!(windows) {
        "add Settings → System → Optional features → OpenSSH Server, and start it"
    } else {
        "install and start the OpenSSH server (for example, sudo apt install openssh-server)"
    };
    format!("No ssh server is running on {name}. To start one, {how} on that device.")
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;

    #[test]
    fn reads_ports_includes_and_listen_addresses() {
        let dir = tempfile::tempdir().unwrap();
        let d = dir.path();
        std::fs::create_dir(d.join("sshd_config.d")).unwrap();
        std::fs::write(
            d.join("sshd_config"),
            "# Port 1\nInclude sshd_config.d/*.conf\nPort 2222\nListenAddress 0.0.0.0:2200\n\
             ListenAddress ::1\nMatch User x\n  Port 9\n",
        )
        .unwrap();
        std::fs::write(d.join("sshd_config.d/10-a.conf"), "port 4022\n").unwrap();
        std::fs::write(d.join("sshd_config.d/notes.txt"), "Port 7\n").unwrap();
        assert_eq!(
            configured_ports(&d.join("sshd_config")),
            vec![4022, 2222, 2200]
        );
        assert!(configured_ports(&d.join("missing")).is_empty());
    }

    #[tokio::test]
    async fn port_22_finds_sshd_where_it_is() {
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let at = l.local_addr().unwrap().port();
        // Here, "22" is closed; sshd is at `at`.
        let connect = async |p: u16| -> Result<TcpStream> {
            if p == 22 {
                bail!("closed");
            }
            Ok(TcpStream::connect(("127.0.0.1", p)).await?)
        };
        let (_, p) = super::connect(&[at], connect).await.unwrap();
        assert_eq!(p, at);
        let none = async |_p: u16| -> Result<TcpStream> { bail!("closed") };
        assert!(super::connect(&[at], none).await.is_err());
    }
}
