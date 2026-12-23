//! `rss copy-id`: what it runs on the other device, over ssh.
//!
//! Like ssh-copy-id, it logs in with ssh first (the other device's sshd
//! decides: a password, or a key it already takes), and only then adds the
//! key. RemoteSync carries the connection; it never adds a key by itself.
//! The key goes on ssh's stdin.
//!
//! - macOS and Linux: `sh` appends it to `~/.ssh/authorized_keys`, once,
//!   with `~/.ssh` 0700 and the file 0600.
//! - Windows: PowerShell. An administrator's keys go where Windows' sshd
//!   reads them, `C:\ProgramData\ssh\administrators_authorized_keys`, with
//!   the permissions it requires (an administrator's ssh session is
//!   elevated); anyone else's to `~\.ssh\authorized_keys`.
//!
//! The key must be one plain public key line: no options such as
//! `command=`, which would change what the key may do.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use base64::Engine;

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

/// `line` as one plain public key, `TYPE BASE64 [comment]`, trimmed.
pub fn parse_key(line: &str) -> Result<String> {
    let line = line.trim();
    if line.contains(['\n', '\r']) || line.len() > MAX {
        bail!("not a single public key line");
    }
    let mut parts = line.split_whitespace();
    let (Some(kind), Some(data)) = (parts.next(), parts.next()) else {
        bail!("not a public key (TYPE KEY [comment])");
    };
    if !TYPES.contains(&kind) {
        bail!("not a public key type that ssh accepts: {kind}");
    }
    if data.len() < 16
        || !data
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "+/=".contains(c))
    {
        bail!("the key's data is not base64");
    }
    Ok(line.to_string())
}

/// The public key to send: `file`, or the first of `~/.ssh/id_ed25519.pub`,
/// `id_ecdsa.pub` and `id_rsa.pub`.
pub fn read_key(file: Option<&Path>) -> Result<String> {
    let file: PathBuf = match file {
        Some(f) => f.to_path_buf(),
        None => {
            let ssh = dirs::home_dir().context("no home folder")?.join(".ssh");
            ["id_ed25519.pub", "id_ecdsa.pub", "id_rsa.pub"]
                .iter()
                .map(|f| ssh.join(f))
                .find(|p| p.is_file())
                .context(
                    "no ~/.ssh/id_ed25519.pub: create one with ssh-keygen -t ed25519, or give -i FILE",
                )?
        }
    };
    let text =
        std::fs::read_to_string(&file).with_context(|| format!("reading {}", file.display()))?;
    parse_key(&text).with_context(|| file.display().to_string())
}

/// For macOS and Linux. Run by the user's login shell, so only `exec sh
/// -c '…'` there (and no `!`, for csh).
pub const UNIX: &str = r#"exec sh -c 'umask 077; d="$HOME/.ssh"; f="$d/authorized_keys"; mkdir -p "$d" && chmod 700 "$d" && touch "$f" && chmod 600 "$f" || exit 1; read -r k || exit 1; id=$(printf "%s" "$k" | cut -d" " -f1,2); if grep -qF "$id" "$f"; then echo "The key is already in $f"; exit 0; fi; if [ -s "$f" ] && [ -n "$(tail -c1 "$f")" ]; then echo >> "$f"; fi; printf "%s\n" "$k" >> "$f" || exit 1; command -v restorecon >/dev/null 2>&1 && restorecon -F "$d" "$f" >/dev/null 2>&1; echo "Added the key to $f"'"#;

/// For Windows: a command for cmd.exe or PowerShell (whichever is sshd's
/// shell).
pub fn windows() -> String {
    let utf16: Vec<u8> = WINDOWS.encode_utf16().flat_map(u16::to_le_bytes).collect();
    format!(
        "powershell -NoProfile -NonInteractive -EncodedCommand {}",
        base64::engine::general_purpose::STANDARD.encode(utf16)
    )
}

const WINDOWS: &str = r#"$ErrorActionPreference = 'Stop'
$ProgressPreference = 'SilentlyContinue'
$k = [Console]::In.ReadLine()
if (-not $k) { 'No key came'; exit 1 }
$k = $k.Trim()
$id = (($k -split ' ')[0..1]) -join ' '
$me = [Security.Principal.WindowsPrincipal][Security.Principal.WindowsIdentity]::GetCurrent()
$elevated = $me.IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)
$inAdmins = [bool]((whoami /groups) -match 'S-1-5-32-544')
$conf = Join-Path $env:ProgramData 'ssh\sshd_config'
$adminFile = (Test-Path $conf) -and (Select-String -Path $conf -Pattern '^\s*Match\s+Group\s+administrators' -Quiet)
if ($inAdmins -and $adminFile) {
  $f = Join-Path $env:ProgramData 'ssh\administrators_authorized_keys'
  if (-not $elevated) { "This user is an administrator. The Windows sshd reads the keys of administrators from $f, which this ssh session (not elevated) cannot change."; exit 1 }
} else {
  $d = Join-Path $HOME '.ssh'
  New-Item -ItemType Directory -Force -Path $d | Out-Null
  $f = Join-Path $d 'authorized_keys'
}
$text = if (Test-Path $f) { [IO.File]::ReadAllText($f) } else { '' }
if ($text.Contains($id)) { "The key is already in $f"; exit 0 }
$add = $k + "`n"
if ($text.Length -gt 0 -and -not $text.EndsWith("`n")) { $add = "`n" + $add }
[IO.File]::AppendAllText($f, $add)
if ($inAdmins -and $adminFile) {
  icacls.exe $f /inheritance:r /grant '*S-1-5-18:F' /grant '*S-1-5-32-544:F' | Out-Null
  if ($LASTEXITCODE -ne 0) { "Added the key, but could not set the permissions sshd requires on $f"; exit 1 }
}
"Added the key to $f"
"#;

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;

    const KEY: &str = "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIGk6bZ9xr2vT0n5qO1uY me@laptop";

    #[test]
    fn only_plain_keys() {
        assert_eq!(parse_key(&format!("{KEY}\n")).unwrap(), KEY);
        assert!(parse_key(&format!("command=\"rm -rf /\" {KEY}")).is_err());
        assert!(parse_key("ssh-ed25519 not*base64*at*all").is_err());
        assert!(parse_key(&format!("{KEY}\nssh-rsa AAAAB3NzaC1yc2EAAAADAQABAAABAQ")).is_err());
        assert!(parse_key("").is_err());
    }

    #[cfg(unix)]
    #[test]
    fn the_unix_command_adds_once() {
        use std::os::unix::fs::PermissionsExt;
        let home = tempfile::tempdir().unwrap();
        let ssh = home.path().join(".ssh");
        std::fs::create_dir(&ssh).unwrap();
        // An existing file without its last newline.
        std::fs::write(
            ssh.join("authorized_keys"),
            "ssh-rsa AAAAB3NzaC1yc2EAAAADAQAB old",
        )
        .unwrap();
        let run = |key: &str| {
            use std::io::Write;
            let mut child = std::process::Command::new("sh")
                .args(["-c", UNIX])
                .env("HOME", home.path())
                .stdin(std::process::Stdio::piped())
                .stdout(std::process::Stdio::piped())
                .spawn()
                .unwrap();
            writeln!(child.stdin.take().unwrap(), "{key}").unwrap();
            let out = child.wait_with_output().unwrap();
            assert!(out.status.success());
            String::from_utf8(out.stdout).unwrap()
        };
        assert!(run(KEY).starts_with("Added"));
        assert!(run(&KEY.replace("me@laptop", "other comment")).starts_with("The key is already"));
        let text = std::fs::read_to_string(ssh.join("authorized_keys")).unwrap();
        assert_eq!(
            text,
            format!("ssh-rsa AAAAB3NzaC1yc2EAAAADAQAB old\n{KEY}\n")
        );
        let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&ssh), 0o700);
        assert_eq!(mode(&ssh.join("authorized_keys")), 0o600);
    }

    #[test]
    fn the_windows_command_fits_cmd() {
        // cmd.exe takes 8191 characters.
        assert!(windows().len() < 8191, "{}", windows().len());
    }
}
