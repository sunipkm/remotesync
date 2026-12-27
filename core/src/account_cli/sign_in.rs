//! `remotesync login`, `remotesync logout` and `rss auth login`.

use std::sync::Arc;
use std::time::Duration;

use anyhow::{Result, bail};
use remotesync_coord::proto::DeviceStatus;

use crate::Locked;
use crate::account::Status;
use crate::cli::is_terminal_build;
use crate::identity;
use crate::node::Node;
use crate::term::outln;

/// `remotesync login`.
pub(crate) async fn login(
    node: &Arc<Node>,
    server: String,
    key: Option<String>,
    code: bool,
    github_token: Option<String>,
) -> Result<()> {
    use crate::account::SignInHow;
    let key = key.or_else(|| std::env::var("REMOTESYNC_ENROLL_KEY").ok());
    if key.is_some() && !is_terminal_build() {
        bail!(
            "an enrollment key enrolls only a managed device (remotesync-cli); \
             the app signs in through GitHub: remotesync login {server}"
        );
    }
    let how = match (key, github_token) {
        (Some(k), _) => SignInHow::Key(k),
        (None, Some(t)) => SignInHow::Token(t),
        (None, None) if code => SignInHow::Code,
        (None, None) => SignInHow::Browser,
    };
    node.sign_in_how(&server, how)?;
    wait_signed_in(node).await?;
    if is_terminal_build() && cfg!(target_os = "linux") && !crate::cliservice::enabled() {
        outln!("\nTo keep this device reachable from boot, run: remotesync service on");
    }
    Ok(())
}

/// `remotesync logout`.
pub(crate) async fn logout(node: &Arc<Node>) {
    if node.config.locked().account.is_none() {
        outln!("Not signed in.");
    } else {
        node.sign_out();
        // Let the sign-out reach the server.
        tokio::time::sleep(Duration::from_millis(500)).await;
        outln!("Signed out.");
    }
}

/// Waits for the sign-in to finish, printing the link to open if the
/// server asks for a browser sign-in.
async fn wait_signed_in(node: &Arc<Node>) -> Result<()> {
    let mut shown = false;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(15 * 60);
    loop {
        let (status, login, pending) = {
            let st = node.account.locked();
            (
                st.status.clone(),
                st.account.as_ref().map(|a| a.login.clone()),
                st.me
                    .as_ref()
                    .is_some_and(|m| m.status == DeviceStatus::Pending),
            )
        };
        match status {
            Status::SignIn(url) if !shown => {
                match node.account.locked().code.clone() {
                    Some(code) => outln!(
                        "One-time code: {code}\n\nOpen {url} on this or any other device, \
                         and enter the code.\n"
                    ),
                    None => outln!(
                        "To sign in, open this link in a browser on this or any other \
                         device:\n\n  {url}\n"
                    ),
                }
                outln!("Waiting…");
                shown = true;
            }
            Status::Online => {
                outln!("Signed in as @{}.", login.unwrap_or_default());
                if pending {
                    outln!(
                        "This device ({}, {}) is waiting for approval. On one of your devices, \
                         approve it under Devices, or run\n  remotesync account approve \"{}\"",
                        node.name(),
                        identity::short_id(node.id()),
                        node.name()
                    );
                }
                return Ok(());
            }
            Status::Denied(reason) => bail!("{reason}"),
            _ => {}
        }
        if tokio::time::Instant::now() > deadline {
            bail!("sign-in timed out");
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
}

/// `rss auth login`: asks for the server (unless known or given) and how
/// to sign in (unless told), then signs in through `remotesync login`.
pub(crate) fn rss_login(
    server: Option<String>,
    web: bool,
    with_token: bool,
    key: Option<String>,
) -> Result<i32> {
    use std::io::{BufRead, IsTerminal, Read, Write};
    let ask = |q: &str| -> Result<String> {
        eprint!("{q}");
        std::io::stderr().flush()?;
        let mut line = String::new();
        std::io::stdin().lock().read_line(&mut line)?;
        Ok(line.trim().to_string())
    };
    let known = crate::config::Config::load(&crate::config::home_dir())
        .ok()
        .and_then(|c| c.account.map(|a| a.server));
    let server = match server.or(known) {
        Some(s) => s,
        None => {
            let s = ask("? Server (e.g. https://sync.example.org): ")?;
            if s.is_empty() {
                bail!("no server given");
            }
            if s.contains("://") {
                s
            } else {
                format!("https://{s}")
            }
        }
    };
    let mut args = vec!["login".to_string(), server.clone()];
    let keys = is_terminal_build();
    if let Some(k) = key {
        args.extend(["--key".into(), k]);
    } else if with_token {
        let mut t = String::new();
        std::io::stdin().read_to_string(&mut t)?;
        args.extend(["--github-token".into(), t.trim().to_string()]);
    } else if web {
        args.push("--code".into());
    } else {
        if !std::io::stdin().is_terminal() {
            bail!("choose how to sign in: --web, --with-token (reading stdin) or --key KEY");
        }
        eprintln!("? Choose how to sign in to {server}:");
        eprintln!("  1. With a web browser: a code to enter on GitHub, on any device");
        eprintln!(
            "  2. Paste a GitHub token (scopes read:user, and read:org if the server requires an organization)"
        );
        if keys {
            eprintln!(
                "  3. An enrollment key from one of your devices (Devices → Add a Managed Device…, or `remotesync account key create`)"
            );
        }
        match ask("  Choose [1]: ")?.as_str() {
            "" | "1" => args.push("--code".into()),
            "2" => {
                let t = rpassword::prompt_password("? Paste your token (hidden): ")?;
                if t.trim().is_empty() {
                    bail!("no token given");
                }
                args.extend(["--github-token".into(), t.trim().to_string()]);
            }
            "3" if keys => {
                let k = ask("? Enrollment key (rsk_…): ")?;
                args.extend(["--key".into(), k]);
            }
            other => bail!("no choice {other:?}"),
        }
    }
    let mut argv = vec!["remotesync".to_string()];
    argv.extend(args);
    crate::cli::run_args(argv);
    Ok(0)
}
