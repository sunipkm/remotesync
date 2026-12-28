//! What a release offers this program: its manifest (`latest.json`, made by
//! `scripts/release-updates.sh`), the download, and the signature.

use std::collections::HashMap;
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use base64::Engine;
use serde::Deserialize;

/// The updater key's public half (`packaging/updater-key.pub`, and in the
/// app's tauri.conf.json): here, as the published crate has only its own
/// files.
pub(super) const PUBLIC_KEY: &str = "dW50cnVzdGVkIGNvbW1lbnQ6IG1pbmlzaWduIHB1YmxpYyBrZXk6IEI1Mzg4RTI3QzNEQzJDQUMKUldTc0xOekRKNDQ0dFFwWTJYcG51SkUzb2ZVdjVIZjBnVi9tYXhqZ1dnU093MFhBZEJFdHd3NHAK";
const MANIFEST: &str = "https://github.com/sunipkm/remotesync/releases/latest/download/latest.json";
/// Larger than any of the files.
const MAX_DOWNLOAD: usize = 200 << 20;
const MAX_MANIFEST: usize = 1 << 20;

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

/// A newer release, with a file for this installation.
#[derive(Debug)]
pub(super) struct Offer {
    pub version: String,
    pub notes: Option<String>,
    pub url: String,
    signature: String,
    /// The file's name, which its signature states.
    file: String,
}

/// The file an installation is updated with.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Wanted {
    /// Its entry in the manifest.
    pub key: &'static str,
    /// Its name, with `{version}` or `{debian}` (the version as Debian
    /// writes it) where the version goes.
    pub file: &'static str,
}

impl Wanted {
    pub fn name(&self, version: &str) -> String {
        self.file
            .replace("{version}", version)
            .replace("{debian}", &version.replacen('-', "~", 1))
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

// Why ring: see `identity::provider` (remotesync-net).
#[allow(deprecated)]
fn http() -> Result<reqwest::Client> {
    // Already installed where a node ran in this process.
    let _ = rustls::crypto::ring::default_provider().install_default();
    Ok(reqwest::Client::builder()
        .user_agent("remotesync")
        .connect_timeout(Duration::from_secs(30))
        // Not a limit on the whole download, which a slow connection may
        // take long for.
        .read_timeout(Duration::from_secs(60))
        .build()?)
}

async fn get(url: &str, most: usize) -> Result<Vec<u8>> {
    let mut resp = http()?.get(url).send().await?.error_for_status()?;
    let mut data = Vec::new();
    while let Some(chunk) = resp.chunk().await? {
        if data.len().saturating_add(chunk.len()) > most {
            bail!("the file at {url} is unexpectedly large");
        }
        data.extend_from_slice(&chunk);
    }
    Ok(data)
}

/// The latest release, if it is newer than `current`.
pub(super) async fn latest(wanted: Wanted, current: &str) -> Result<Option<Offer>> {
    let data = get(MANIFEST, MAX_MANIFEST)
        .await
        .context("could not check for updates")?;
    offered(&data, wanted, current)
}

fn offered(manifest: &[u8], wanted: Wanted, current: &str) -> Result<Option<Offer>> {
    let mut m: Manifest =
        serde_json::from_slice(manifest).context("the list of update files is not valid")?;
    if !newer(&m.version, current) {
        return Ok(None);
    }
    let p = m.platforms.remove(wanted.key).ok_or_else(|| {
        anyhow!(
            "RemoteSync {} has no update file for this installation ({})",
            m.version,
            wanted.key
        )
    })?;
    Ok(Some(Offer {
        file: wanted.name(&m.version),
        version: m.version,
        notes: m.notes.filter(|n| !n.trim().is_empty()),
        url: p.url,
        signature: p.signature,
    }))
}

/// Downloads the file of `offer`, and checks its signature.
pub(super) async fn download(offer: &Offer) -> Result<Vec<u8>> {
    let data = get(&offer.url, MAX_DOWNLOAD)
        .await
        .context("could not download the update")?;
    verify(
        PUBLIC_KEY,
        &data,
        &offer.signature,
        &offer.version,
        &offer.file,
    )?;
    Ok(data)
}

/// Checks `data` against `signature` (as the release script makes it: base64
/// of a minisign signature) with the updater key `public_key`, and that the
/// signature states `version` and `file`: neither an old release nor another
/// installation's file passes for this one.
fn verify(public_key: &str, data: &[u8], signature: &str, version: &str, file: &str) -> Result<()> {
    let b64 = base64::engine::general_purpose::STANDARD;
    let text = |s: &str| -> Result<String> { Ok(String::from_utf8(b64.decode(s.trim())?)?) };
    let pk = minisign_verify::PublicKey::decode(&text(public_key)?)
        .map_err(|e| anyhow!("updater key: {e}"))?;
    let sig = minisign_verify::Signature::decode(&text(signature)?)
        .map_err(|e| anyhow!("signature: {e}"))?;
    pk.verify(data, &sig, false)
        .map_err(|_| anyhow!("the update is not signed with the updater key"))?;
    let states = |field: &str| {
        sig.trusted_comment()
            .split_whitespace()
            .find_map(|f| f.strip_prefix(field))
    };
    let signed = states("version:");
    if signed != Some(version) {
        bail!(
            "the update is signed as version {}, not {version}",
            signed.unwrap_or("?")
        );
    }
    let signed = states("file:");
    if signed != Some(file) {
        bail!(
            "the update is signed as {}, not {file}",
            signed.unwrap_or("?")
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A throwaway key and a file signed with it as version 9.9.9 and
    /// `pkg.deb` (as `tauri signer sign --app-version` does).
    const TEST_KEY: &str = "dW50cnVzdGVkIGNvbW1lbnQ6IG1pbmlzaWduIHB1YmxpYyBrZXk6IEVBRTJBOUU0RjM1REVCREMKUldUYzYxM3o1S25pNnNMei93WFNROUNKRFRIOXdrZ2dwNlJFcklWMHhrbThKWGg2YXEyQXZCSEIK";
    const PACKAGE: &[u8] = b"remotesync-server test package\n";
    const SIGNATURE: &str = "dW50cnVzdGVkIGNvbW1lbnQ6IHNpZ25hdHVyZSBmcm9tIHRhdXJpIHNlY3JldCBrZXkKUlVUYzYxM3o1S25pNnZqSXd0V1RDRjNESUxTKytwT1ZhL0RuWXIzZ1FuVzJWN2J6MG5oOGpOMnlZZjZwTDU5NzBUMXpZWXJ4cDNTM29zd0xBazliVW03aXhzSm1oN1g5eUFzPQp0cnVzdGVkIGNvbW1lbnQ6IHRpbWVzdGFtcDoxNzk3MTE0NjQyCWZpbGU6cGtnLmRlYgl2ZXJzaW9uOjkuOS45CnJTNE1HWm5uZXR2U0p2ZkdsU0NSeE1OeE1TOVBFTS9XM2xOSzM4djZwUTF0cU4zb2QzTTVzSEpacGEwYktjdSszMmE2d3FrYXhndE53aUg4NWZRVER3PT0K";

    const CLI: Wanted = Wanted {
        key: "cli-linux-x86_64-deb",
        file: "remotesync-cli_{debian}_amd64.deb",
    };

    #[test]
    fn only_the_signed_file_of_the_announced_version() {
        verify(TEST_KEY, PACKAGE, SIGNATURE, "9.9.9", "pkg.deb").unwrap();
        let mut tampered = PACKAGE.to_vec();
        tampered.push(b'x');
        assert!(verify(TEST_KEY, &tampered, SIGNATURE, "9.9.9", "pkg.deb").is_err());
        let e = verify(TEST_KEY, PACKAGE, SIGNATURE, "10.0.0", "pkg.deb").unwrap_err();
        assert!(e.to_string().contains("signed as version 9.9.9"), "{e}");
        let e = verify(TEST_KEY, PACKAGE, SIGNATURE, "9.9.9", "other.deb").unwrap_err();
        assert!(e.to_string().contains("signed as pkg.deb"), "{e}");
        assert!(verify(PUBLIC_KEY, PACKAGE, SIGNATURE, "9.9.9", "pkg.deb").is_err());
    }

    #[test]
    fn the_key_is_the_projects() {
        // Only in the repository: the published crate has its own files.
        let path = concat!(env!("CARGO_MANIFEST_DIR"), "/../packaging/updater-key.pub");
        if let Ok(key) = std::fs::read_to_string(path) {
            assert_eq!(key.trim(), PUBLIC_KEY);
        }
    }

    #[test]
    fn offers_only_newer_releases() {
        let m = |v: &str| {
            format!(
                r#"{{"version":"{v}","notes":" ","pub_date":"x","platforms":{{
                "cli-linux-x86_64-deb":{{"url":"https://x/y.deb","signature":"s"}}}}}}"#
            )
        };
        let offer = |v: &str, current: &str| offered(m(v).as_bytes(), CLI, current).unwrap();
        assert!(offer("0.4.1", "0.4.1").is_none());
        assert!(offer("0.4.0", "0.4.1-dev.83+gb1c214f").is_none());
        let o = offer("0.4.1", "0.4.1-dev.83+gb1c214f").unwrap();
        assert_eq!(o.file, "remotesync-cli_0.4.1_amd64.deb");
        assert!(o.notes.is_none());
        let host = Wanted {
            key: "host-linux-x86_64-deb",
            ..CLI
        };
        assert!(offered(m("9.0.0").as_bytes(), host, "0.4.1").is_err());
        assert!(offered(b"<html>", CLI, "0.4.1").is_err());
        assert_eq!(
            CLI.name("1.0.0-pre1"),
            "remotesync-cli_1.0.0~pre1_amd64.deb"
        );
    }
}
