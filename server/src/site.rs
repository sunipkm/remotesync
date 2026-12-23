//! The server's pages for people: the landing page (`/`), the installer
//! script (`/install`), links to the latest release's files
//! (`/download/<kind>`, from the GitHub repository in `releases`), and the
//! sign-in pages. No scripts and nothing loaded from elsewhere; light or
//! dark as the system is.

use remotesync_net::Locked;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use serde::Deserialize;

/// How long a release lookup is reused (GitHub allows 60 unauthenticated
/// API calls an hour per address).
const RELEASE_TTL: Duration = Duration::from_secs(10 * 60);

const STYLE: &str = include_str!("site/style.css");

/// The pages' icons (`site/icons/`), placed with `{{icon:<name>}}`. Put into
/// the page itself, since the pages load nothing (`default-src 'none'`).
const ICONS: &[(&str, &str)] = &[
    ("mark", include_str!("site/icons/mark.svg")),
    ("apple", include_str!("site/icons/apple.svg")),
    ("windows", include_str!("site/icons/windows.svg")),
    ("linux", include_str!("site/icons/linux.svg")),
    ("check", include_str!("site/icons/check.svg")),
    ("cross", include_str!("site/icons/cross.svg")),
    ("clock", include_str!("site/icons/clock.svg")),
];

/// Puts the icons in. Done on the templates, before any value from
/// elsewhere goes in.
fn icons(mut html: String) -> String {
    for (name, svg) in ICONS {
        html = html.replace(&format!("{{{{icon:{name}}}}}"), svg.trim_end());
    }
    html
}

/// A file people download.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Macos,
    Windows,
    Deb,
    Rpm,
    /// The headless client for Linux on this CPU (`x86_64`,
    /// `aarch64`), for `install.sh --cli`; or (`sum`) its SHA-256 file.
    CliLinux {
        arch: &'static str,
        sum: bool,
    },
}

impl Kind {
    pub fn parse(s: &str) -> Option<Kind> {
        Some(match s {
            "macos" => Kind::Macos,
            "windows" => Kind::Windows,
            "deb" => Kind::Deb,
            "rpm" => Kind::Rpm,
            other => {
                let (base, sum) = match other.strip_suffix(".sha256") {
                    Some(b) => (b, true),
                    None => (other, false),
                };
                let arch = match base.strip_prefix("cli-linux-")? {
                    "x86_64" => "x86_64",
                    "aarch64" => "aarch64",
                    _ => return None,
                };
                Kind::CliLinux { arch, sum }
            }
        })
    }

    /// The release asset for this kind (the names the build scripts give).
    fn matches(self, name: &str) -> bool {
        match self {
            Kind::Macos => name.starts_with("RemoteSync_") && name.ends_with("_aarch64.dmg"),
            Kind::Windows => name.starts_with("RemoteSync_") && name.ends_with("-setup.exe"),
            Kind::Deb => name.starts_with("RemoteSync_") && name.ends_with("_amd64.deb"),
            Kind::Rpm => name.starts_with("RemoteSync-") && name.ends_with(".x86_64.rpm"),
            Kind::CliLinux { arch, sum } => {
                let bin = format!("remotesync-cli-linux-{arch}");
                if sum {
                    name.strip_suffix(".sha256") == Some(bin.as_str())
                } else {
                    name == bin
                }
            }
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
struct Asset {
    name: String,
    browser_download_url: String,
}

#[derive(Debug, Deserialize)]
struct Release {
    assets: Vec<Asset>,
}

fn pick(assets: &[Asset], kind: Kind) -> Option<&Asset> {
    assets.iter().find(|a| kind.matches(&a.name))
}

pub struct Site {
    /// "owner/repo" on GitHub.
    repo: Option<String>,
    /// Made on first use (it needs the TLS provider installed at start);
    /// None if it couldn't be.
    http: OnceLock<Option<reqwest::Client>>,
    latest: Mutex<Option<(Instant, Vec<Asset>)>>,
}

impl Site {
    pub fn new(repo: Option<String>) -> Site {
        Site {
            repo,
            http: OnceLock::new(),
            latest: Mutex::new(None),
        }
    }

    fn http(&self) -> Option<&reqwest::Client> {
        self.http
            .get_or_init(|| {
                reqwest::Client::builder()
                    .user_agent(concat!("remotesync-server/", env!("REMOTESYNC_VERSION")))
                    .timeout(Duration::from_secs(10))
                    .build()
                    .inspect_err(|e| log::warn!("no HTTP client for release lookups: {e}"))
                    .ok()
            })
            .as_ref()
    }

    pub fn has_downloads(&self) -> bool {
        self.repo.is_some()
    }

    /// The latest release's assets: cached; on a failed lookup, the last
    /// ones known.
    async fn assets(&self, repo: &str) -> Vec<Asset> {
        if let Some((at, assets)) = &*self.latest.locked()
            && at.elapsed() < RELEASE_TTL
        {
            return assets.clone();
        }
        let url = format!("https://api.github.com/repos/{repo}/releases/latest");
        let Some(http) = self.http() else {
            return self
                .latest
                .locked()
                .as_ref()
                .map(|(_, a)| a.clone())
                .unwrap_or_default();
        };
        let found = async {
            http.get(&url)
                .header("Accept", "application/vnd.github+json")
                .send()
                .await?
                .error_for_status()?
                .json::<Release>()
                .await
        }
        .await;
        let mut latest = self.latest.locked();
        match found {
            Ok(r) => {
                *latest = Some((Instant::now(), r.assets.clone()));
                r.assets
            }
            Err(e) => {
                log::warn!("latest release of {repo}: {e}");
                latest.as_ref().map(|(_, a)| a.clone()).unwrap_or_default()
            }
        }
    }

    /// Where `/download/<kind>` sends the browser: the file in the latest
    /// release, or else the releases page.
    pub async fn download_url(&self, kind: Kind) -> Option<String> {
        let repo = self.repo.as_deref()?;
        let assets = self.assets(repo).await;
        Some(match pick(&assets, kind) {
            Some(a) => a.browser_download_url.clone(),
            None => format!("https://github.com/{repo}/releases/latest"),
        })
    }

    /// `/`.
    pub fn landing(&self, url: &str) -> String {
        let host = host_of(url);
        let downloads = if self.has_downloads() {
            include_str!("site/downloads.html").to_string()
        } else {
            r#"<p class="off">The RemoteSync app is available from the administrator of this server.</p>"#.to_string()
        };
        let source = match &self.repo {
            Some(repo) => format!(
                r#"<a href="https://github.com/{0}">github.com/{0}</a>"#,
                escape(repo)
            ),
            None => String::new(),
        };
        icons(include_str!("site/landing.html").replace("{{downloads}}", &downloads))
            .replace("{{style}}", STYLE)
            .replace("{{source}}", &source)
            .replace("{{url}}", &escape(url))
            .replace("{{host}}", &escape(&host))
    }

    /// `/install`: a shell script, so the values are checked rather than
    /// escaped (they come from this server's own config).
    pub fn install_script(&self, url: &str) -> Option<String> {
        self.repo.as_ref()?;
        let safe = |s: &str| {
            s.chars()
                .all(|c| c.is_ascii_alphanumeric() || "-._:/".contains(c))
        };
        let host = host_of(url);
        (safe(url) && safe(&host)).then(|| {
            include_str!("site/install.sh")
                .replace("{{url}}", url)
                .replace("{{host}}", &host)
        })
    }
}

/// The sign-in page (see `lib.rs`); `badge` names one of the icons.
pub fn signin(tone: &str, badge: &str, title: &str, hint: &str, body_html: &str) -> String {
    let page =
        include_str!("site/signin.html").replace("{{badge}}", &format!("{{{{icon:{badge}}}}}"));
    icons(page)
        .replace("{{style}}", STYLE)
        .replace("{{tone}}", tone)
        .replace("{{title}}", title)
        .replace("{{hint}}", hint)
        // Last: it holds text from elsewhere (escaped), which mustn't be
        // taken for a placeholder.
        .replace("{{body}}", body_html)
}

/// "https://sync.example.org/" -> "sync.example.org".
pub fn host_of(url: &str) -> String {
    let rest = url.split_once("://").map(|(_, r)| r).unwrap_or(url);
    rest.trim_end_matches('/').to_string()
}

pub fn escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&#39;")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn asset(name: &str) -> Asset {
        Asset {
            name: name.into(),
            browser_download_url: format!("https://dl/{name}"),
        }
    }

    #[test]
    fn picks_each_platforms_file_from_a_release() {
        let assets: Vec<Asset> = [
            "RemoteSync_0.1.0_aarch64.dmg",
            "RemoteSync_0.1.0_aarch64.dmg.sha256",
            "RemoteSync_0.1.0_aarch64.app.tar.gz",
            "RemoteSync_0.1.0_x64-setup.exe.sig",
            "RemoteSync_0.1.0_x64-setup.exe",
            "RemoteSync_0.1.0_x64-setup.zip",
            "remotesync-server_0.1.0-1_amd64.deb",
            "RemoteSync_0.1.0_amd64.deb",
            "RemoteSync-0.1.0-1.x86_64.rpm",
            "remotesync-cli-linux-x86_64",
            "remotesync-cli-linux-x86_64.sha256",
            "latest.json",
        ]
        .map(asset)
        .into();
        let name = |k| pick(&assets, k).map(|a| a.name.as_str());
        assert_eq!(name(Kind::Macos), Some("RemoteSync_0.1.0_aarch64.dmg"));
        assert_eq!(name(Kind::Windows), Some("RemoteSync_0.1.0_x64-setup.exe"));
        // Not the server's package.
        assert_eq!(name(Kind::Deb), Some("RemoteSync_0.1.0_amd64.deb"));
        assert_eq!(name(Kind::Rpm), Some("RemoteSync-0.1.0-1.x86_64.rpm"));
        let cli = |k: &str| {
            Kind::parse(k)
                .and_then(|k| pick(&assets, k))
                .map(|a| a.name.as_str())
        };
        assert_eq!(cli("cli-linux-x86_64"), Some("remotesync-cli-linux-x86_64"));
        assert_eq!(
            cli("cli-linux-x86_64.sha256"),
            Some("remotesync-cli-linux-x86_64.sha256")
        );
        assert_eq!(cli("cli-linux-aarch64"), None);
        assert!(Kind::parse("cli-linux-mips").is_none());
    }

    #[test]
    fn landing_page_and_installer_fill_in() {
        let site = Site::new(Some("someone/remotesync".into()));
        let page = site.landing("https://sync.example.org");
        assert!(page.contains("the server <b>sync.example.org</b>"));
        assert!(page.contains("curl -fsSL https://sync.example.org/install | sh"));
        assert!(page.contains("wget -qO- https://sync.example.org/install | sh"));
        assert!(page.contains("github.com/someone/remotesync"));
        assert!(!page.contains("{{"), "a placeholder was left");
        // The icons are in the page itself.
        assert_eq!(
            page.matches("<svg ").count(),
            4,
            "plane, apple, windows, linux"
        );

        let script = site.install_script("https://sync.example.org").unwrap();
        assert!(script.contains(r#"base="https://sync.example.org""#));
        assert!(script.contains(r#"host="sync.example.org""#));
        assert!(!script.contains("{{"));
        // A config value that could break out of the script's quotes isn't used.
        assert!(site.install_script("https://x\"; rm -rf /").is_none());

        // Without a releases repository: no downloads, no installer.
        let bare = Site::new(None);
        assert!(!bare.landing("https://s").contains("/download/"));
        assert!(bare.install_script("https://s").is_none());
    }
}
