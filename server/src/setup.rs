//! `sudo remotesync-server setup`: configures a server installed from the
//! .deb, then opens the admin screen. Run it again to change the settings.
//!
//! One hostname and one port (443) for the API and the relay, both
//! with a Let's Encrypt certificate that certbot gets and renews on port 80
//! (any DNS provider). Before it, done by hand (`BEFORE`): the DNS record,
//! the cloud firewall, and the GitHub OAuth app.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use crossterm::event::{Event, EventStream, KeyCode, KeyEventKind, KeyModifiers};
use futures_util::StreamExt;
use ratatui::Frame;
use ratatui::layout::{Constraint, Layout};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::Paragraph;

use crate::config::{Config, Limits};

const ETC: &str = "/etc/remotesync";
const HOOK: &str = "/usr/share/remotesync-server/certbot-deploy-hook.sh";
const QAD_PORT: u16 = 7842;
const DIM: Color = Color::Indexed(244);

#[derive(Debug, Clone, Default)]
pub struct Answers {
    pub host: String,
    pub email: String,
    pub gh_id: String,
    pub gh_secret: String,
    pub org: String,
    pub limits: Option<Limits>,
}

/// What's already there, so empty secrets can mean "keep".
#[derive(Debug, Clone, Copy, Default)]
pub struct Have {
    pub gh_secret: bool,
    pub cert: bool,
}

/// (label, help) for each field, in order.
const FIELDS: [(&str, &str); 5] = [
    (
        "Hostname",
        "DNS name of this machine, for example sync.example.org",
    ),
    ("Email", "for Let's Encrypt expiry notices"),
    ("GitHub client ID", "the OAuth app's client ID"),
    ("GitHub secret", "the OAuth app's client secret"),
    (
        "GitHub org",
        "only its members may sign in; empty permits any GitHub user",
    ),
];

/// Done by hand before `setup` (the package prints it on install).
pub const BEFORE: &str = "\
Before `sudo remotesync-server setup`:
  1. DNS: create an A record for this machine's hostname (for example
     sync.example.org) pointing at its public IPv4 address, and an AAAA
     record for its IPv6 address if it has one. If Cloudflare is the DNS
     provider, set the records to DNS only (grey cloud).
  2. Cloud firewall (on Oracle Cloud, the subnet's security list): permit
     inbound TCP 80, 443 and UDP 7842, 3478, 3479, over IPv4 and IPv6.
  3. GitHub > Settings > Developer settings > OAuth Apps > New. Create the
     app under the organization to limit sign-in to its members:
       Homepage URL  https://<hostname>
       Callback URL  https://<hostname>/v1/oauth/github
     Then generate a client secret.";

impl Answers {
    fn get(&mut self, i: usize) -> &mut String {
        match i {
            0 => &mut self.host,
            1 => &mut self.email,
            2 => &mut self.gh_id,
            3 => &mut self.gh_secret,
            _ => &mut self.org,
        }
    }

    /// The settings of an existing config.
    pub fn from_config(c: &Config) -> Answers {
        let host = c
            .relay
            .as_ref()
            .map(|r| r.url.as_str())
            .unwrap_or(&c.public_url)
            .trim_start_matches("https://")
            .trim_start_matches("http://")
            .split([':', '/'])
            .next()
            .unwrap_or_default()
            .to_string();
        Answers {
            host,
            gh_id: c
                .github
                .as_ref()
                .map(|g| g.client_id.clone())
                .unwrap_or_default(),
            org: c
                .github
                .as_ref()
                .and_then(|g| g.org.clone())
                .unwrap_or_default(),
            limits: Some(c.limits.clone()),
            ..Answers::default()
        }
    }

    /// What's wrong, if anything.
    pub fn check(&self, have: Have) -> Option<String> {
        let host_ok = self.host.contains('.')
            && !self.host.starts_with(['.', '-'])
            && self
                .host
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '.' || c == '-');
        let word = |s: &str| {
            s.chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
        };
        if !host_ok {
            return Some("Hostname: a DNS name, for example sync.example.org".into());
        }
        if !have.cert && !self.email.contains('@') {
            return Some("Email: required for the first certificate".into());
        }
        if self.gh_id.is_empty() || !word(&self.gh_id.replace('.', "")) {
            return Some("GitHub client ID: letters and digits".into());
        }
        if self.gh_secret.is_empty() && !have.gh_secret {
            return Some("GitHub secret: required".into());
        }
        if !word(&self.org) {
            return Some("GitHub org: a login, for example my-lab".into());
        }
        None
    }
}

fn q(s: &str) -> String {
    toml::Value::String(s.to_string()).to_string()
}

/// The server config for `a`.
pub fn render_config(a: &Answers) -> String {
    let tls = format!("{ETC}/tls");
    let l = a.limits.clone().unwrap_or_default();
    let mut s = format!(
        "# Written by `remotesync-server setup`; run it again to change these settings.\n\
         # The API and the relay (at /relay) on https://{host}, over IPv6\n\
         # and IPv4 ([::] takes both; IPv4 only on a host without IPv6).\n\
         public_url = {public}\n\
         listen = \"[::]:443\"\n\
         cert = {cert}\n\
         key = {key}\n\
         database = \"/var/lib/remotesync/server.db\"\n\
         admin_socket = {admin}\n\
         \n\
         [github]\n\
         client_id = {id}\n\
         client_secret_file = {secret}\n",
        host = a.host,
        public = q(&format!("https://{}", a.host)),
        cert = q(&format!("{tls}/fullchain.pem")),
        key = q(&format!("{tls}/privkey.pem")),
        admin = q(crate::admin::DEFAULT_SOCKET),
        id = q(&a.gh_id),
        secret = q(&format!("{ETC}/github-client-secret")),
    );
    if !a.org.is_empty() {
        s += &format!("org = {}\n", q(&a.org));
    }
    s += &format!(
        "\n[relay]\n\
         url = {url}\n\
         # QUIC address discovery, for hole punching.\n\
         quic_listen = \"[::]:{QAD_PORT}\"\n\
         # Address responder, for devices' own punched paths.\n\
         punch_listen = [\"[::]:3478\", \"[::]:3479\"]\n\
         # Per-device relay bandwidth (bytes/s), about 100 Mbit/s.\n\
         client_rate = 12500000\n\
         \n\
         [limits]\n\
         devices_per_account = {}\n\
         devices_per_service = {}\n\
         connects_per_minute = {}\n\
         pending_logins = {}\n\
         messages_per_minute = {}\n",
        l.devices_per_account,
        l.devices_per_service,
        l.connects_per_minute,
        l.pending_logins,
        l.messages_per_minute,
        url = q(&format!("https://{}", a.host)),
    );
    s
}

// ───────────────────────────── the form ─────────────────────────────

struct Form {
    a: Answers,
    have: Have,
    sel: usize,
    error: Option<String>,
}

enum Done {
    Apply,
    Cancel,
}

impl Form {
    /// Rows: the fields, then "Apply".
    fn on_key(&mut self, code: KeyCode, ctrl: bool) -> Option<Done> {
        let apply = FIELDS.len();
        match code {
            KeyCode::Esc => return Some(Done::Cancel),
            KeyCode::Char('c') if ctrl => return Some(Done::Cancel),
            KeyCode::Up | KeyCode::BackTab => self.sel = self.sel.saturating_sub(1),
            KeyCode::Down | KeyCode::Tab => self.sel = (self.sel + 1).min(apply),
            KeyCode::Enter if self.sel < apply => self.sel += 1,
            KeyCode::Enter => {
                self.error = self.a.check(self.have);
                if self.error.is_none() {
                    return Some(Done::Apply);
                }
            }
            KeyCode::Backspace if self.sel < apply => {
                self.a.get(self.sel).pop();
            }
            KeyCode::Char(c) if self.sel < apply && !ctrl && !c.is_whitespace() => {
                self.a.get(self.sel).push(c);
            }
            _ => {}
        }
        None
    }

    fn draw(&self, f: &mut Frame) {
        let [title, body, help, foot] = Layout::vertical([
            Constraint::Length(2),
            Constraint::Length(FIELDS.len() as u16 + 2),
            Constraint::Length(2),
            Constraint::Length(1),
        ])
        .areas(f.area());
        f.render_widget(
            Paragraph::new(Span::styled(
                "RemoteSync server setup",
                Style::default().add_modifier(Modifier::BOLD),
            )),
            title,
        );
        let mut lines = Vec::new();
        for (i, (label, _)) in FIELDS.iter().enumerate() {
            let mut a = self.a.clone();
            let v = a.get(i).clone();
            let secret = i == 3;
            let kept = secret && self.have.gh_secret;
            let shown = match (secret, v.is_empty(), kept) {
                (true, false, _) => "•".repeat(v.chars().count().min(24)),
                (_, true, true) => "(keep current)".into(),
                (_, true, false) if i == 4 => "(any GitHub user)".into(),
                (_, true, false) if i == 1 && self.have.cert => "(certificate exists)".into(),
                _ => v,
            };
            let on = i == self.sel;
            lines.push(Line::from(vec![
                Span::styled(
                    format!("{} {label:<17}", if on { "›" } else { " " }),
                    Style::default().fg(if on { Color::Yellow } else { DIM }),
                ),
                Span::styled(
                    format!("{shown}{}", if on { "▏" } else { "" }),
                    Style::default().fg(Color::White),
                ),
            ]));
        }
        lines.push(Line::from(""));
        let on = self.sel == FIELDS.len();
        lines.push(Line::from(Span::styled(
            format!("{} Apply", if on { "›" } else { " " }),
            Style::default()
                .fg(if on { Color::Green } else { DIM })
                .add_modifier(Modifier::BOLD),
        )));
        f.render_widget(Paragraph::new(lines), body);
        let h = match (&self.error, FIELDS.get(self.sel)) {
            (Some(e), _) => Span::styled(e.clone(), Style::default().fg(Color::Red)),
            (None, Some((_, h))) if self.sel == 2 || self.sel == 3 => Span::styled(
                format!(
                    "{h} (callback https://{}/v1/oauth/github)",
                    if self.a.host.is_empty() {
                        "<hostname>"
                    } else {
                        &self.a.host
                    }
                ),
                Style::default().fg(DIM),
            ),
            (None, Some((_, h))) => Span::styled(h.to_string(), Style::default().fg(DIM)),
            (None, None) => Span::styled(
                "writes the configuration, obtains the certificate and starts the server"
                    .to_string(),
                Style::default().fg(DIM),
            ),
        };
        f.render_widget(Paragraph::new(h), help);
        f.render_widget(
            Paragraph::new(Span::styled(
                "↑↓ move · type to edit · enter next/apply · esc cancel",
                Style::default().fg(DIM),
            )),
            foot,
        );
    }
}

async fn form(a: Answers, have: Have) -> Result<Option<Answers>> {
    let mut term = ratatui::init();
    let res = async {
        let mut form = Form {
            a,
            have,
            sel: 0,
            error: None,
        };
        let mut keys = EventStream::new();
        loop {
            term.draw(|f| form.draw(f))?;
            match keys.next().await {
                Some(Ok(Event::Key(k))) if k.kind != KeyEventKind::Release => {
                    match form.on_key(k.code, k.modifiers.contains(KeyModifiers::CONTROL)) {
                        Some(Done::Apply) => return Ok(Some(form.a)),
                        Some(Done::Cancel) => return Ok(None),
                        None => {}
                    }
                }
                Some(Ok(Event::Paste(p))) if form.sel < FIELDS.len() => {
                    form.a.get(form.sel).push_str(p.trim());
                }
                Some(Err(e)) => return Err(e.into()),
                None => return Ok(None),
                _ => {}
            }
        }
    }
    .await;
    ratatui::restore();
    res
}

// ───────────────────────────── the steps ─────────────────────────────

fn ok(what: &str) {
    println!("  \x1b[32m✓\x1b[0m {what}");
}

fn run_cmd(cmd: &mut Command) -> Result<String> {
    let out = cmd
        .output()
        .with_context(|| format!("running {:?}", cmd.get_program()))?;
    if !out.status.success() {
        bail!(
            "{:?} failed:\n{}{}",
            cmd.get_program(),
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

fn id(flag: &str, name: &str) -> Result<u32> {
    Ok(run_cmd(Command::new("id").args([flag, name]))?
        .trim()
        .parse()?)
}

/// `remotesync-server github-token`: keeps (or with `remove`, deletes)
/// a GitHub token the server looks users up with, read from the standard
/// input. Any token works; it needs no scope.
pub fn github_token(cfg: &crate::config::GitHub, remove: bool) -> Result<()> {
    if run_cmd(Command::new("id").arg("-u"))?.trim() != "0" {
        bail!("run the command as root: sudo remotesync-server github-token");
    }
    let path = crate::auth::lookup_token_path(cfg);
    if remove {
        match std::fs::remove_file(&path) {
            Ok(()) => println!("Removed {}.", path.display()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => println!("No token was stored."),
            Err(e) => return Err(e).with_context(|| format!("removing {}", path.display())),
        }
        return Ok(());
    }
    use std::io::IsTerminal;
    if std::io::stdin().is_terminal() {
        println!(
            "Paste a GitHub token (a fine-grained token without permissions suffices), then press Enter:"
        );
    }
    let mut token = String::new();
    std::io::stdin().read_line(&mut token)?;
    let token = token.trim();
    if token.is_empty() {
        bail!("no token given");
    }
    let login = tokio::runtime::Runtime::new()?.block_on(crate::auth::token_login(token))?;
    let gid = id("-g", "remotesync")?;
    write_file(&path, &format!("{token}\n"), 0o640, Some(gid))?;
    println!(
        "Stored a token of @{login} in {}. The server uses it to look up invited people when the inviter's token cannot be used.",
        path.display()
    );
    Ok(())
}

/// Writes `text` to `path` with `mode`, owned by root and `group`.
fn write_file(path: &Path, text: &str, mode: u32, group: Option<u32>) -> Result<()> {
    use std::io::Write;
    use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
    let tmp = path.with_extension("new");
    let _ = std::fs::remove_file(&tmp);
    let mut f = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(mode)
        .open(&tmp)
        .with_context(|| format!("writing {}", tmp.display()))?;
    f.write_all(text.as_bytes())?;
    f.sync_all()?;
    std::os::unix::fs::chown(&tmp, Some(0), group)?;
    std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(mode))?;
    std::fs::rename(&tmp, path)?;
    Ok(())
}

/// Lets the ports in through the VM's own firewall, for IPv4 and IPv6.
/// Oracle's Ubuntu images reject everything but SSH with iptables;
/// elsewhere there's usually nothing to do.
fn firewall() -> Result<bool> {
    let v4 = firewall_with("iptables", "/etc/iptables/rules.v4")?;
    let v6 = firewall_with("ip6tables", "/etc/iptables/rules.v6")?;
    Ok(v4 || v6)
}

/// [`firewall`] with one tool: `iptables` or `ip6tables`, and the file
/// the image saves its rules to.
fn firewall_with(tool: &str, saved_rules: &str) -> Result<bool> {
    if Command::new(tool).arg("-V").output().is_err() {
        return Ok(false);
    }
    let Ok(rules) = run_cmd(Command::new(tool).args(["-S", "INPUT"])) else {
        // ip6tables without IPv6 in the kernel.
        return Ok(false);
    };
    if !rules.contains("-j REJECT") && !rules.contains("-P INPUT DROP") {
        return Ok(false);
    }
    // 80: certbot's challenge, at issue and at each renewal.
    for (proto, port) in [
        ("tcp", 80),
        ("tcp", 443),
        ("udp", QAD_PORT),
        ("udp", crate::config::PUNCH_PORTS[0]),
        ("udp", crate::config::PUNCH_PORTS[1]),
    ] {
        let rule = [
            "INPUT",
            "-p",
            proto,
            "--dport",
            &port.to_string(),
            "-m",
            "comment",
            "--comment",
            "remotesync",
            "-j",
            "ACCEPT",
        ]
        .map(String::from);
        let exists = Command::new(tool)
            .arg("-C")
            .args(&rule)
            .output()
            .is_ok_and(|o| o.status.success());
        if !exists {
            run_cmd(
                Command::new(tool)
                    .args(["-I", "INPUT", "1"])
                    .args(&rule[1..]),
            )?;
        }
    }
    // Keep them across reboots, where the image saves its rules.
    if Path::new(saved_rules).exists() {
        let saved = run_cmd(&mut Command::new(format!("{tool}-save")))?;
        std::fs::write(saved_rules, saved)?;
    }
    Ok(true)
}

/// Asks, then sets everything up and opens the admin screen.
pub async fn run(config_path: &Path) -> Result<()> {
    if run_cmd(Command::new("id").arg("-u"))?.trim() != "0" {
        bail!("run the command as root: sudo remotesync-server setup");
    }
    crate::tui::need_terminal()?;
    let gid = id("-g", "remotesync")
        .context("no remotesync user: install the remotesync-server package first")?;
    let etc = PathBuf::from(ETC);
    let secret = etc.join("github-client-secret");

    let existing = Config::load(config_path).ok();
    let a = existing
        .as_ref()
        .map(Answers::from_config)
        .unwrap_or_default();
    let have = |host: &str| Have {
        gh_secret: secret.exists(),
        cert: Path::new(&format!("/etc/letsencrypt/live/{host}/fullchain.pem")).exists(),
    };
    if existing.is_none() {
        println!("{BEFORE}\n\nPress Enter to continue, or Ctrl-C to stop.");
        std::io::stdin().read_line(&mut String::new())?;
    }
    let Some(a) = form(a.clone(), have(&a.host)).await? else {
        println!("Nothing changed.");
        return Ok(());
    };
    let have = have(&a.host);
    println!("Setting up {}:", a.host);

    if !a.gh_secret.is_empty() {
        write_file(&secret, &format!("{}\n", a.gh_secret), 0o640, Some(gid))?;
        ok("GitHub secret saved");
    }
    let addrs: Vec<String> = tokio::net::lookup_host((a.host.as_str(), 443))
        .await
        .map(|i| i.map(|s| s.ip().to_string()).collect())
        .unwrap_or_default();
    if addrs.is_empty() {
        bail!(
            "{} does not resolve yet: first create its DNS records (A, this machine's public IPv4 address, and AAAA for its IPv6 address if it has one)",
            a.host
        );
    }
    ok(&format!("DNS: {} → {}", a.host, addrs.join(", ")));

    // Before certbot: its challenge comes in on port 80.
    if firewall()? {
        ok(&format!(
            "firewall: TCP 80, 443, UDP {QAD_PORT}, {}, {} open",
            crate::config::PUNCH_PORTS[0],
            crate::config::PUNCH_PORTS[1]
        ));
    }

    let live = format!("/etc/letsencrypt/live/{}", a.host);
    if !have.cert {
        println!("  … obtaining the certificate (about one minute)");
        run_cmd(Command::new("certbot").args([
            "certonly",
            "--non-interactive",
            "--agree-tos",
            "--email",
            &a.email,
            "--standalone",
            "--deploy-hook",
            HOOK,
            "-d",
            &a.host,
        ]))
        .context("certbot failed: check that TCP 80 is open in the cloud firewall, and that the DNS record points to this machine")?;
    } else {
        // Copy it where the service can read it (also renewal's job).
        run_cmd(Command::new(HOOK).env("RENEWED_LINEAGE", &live))?;
    }
    ok("certificate (renewed automatically)");

    if config_path.exists() {
        std::fs::copy(config_path, config_path.with_extension("toml.bak"))?;
    }
    let text = render_config(&a);
    // Never write a config the server would refuse.
    toml::from_str::<Config>(&text)?.check()?;
    write_file(config_path, &text, 0o640, Some(gid))?;
    ok(&format!("config: {}", config_path.display()));

    run_cmd(Command::new("systemctl").args(["enable", "remotesync-server"]))?;
    run_cmd(Command::new("systemctl").args(["restart", "remotesync-server"]))?;
    let sock = Path::new(crate::admin::DEFAULT_SOCKET);
    let mut up = false;
    for _ in 0..50 {
        tokio::time::sleep(Duration::from_millis(200)).await;
        if tokio::net::UnixStream::connect(sock).await.is_ok() {
            up = true;
            break;
        }
    }
    if !up {
        let log = run_cmd(Command::new("journalctl").args([
            "-u",
            "remotesync-server",
            "-n",
            "20",
            "--no-pager",
        ]))
        .unwrap_or_default();
        bail!("the server did not start:\n{log}");
    }
    ok("server running");

    let api = format!("https://{}", a.host);
    println!(
        "\nSetup complete. Devices sign in with the server {api}\n\
         (GitHub app callback: {api}/v1/oauth/github)\n\
         \nEnter: administration TUI · q: quit"
    );
    let mut line = String::new();
    std::io::stdin().read_line(&mut line)?;
    if line.trim() == "q" {
        return Ok(());
    }
    crate::tui::run(sock).await
}

#[cfg(test)]
mod tests {
    use super::*;

    fn answers() -> Answers {
        Answers {
            host: "sync.example.org".into(),
            email: "me@example.org".into(),
            gh_id: "Ov23li0123".into(),
            gh_secret: "s".into(),
            org: "my-lab".into(),
            limits: None,
        }
    }

    #[test]
    fn config_is_valid_and_round_trips() {
        let a = answers();
        let text = render_config(&a);
        let c: Config = toml::from_str(&text).unwrap();
        c.check().unwrap();
        assert_eq!(c.public_url, "https://sync.example.org");
        assert_eq!(c.callback_url(), "https://sync.example.org/v1/oauth/github");
        assert_eq!(c.relay.as_ref().unwrap().url, "https://sync.example.org");
        assert!(c.cert.is_some());
        let back = Answers::from_config(&c);
        assert_eq!((back.host, back.gh_id, back.org), (a.host, a.gh_id, a.org));
        // No org: any GitHub user.
        let c: Config = toml::from_str(&render_config(&Answers {
            org: String::new(),
            ..answers()
        }))
        .unwrap();
        assert_eq!(c.github.unwrap().org, None);
    }

    #[test]
    fn checks_and_keeps_secrets() {
        let have = Have::default();
        assert_eq!(answers().check(have), None);
        let bad = |f: fn(&mut Answers)| {
            let mut a = answers();
            f(&mut a);
            a.check(have)
        };
        assert!(bad(|a| a.host = "localhost".into()).is_some());
        assert!(bad(|a| a.host = "a.b\"c".into()).is_some());
        assert!(bad(|a| a.gh_secret.clear()).is_some());
        assert!(bad(|a| a.gh_id = "x\" = 1".into()).is_some());
        // Re-run: empty secrets keep the saved ones; no email once there's a certificate.
        let mut a = answers();
        a.gh_secret.clear();
        a.email.clear();
        let have = Have {
            gh_secret: true,
            cert: true,
        };
        assert_eq!(a.check(have), None);
    }

    #[test]
    fn form_edits_and_applies_only_when_valid() {
        let mut f = Form {
            a: Answers::default(),
            have: Have::default(),
            sel: 0,
            error: None,
        };
        for c in "sync.example.org".chars() {
            f.on_key(KeyCode::Char(c), false);
        }
        f.on_key(KeyCode::Backspace, false);
        assert_eq!(f.a.host, "sync.example.or");
        f.sel = FIELDS.len();
        assert!(f.on_key(KeyCode::Enter, false).is_none());
        assert!(f.error.is_some());
        f.a = answers();
        assert!(matches!(f.on_key(KeyCode::Enter, false), Some(Done::Apply)));
        assert!(matches!(f.on_key(KeyCode::Esc, false), Some(Done::Cancel)));
    }
}
