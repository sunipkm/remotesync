//! Server updates from the project's releases (the `releases` repository):
//! a daily check, shown on the admin screen and in the log, and
//! `sudo remotesync-server update`, which installs the release's .deb for
//! this machine.
//!
//! The server is released on its own, under `server-v<version>` tags (the
//! apps use `v<version>`). Such a release is never GitHub's "latest" (that's
//! the apps'), so the newest one is found in the list of releases. It
//! carries `server.json`, listing its packages under `server-linux-<arch>`,
//! each signed with the project's updater key (as for the apps). Nothing is
//! installed unless its signature matches the public key built in here, and
//! it's bound to the version announced, so an old release can't be passed
//! off as a new one.

use remotesync_net::Locked;
use std::collections::HashMap;
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use base64::Engine;
use serde::Deserialize;

/// The updater key's public half (also in the app's tauri.conf.json).
pub const PUBLIC_KEY: &str = include_str!("../../packaging/updater-key.pub");
const CURRENT: &str = crate::VERSION;
const CHECK_EVERY: Duration = Duration::from_secs(24 * 3600);
/// Larger than any server package.
const MAX_DOWNLOAD: usize = 200 << 20;

#[derive(Debug, Deserialize)]
struct Manifest {
    version: String,
    #[serde(default)]
    notes: Option<String>,
    platforms: HashMap<String, Platform>,
}

#[derive(Debug, Deserialize)]
struct Platform {
    url: String,
    signature: String,
}

/// A newer server release for this machine.
#[derive(Debug)]
pub struct Offer {
    pub version: String,
    pub notes: Option<String>,
    url: String,
    signature: String,
}

/// This machine's entry in `server.json`.
pub fn platform_key() -> Option<&'static str> {
    match std::env::consts::ARCH {
        "x86_64" => Some("server-linux-x86_64"),
        "aarch64" => Some("server-linux-aarch64"),
        _ => None,
    }
}

fn newer(latest: &str, current: &str) -> bool {
    match (
        semver::Version::parse(latest),
        semver::Version::parse(current),
    ) {
        (Ok(l), Ok(c)) => l > c,
        _ => false,
    }
}

fn http() -> Result<reqwest::Client> {
    Ok(reqwest::Client::builder()
        .user_agent(concat!("remotesync-server/", env!("REMOTESYNC_VERSION")))
        .timeout(Duration::from_secs(120))
        .build()?)
}

/// One entry of GitHub's list of releases.
#[derive(Debug, Deserialize)]
struct Release {
    tag_name: String,
    #[serde(default)]
    draft: bool,
    #[serde(default)]
    prerelease: bool,
}

/// The tag of the newest published server release (`server-v<semver>`;
/// not drafts or pre-releases).
fn newest_server_tag(releases: &[Release]) -> Option<&str> {
    releases
        .iter()
        .filter(|r| !r.draft && !r.prerelease)
        .filter_map(|r| {
            let v = semver::Version::parse(r.tag_name.strip_prefix("server-v")?).ok()?;
            Some((v, r.tag_name.as_str()))
        })
        .max_by(|a, b| a.0.cmp(&b.0))
        .map(|(_, tag)| tag)
}

/// The newest server release, if it's newer than this server and has a
/// package for this machine.
pub async fn latest(repo: &str) -> Result<Option<Offer>> {
    let list = format!("https://api.github.com/repos/{repo}/releases?per_page=100");
    let releases: Vec<Release> = http()?
        .get(&list)
        .header("Accept", "application/vnd.github+json")
        .send()
        .await?
        .error_for_status()
        .with_context(|| format!("listing the releases of {repo}"))?
        .json()
        .await?;
    let Some(tag) = newest_server_tag(&releases) else {
        return Ok(None);
    };
    let url = format!("https://github.com/{repo}/releases/download/{tag}/server.json");
    let m: Manifest = http()?
        .get(&url)
        .send()
        .await?
        .error_for_status()
        .with_context(|| format!("no release manifest at {url}"))?
        .json()
        .await?;
    if !newer(&m.version, CURRENT) {
        return Ok(None);
    }
    let key = platform_key().ok_or_else(|| anyhow!("no server builds for this architecture"))?;
    let p = m
        .platforms
        .get(key)
        .ok_or_else(|| anyhow!("release {} has no {key} package", m.version))?;
    Ok(Some(Offer {
        version: m.version.clone(),
        notes: m.notes.filter(|n| !n.trim().is_empty()),
        url: p.url.clone(),
        signature: p.signature.clone(),
    }))
}

/// Checks `data` against `signature` (as the release job makes it: base64
/// of a minisign signature) with the updater key `public_key`, and that the
/// signature names `version`.
pub fn verify(public_key: &str, data: &[u8], signature: &str, version: &str) -> Result<()> {
    let b64 = base64::engine::general_purpose::STANDARD;
    let text = |s: &str| -> Result<String> { Ok(String::from_utf8(b64.decode(s.trim())?)?) };
    let pk = minisign_verify::PublicKey::decode(&text(public_key)?)
        .map_err(|e| anyhow!("updater key: {e}"))?;
    let sig = minisign_verify::Signature::decode(&text(signature)?)
        .map_err(|e| anyhow!("signature: {e}"))?;
    pk.verify(data, &sig, false)
        .map_err(|_| anyhow!("the package is not signed with the updater key"))?;
    let signed = sig
        .trusted_comment()
        .split_whitespace()
        .find_map(|f| f.strip_prefix("version:"));
    if signed != Some(version) {
        bail!(
            "the package is signed as version {}, not {version}",
            signed.unwrap_or("?")
        );
    }
    Ok(())
}

/// Checks daily and keeps what's on offer for the admin screen; says so in
/// the log once per version.
pub fn spawn_checks(app: std::sync::Arc<crate::App>) {
    if app.cfg.releases.is_empty() {
        return;
    }
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_secs(60)).await;
        let mut told: Option<String> = None;
        loop {
            match latest(&app.cfg.releases).await {
                Ok(offer) => {
                    let v = offer.map(|o| o.version);
                    if v.is_some() && v != told {
                        log::info!(
                            "remotesync-server {} is available: sudo remotesync-server update",
                            v.as_deref().unwrap_or_default()
                        );
                        told = v.clone();
                    }
                    *app.update_available.locked() = v;
                }
                Err(e) => log::debug!("update check: {e:#}"),
            }
            tokio::time::sleep(CHECK_EVERY).await;
        }
    });
}

#[cfg(unix)]
fn is_root() -> bool {
    rustix::process::geteuid().is_root()
}

#[cfg(not(unix))]
fn is_root() -> bool {
    false
}

/// `remotesync-server update [--check] [--yes]`.
pub async fn run(repo: &str, check_only: bool, yes: bool) -> Result<()> {
    if repo.is_empty() {
        bail!("no releases repository configured (`releases` in server.toml)");
    }
    let Some(offer) = latest(repo).await? else {
        println!("remotesync-server {CURRENT} is up to date.");
        return Ok(());
    };
    println!(
        "remotesync-server {} is available (installed: {CURRENT}).",
        offer.version
    );
    if let Some(n) = &offer.notes {
        println!("\n{}\n", n.trim());
    }
    if check_only {
        return Ok(());
    }
    if !is_root() {
        bail!("installing requires root: sudo remotesync-server update");
    }
    println!("Downloading {} ...", offer.url);
    let resp = http()?.get(&offer.url).send().await?.error_for_status()?;
    if resp
        .content_length()
        .is_some_and(|n| n as usize > MAX_DOWNLOAD)
    {
        bail!("the package is unexpectedly large");
    }
    let data = resp.bytes().await?;
    if data.len() > MAX_DOWNLOAD {
        bail!("the package is unexpectedly large");
    }
    verify(PUBLIC_KEY, &data, &offer.signature, &offer.version)?;
    if !data.starts_with(b"!<arch>\ndebian-binary") {
        bail!("the download is not a Debian package");
    }
    println!(
        "Signature checked: signed with the updater key, as {}.",
        offer.version
    );
    if !yes {
        use std::io::{BufRead, IsTerminal, Write};
        if !std::io::stdin().is_terminal() {
            bail!("confirmation requires a terminal: add --yes");
        }
        print!("Install it now? The server restarts, and devices reconnect. [y/N] ");
        std::io::stdout().flush()?;
        let mut answer = String::new();
        std::io::stdin().lock().read_line(&mut answer)?;
        if !matches!(answer.trim(), "y" | "Y" | "yes") {
            println!("Not installed.");
            return Ok(());
        }
    }
    let file = tempfile::Builder::new()
        .prefix("remotesync-server-")
        .suffix(".deb")
        .tempfile()?;
    std::fs::write(file.path(), &data)?;
    let status = std::process::Command::new("dpkg")
        .arg("-i")
        .arg(file.path())
        .status()
        .context("running dpkg")?;
    if !status.success() {
        bail!("dpkg failed ({status})");
    }
    println!(
        "Updated to {}; the service restarted with the new version.",
        offer.version
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_the_newest_published_server_release() {
        let r = |tag: &str, draft: bool, prerelease: bool| Release {
            tag_name: tag.into(),
            draft,
            prerelease,
        };
        let list = [
            r("v0.3.0", false, false), // the apps': ignored
            r("server-v0.1.10", false, false),
            r("server-v0.1.9", false, false), // not newer than 0.1.10
            r("server-v0.2.0", true, false),  // a draft
            r("server-v0.2.0-rc1", false, true), // a pre-release
            r("server-vjunk", false, false),
        ];
        assert_eq!(newest_server_tag(&list), Some("server-v0.1.10"));
        assert_eq!(newest_server_tag(&list[..1]), None);
    }

    /// A throwaway key and a package signed with it as 9.9.9 (as
    /// `tauri signer sign --app-version` does in the release job).
    const TEST_KEY: &str = "dW50cnVzdGVkIGNvbW1lbnQ6IG1pbmlzaWduIHB1YmxpYyBrZXk6IEVBRTJBOUU0RjM1REVCREMKUldUYzYxM3o1S25pNnNMei93WFNROUNKRFRIOXdrZ2dwNlJFcklWMHhrbThKWGg2YXEyQXZCSEIK";
    const PACKAGE: &[u8] = b"remotesync-server test package\n";
    const SIGNATURE: &str = "dW50cnVzdGVkIGNvbW1lbnQ6IHNpZ25hdHVyZSBmcm9tIHRhdXJpIHNlY3JldCBrZXkKUlVUYzYxM3o1S25pNnZqSXd0V1RDRjNESUxTKytwT1ZhL0RuWXIzZ1FuVzJWN2J6MG5oOGpOMnlZZjZwTDU5NzBUMXpZWXJ4cDNTM29zd0xBazliVW03aXhzSm1oN1g5eUFzPQp0cnVzdGVkIGNvbW1lbnQ6IHRpbWVzdGFtcDoxNzk3MTE0NjQyCWZpbGU6cGtnLmRlYgl2ZXJzaW9uOjkuOS45CnJTNE1HWm5uZXR2U0p2ZkdsU0NSeE1OeE1TOVBFTS9XM2xOSzM4djZwUTF0cU4zb2QzTTVzSEpacGEwYktjdSszMmE2d3FrYXhndE53aUg4NWZRVER3PT0K";

    #[test]
    fn only_a_signed_package_of_the_announced_version() {
        verify(TEST_KEY, PACKAGE, SIGNATURE, "9.9.9").expect("genuine");
        let mut tampered = PACKAGE.to_vec();
        tampered[0] ^= 1;
        assert!(verify(TEST_KEY, &tampered, SIGNATURE, "9.9.9").is_err());
        // Signed as 9.9.9: can't be offered as another version.
        let e = verify(TEST_KEY, PACKAGE, SIGNATURE, "10.0.0").unwrap_err();
        assert!(e.to_string().contains("signed as version 9.9.9"), "{e}");
        // Another key (the real one) doesn't accept it.
        assert!(verify(PUBLIC_KEY, PACKAGE, SIGNATURE, "9.9.9").is_err());
    }

    #[test]
    fn versions_compare() {
        assert!(newer("0.1.0", "0.0.9"));
        assert!(newer("1.0.0", "1.0.0-rc1"));
        assert!(!newer("0.0.1", "0.0.1"));
        assert!(!newer("0.0.1", "0.1.0"));
        assert!(!newer("garbage", "0.1.0"));
    }

    /// The server and the apps trust the same updater key.
    #[test]
    fn same_key_as_the_app() {
        let conf: serde_json::Value =
            serde_json::from_str(include_str!("../../src-tauri/tauri.conf.json")).unwrap();
        assert_eq!(
            conf["plugins"]["updater"]["pubkey"].as_str().unwrap(),
            PUBLIC_KEY.trim()
        );
    }
}
