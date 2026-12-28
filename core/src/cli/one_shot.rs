//! The one-shot commands: run by this process, or by the user's running
//! RemoteSync for the CLI.

use std::io::{BufRead, Write};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Result, bail};
use clap::Parser;

use super::args::{AccountCmd, Cli, Cmd, StreamCmd, TunnelCmd};
use super::{devices, files, messages, runtime, tunnels};
use crate::Locked;
use crate::node::{self, Answer, Node, Target};
use crate::term::outln;
use crate::{config, discovery, ipc};

/// The account's devices, as (name, short ID, platform): from the running
/// RemoteSync, or else from the account server (a second).
pub(crate) fn account_devices() -> Result<Vec<(String, String, String)>> {
    let home = config::home_dir();
    let from_list = |devices: &serde_json::Value| -> Vec<(String, String, String)> {
        devices
            .as_array()
            .into_iter()
            .flatten()
            .map(|d| {
                let s = |k: &str| d[k].as_str().unwrap_or_default().to_string();
                (s("name"), s("shortId"), s("platform"))
            })
            .collect()
    };
    if let Ok(state) =
        crate::api::client::Remote::new(&home).call("get_state", serde_json::json!({}))
    {
        let devices = state.pointer("/account/devices");
        return Ok(from_list(devices.unwrap_or(&serde_json::Value::Null)));
    }
    let rt = runtime()?;
    let node = Node::new(home, rt.handle().clone())?;
    if node.config.locked().account.is_none() {
        bail!("not signed in (rss auth login)");
    }
    node.account.locked().passive = true;
    rt.block_on(async {
        node.start_account();
        node.account_ready(Duration::from_secs(10)).await;
        let devices = crate::api::dto::account(&node).devices;
        node.close_account().await;
        Ok(devices
            .into_iter()
            .map(|d| (d.name, d.short_id, d.platform))
            .collect())
    })
}

/// A one-shot command, by the running app or daemon when there is one.
pub(super) fn run_one_shot(home: PathBuf, mut cmd: Cmd) -> Result<()> {
    // `account caps <device> -`: the standard input is this
    // process's, so it is read here, wherever the command runs.
    let mut stdin_text = None;
    if let Cmd::Account {
        cmd: Some(AccountCmd::Caps {
            json: Some(json), ..
        }),
    } = &mut cmd
        && json.as_str() == "-"
    {
        let text = std::io::read_to_string(std::io::stdin())?;
        json.clone_from(&text);
        stdin_text = Some(text);
    }
    // Through the running app or daemon when there is one: its live
    // connections, and no second instance of this device.
    if in_session(&cmd)
        && let Some(code) = crate::term::run_in_session(&home, stdin_text)
    {
        std::process::exit(code);
    }
    let rt = runtime()?;
    let node = Node::new(home, rt.handle().clone())?;
    rt.block_on(async {
        let r = one_shot(node.clone(), cmd).await;
        node.close_account().await;
        r
    })
}

/// Answers prompts for one-shot CLI commands on stdin.
fn stdin_prompts(node: &Arc<Node>) {
    let weak = Arc::downgrade(node);
    node.set_prompt_hook(move |p| {
        let weak = weak.clone();
        std::thread::spawn(move || {
            let question = format!("{} — accept? [y/N] ", ipc::describe_prompt(&p.kind));
            eprint!("{question}");
            let _ = std::io::stderr().flush();
            let mut line = String::new();
            let _ = std::io::stdin().lock().read_line(&mut line);
            let answer = match line.trim().to_lowercase().as_str() {
                "y" | "yes" => Answer::Accept(None),
                _ => Answer::Reject,
            };
            if let Some(node) = weak.upgrade() {
                node.answer(p.id, answer);
            }
        });
    });
}

/// Turns a CLI argument into a target: a person ("@login", or "me"), or a
/// device by name or ID prefix (giving mDNS a moment to find it).
pub(super) async fn resolve_target(node: &Arc<Node>, query: &str) -> Result<Target> {
    if (query.starts_with('@') || query.eq_ignore_ascii_case("me"))
        && let Some(p) = node.find_person(query)
    {
        return Ok(Target::Person(p));
    }
    let id = paired_id(node, query)?;
    wait_for(node, &id, 1.0).await;
    Ok(Target::Device(id))
}

pub(super) async fn wait_for(node: &Arc<Node>, id: &str, secs: f32) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs_f32(secs);
    while tokio::time::Instant::now() < deadline {
        if node.discovered.locked().contains_key(id) {
            return;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

/// A chat message by ID or unambiguous ID prefix (as `history` shows).
pub(super) fn chat_message(node: &Node, peer: &str, query: &str) -> Result<String> {
    let mut chat = node.chat.locked();
    let ids: Vec<String> = chat
        .messages(peer)
        .iter()
        .filter(|m| m.id.starts_with(query))
        .map(|m| m.id.clone())
        .collect();
    match ids.as_slice() {
        [one] => Ok(one.clone()),
        [] => bail!("no message {query:?}"),
        _ => bail!("{query:?} matches several messages; give more of the ID"),
    }
}

pub(super) fn paired_id(node: &Node, query: &str) -> Result<String> {
    match node.find_device(query) {
        Some(id) => Ok(id),
        None => bail!("no device matches {query:?} (see `remotesync devices`)"),
    }
}

/// The account of the collaborator `login` (`@` before it or not).
pub(super) fn collaborator(node: &Node, login: &str) -> Result<u64> {
    let login = login.trim_start_matches('@');
    let cfg = node.config.locked();
    let me = cfg.account.as_ref().and_then(|a| a.id);
    cfg.people
        .iter()
        .filter(|p| p.name.eq_ignore_ascii_case(login))
        .filter_map(|p| p.id.parse().ok())
        .find(|id| me != Some(*id))
        .ok_or_else(|| anyhow::anyhow!("@{login} is not one of your collaborators"))
}

async fn one_shot(node: Arc<Node>, cmd: Cmd) -> Result<()> {
    stdin_prompts(&node);
    // Before discovery starts, which delivers waiting messages to the
    // devices it finds.
    node.leaves_chats.store(
        !matches!(
            cmd,
            Cmd::Msg { .. }
                | Cmd::History { .. }
                | Cmd::Sync
                | Cmd::AcceptFile { .. }
                | Cmd::DeclineFile { .. }
        ),
        std::sync::atomic::Ordering::Relaxed,
    );
    let needs_discovery = matches!(
        cmd,
        Cmd::Devices { .. }
            | Cmd::Speedtest { .. }
            | Cmd::Ls { .. }
            | Cmd::Push { .. }
            | Cmd::Pull { .. }
            | Cmd::Msg { .. }
            | Cmd::Find { .. }
            | Cmd::AcceptFile { .. }
            | Cmd::DeclineFile { .. }
            | Cmd::Sync
            | Cmd::Tunnel {
                device: Some(_),
                ..
            }
            | Cmd::Tunnel {
                cmd: Some(TunnelCmd::Collaborators { .. }),
                ..
            }
            | Cmd::Forward { .. }
            | Cmd::Stream {
                cmd: Some(StreamCmd::Upload { .. }),
            }
    );
    if needs_discovery && let Err(e) = discovery::start(&node, None) {
        log::warn!("mDNS unavailable: {e:#}");
    }
    // Reach the account's devices anywhere, without standing in for the
    // running app (see `account::State::passive`). Except a standalone
    // `forward`: it runs only with no app or daemon here (else it goes
    // through them), and forwards to other devices need it reachable.
    node.account.locked().passive = !matches!(cmd, Cmd::Forward { .. });
    let needs_account =
        needs_discovery || matches!(cmd, Cmd::Account { .. } | Cmd::Logout | Cmd::Probe { .. });
    if needs_account && node.config.locked().account.is_some() {
        node.start_account();
        node.account_ready(Duration::from_secs(10)).await;
    }
    let is_msg = matches!(cmd, Cmd::Msg { .. });
    let changes_config = matches!(
        cmd,
        Cmd::Login { .. }
            | Cmd::Logout
            | Cmd::Account { .. }
            | Cmd::Share { .. }
            | Cmd::Stream {
                cmd: Some(
                    StreamCmd::Repository { .. }
                        | StreamCmd::Staging { .. }
                        | StreamCmd::Handover { .. }
                        | StreamCmd::Memory { .. }
                        | StreamCmd::Room { .. }
                        | StreamCmd::Rate { .. }
                        | StreamCmd::Watch { .. }
                        | StreamCmd::Unwatch { .. }
                ),
            }
            | Cmd::Msg { .. }
            | Cmd::AcceptFile { .. }
            | Cmd::DeclineFile { .. }
            | Cmd::Tunnel {
                cmd: Some(
                    TunnelCmd::Allow { .. }
                        | TunnelCmd::Deny { .. }
                        | TunnelCmd::Collaborators { .. }
                ),
                ..
            }
    );
    let result = one_shot_inner(&node, cmd).await;
    discovery::shutdown(&node);
    // `msg` writes chat history even when delivery fails, and a running
    // instance must learn about undelivered messages to retry them.
    if changes_config && (result.is_ok() || is_msg) {
        // Let a running GUI/daemon sharing this home pick up the change.
        let _ = ipc::request(&node.home, &ipc::IpcRequest::Reload);
    }
    result
}

/// The commands the user's running RemoteSync runs for the CLI.
fn in_session(cmd: &Cmd) -> bool {
    matches!(
        cmd,
        Cmd::Id
            | Cmd::Login { .. }
            | Cmd::Logout
            | Cmd::Probe { .. }
            | Cmd::Speedtest { .. }
            | Cmd::Account { .. }
            | Cmd::SshConfig { .. }
            | Cmd::Devices { .. }
            | Cmd::Ls { .. }
            | Cmd::Find { .. }
            | Cmd::Push { .. }
            | Cmd::Pull { .. }
            | Cmd::Msg { .. }
            | Cmd::History { .. }
            | Cmd::Sync
            | Cmd::AcceptFile { .. }
            | Cmd::DeclineFile { .. }
            | Cmd::Share { .. }
            | Cmd::Stream {
                cmd: None
                    | Some(
                        StreamCmd::Status
                            | StreamCmd::Repository { .. }
                            | StreamCmd::Staging { .. }
                            | StreamCmd::Handover { .. }
                            | StreamCmd::Memory { .. }
                            | StreamCmd::Room { .. }
                            | StreamCmd::Rate { .. }
                            | StreamCmd::Watch { .. }
                            | StreamCmd::Unwatch { .. }
                            | StreamCmd::Upload { .. }
                    ),
            }
            | Cmd::Tunnel { cmd: Some(_), .. }
    )
}

/// Runs a CLI's command (its arguments, as typed in `cwd`) on this running
/// node, its output streamed back over `conn` (see `term::run_in_session`).
pub(crate) fn serve_cli(
    node: Arc<Node>,
    conn: impl Write + Send + 'static,
    args: Vec<String>,
    cwd: PathBuf,
    proofs: crate::proof::Proofs,
) {
    let conn = std::sync::Mutex::new(conn);
    let send = Arc::new(move |line: &crate::term::CliLine| {
        let mut s = serde_json::to_string(line).unwrap_or_default();
        s.push('\n');
        conn.locked().write_all(s.as_bytes()).is_ok()
    });
    let fail = |msg: String, code: i32| {
        send(&crate::term::CliLine::Err(msg));
        send(&crate::term::CliLine::Exit(code));
    };
    if let Err(e) = crate::proof::check(&crate::proof::from_args(&args, &cwd), &proofs) {
        return fail(format!("error: {e}\n"), 1);
    }
    let cmd = match Cli::try_parse_from(&args) {
        Ok(Cli { cmd: Some(cmd), .. }) if in_session(&cmd) => cmd,
        Ok(_) => {
            return fail(
                "error: not a command RemoteSync runs for the CLI\n".into(),
                2,
            );
        }
        Err(e) => return fail(e.to_string(), 2),
    };
    // The command's name only: its arguments may hold a token.
    log::info!("CLI: {}", args.get(1).map_or("", String::as_str));
    let s = send.clone();
    let caller = Arc::new(crate::term::Caller::new(cwd, move |stream, text| {
        s(&match stream {
            crate::term::Stream::Out => crate::term::CliLine::Out(text.into()),
            crate::term::Stream::Err => crate::term::CliLine::Err(text.into()),
        })
    }));
    let r = node
        .waits
        .block_on(crate::term::scope(caller, one_shot_inner(&node, cmd)));
    match r {
        None => fail(format!("error: {ENDED}\n"), 1),
        Some(Ok(())) => {
            send(&crate::term::CliLine::Exit(0));
        }
        Some(Err(e)) => fail(format!("error: {e:#}\n"), 1),
    }
}

/// What a command hears if RemoteSync ends while it runs.
pub(crate) const ENDED: &str = "RemoteSync stopped before the command completed";

/// Runs `cmd` on `node`: this process's, or the running RemoteSync's.
async fn one_shot_inner(node: &Arc<Node>, cmd: Cmd) -> Result<()> {
    match cmd {
        Cmd::Login {
            server,
            key,
            code,
            github_token,
        } => crate::account_cli::login(node, server, key, code, github_token).await?,
        Cmd::Logout => crate::account_cli::logout(node).await,
        Cmd::Account { cmd } => crate::account_cli::run(node, cmd).await?,
        Cmd::Probe { device, mb } => crate::account_cli::probe(node, &device, mb).await?,
        Cmd::Speedtest { device, mb } => devices::speedtest(node, &device, mb).await?,
        Cmd::Id => devices::id(node),
        Cmd::Devices { wait, ssh } => devices::devices(node, wait, ssh).await,
        Cmd::Tunnel { cmd: Some(c), .. } => tunnels::settings(node, c).await?,
        Cmd::Tunnel {
            cmd: None,
            device: Some(device),
            port: Some(port),
        } => tunnels::tunnel(node, &device, port).await?,
        Cmd::Tunnel { .. } => {
            bail!("usage: remotesync tunnel <device> <port>, or tunnel allow|deny|status")
        }
        Cmd::Forward { lan, rule } => tunnels::forward(node, lan, &rule).await?,
        Cmd::SshConfig { print } => outln!("{}", node.ssh_config(print)?),
        Cmd::Sync => devices::sync(node).await,
        Cmd::AcceptFile { device, message } => {
            messages::accept_file(node, &device, &message).await?
        }
        Cmd::DeclineFile { device, message } => {
            messages::decline_file(node, &device, &message).await?
        }
        Cmd::Find {
            device,
            query,
            path,
            all,
        } => files::find(node, &device, &query, &path, all).await?,
        Cmd::Ls { device, path, all } => files::ls(node, &device, &path, all).await?,
        Cmd::Push {
            target,
            paths,
            to,
            delete,
            include_ignored,
        } => {
            let opts = node::SyncOpts {
                delete,
                include_ignored,
            };
            files::push(node, &target, paths, to, opts).await?;
        }
        Cmd::Pull {
            device,
            paths,
            to,
            delete,
            include_ignored,
        } => {
            let opts = node::SyncOpts {
                delete,
                include_ignored,
            };
            files::pull(node, &device, paths, to, opts).await?;
        }
        Cmd::Msg { device, text, file } => messages::msg(node, &device, text, file).await?,
        Cmd::History { device, limit } => messages::history(node, &device, limit)?,
        Cmd::Share { cmd } => files::share(node, cmd)?,
        Cmd::Stream {
            cmd:
                Some(StreamCmd::Upload {
                    device,
                    name,
                    folder,
                }),
        } => crate::stream::upload(node, &device, &name, folder).await?,
        Cmd::Stream { cmd } => crate::stream::cli(node, cmd.unwrap_or(StreamCmd::Status))?,
        Cmd::Gui
        | Cmd::Send { .. }
        | Cmd::Daemon { .. }
        | Cmd::Service { .. }
        | Cmd::Agent
        | Cmd::LoginScreen { .. }
        | Cmd::Tui
        | Cmd::Completions { .. }
        | Cmd::GenDocs { .. }
        | Cmd::Rss { .. }
        | Cmd::Prompts
        | Cmd::Accept { .. }
        | Cmd::Reject { .. }
        | Cmd::Integrate { .. }
        | Cmd::Update(_)
        | Cmd::Autostart { .. } => bail!("handled before connecting"),
    }
    Ok(())
}
