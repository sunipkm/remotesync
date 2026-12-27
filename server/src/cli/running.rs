//! The administration commands while the server runs: it carries them out,
//! asked through its admin socket.

use anyhow::{Result, bail};
use remotesync_server::admin::{AccountView, Request, Snapshot, ask};
use remotesync_server::config::Config;

use super::{Cmd, OrgCmd, banned_id, device_key, org_role, print_bans, read_token};

/// Runs an admin command through the running server (acting at once).
/// `None` when the server isn't running.
pub fn through_server(cfg: &Config, cmd: &Cmd) -> Result<Option<()>> {
    let Some(sock) = &cfg.admin_socket else {
        return Ok(None);
    };
    let rt = tokio::runtime::Runtime::new()?;
    let Some((snap, _)) = rt.block_on(ask(sock, None))? else {
        return Ok(None);
    };
    if show(cmd, &snap)? {
        return Ok(Some(()));
    }
    if let Some(req) = plain_request(cmd, &snap)? {
        match rt.block_on(ask(sock, Some(req)))? {
            Some((_, Some(message))) => println!("{message}"),
            _ => bail!("the server did not answer"),
        }
        return Ok(Some(()));
    }
    let req = match cmd {
        Cmd::Revoke { login } => Request::RevokeAccount {
            account: find(&snap, login)?.id,
        },
        Cmd::DeleteAccount { login } => Request::DeleteAccount {
            account: find(&snap, login)?.id,
        },
        Cmd::Backup { keep } => {
            if let Some((_, Some(message))) =
                rt.block_on(ask(sock, Some(Request::Backup { keep: *keep })))?
            {
                println!("{message}");
            }
            return Ok(Some(()));
        }
        Cmd::Serve
        | Cmd::Tui { .. }
        | Cmd::Setup
        | Cmd::Update { .. }
        | Cmd::GithubToken { .. }
        | Cmd::Completions { .. }
        | Cmd::GenDocs { .. } => return Ok(None),
        Cmd::Service { .. }
        | Cmd::Key { .. }
        | Cmd::Ban { .. }
        | Cmd::Unban { .. }
        | Cmd::Bans
        | Cmd::Accounts
        | Cmd::Devices { .. }
        | Cmd::Stats { .. }
        | Cmd::RotateCapsKey
        | Cmd::Owner { .. }
        | Cmd::Org { .. }
        | Cmd::Device { .. } => {
            bail!("answered above")
        }
    };
    if let Some((_, Some(message))) = rt.block_on(ask(sock, Some(req)))? {
        println!("{message}; associated devices are disconnected.");
    }
    Ok(Some(()))
}

/// Prints what the server's state `snap` answers by itself; whether it
/// answers `cmd`.
fn show(cmd: &Cmd, snap: &Snapshot) -> Result<bool> {
    match cmd {
        Cmd::Bans => {
            print_bans(&snap.bans);
        }
        Cmd::Org { cmd: OrgCmd::List } => {
            if snap.orgs.is_empty() {
                println!("No organization: any GitHub user may sign in.");
            }
            for o in &snap.orgs {
                let id = if o.id == 0 {
                    "(not looked up yet)".to_string()
                } else {
                    o.id.to_string()
                };
                println!(
                    "{:<24} {:>20}  {} member(s){}",
                    o.login,
                    id,
                    o.members,
                    if o.token { ", invitations on" } else { "" }
                );
                if !o.staff.is_empty() {
                    println!("    {}", o.staff.join(", "));
                }
            }
        }
        Cmd::Accounts => {
            for a in &snap.accounts {
                let online = a.devices.iter().filter(|d| d.connections > 0).count();
                println!(
                    "@{:<24} {:>16}  {} device(s), {online} online{}",
                    a.login,
                    a.id,
                    a.devices.len(),
                    if a.owner { "  owner" } else { "" }
                );
            }
        }
        Cmd::Devices { login } => {
            for d in find(snap, login)?.devices {
                let state = if d.connections > 0 {
                    "online"
                } else {
                    "offline"
                };
                println!(
                    "{}  {:<24} {:<8} {:<16} {}",
                    remotesync_server::short(&d.key, 16),
                    d.name,
                    state,
                    d.platform,
                    d.kind
                );
            }
        }
        Cmd::Stats { json } => {
            if *json {
                println!("{}", serde_json::to_string_pretty(&snap.stats)?);
            } else {
                print!("{}", remotesync_server::stats::report(&snap.stats, true));
            }
        }
        _ => return Ok(false),
    }
    Ok(true)
}

/// The request for a command whose reply is printed as it is.
fn plain_request(cmd: &Cmd, snap: &Snapshot) -> Result<Option<Request>> {
    Ok(match cmd {
        Cmd::Service { name } => Some(Request::CreateService { name: name.clone() }),
        Cmd::RotateCapsKey => Some(Request::RotateCapsKey),
        Cmd::Ban { login } => Some(Request::Ban {
            account: find(snap, login)?.id,
        }),
        Cmd::Unban { login } => Some(Request::Unban {
            account: banned_id(&snap.bans, login)?,
        }),
        Cmd::Owner { login, remove } => Some(Request::SetOwner {
            account: find(snap, login)?.id,
            owner: !remove,
        }),
        Cmd::Device { cmd } => {
            let (id, managed) = cmd.parts();
            let keys = snap
                .accounts
                .iter()
                .flat_map(|a| a.devices.iter().map(|d| d.key.as_str()));
            Some(Request::SetDeviceKind {
                key: device_key(keys, id)?,
                managed,
            })
        }
        Cmd::Key { cmd } => Some(cmd.request(find(snap, cmd.account())?.id)),
        Cmd::Org { cmd } => match cmd {
            OrgCmd::List => None,
            OrgCmd::Check { login } => Some(Request::CheckOrg {
                login: login.clone(),
            }),
            OrgCmd::Token { login, remove } => Some(Request::OrgToken {
                login: login.clone(),
                token: if *remove { None } else { Some(read_token()?) },
            }),
            OrgCmd::Role { org, login, role } => Some(Request::OrgRole {
                login: org.clone(),
                account: find(snap, login)?.id,
                role: org_role(role),
            }),
            OrgCmd::Add { login } => Some(Request::AddOrg {
                login: login.clone(),
            }),
            OrgCmd::Remove { login, yes } => {
                if !yes {
                    bail!(
                        "removing {login} signs out its members who have no other organization \
                         on this server: add --yes to confirm"
                    );
                }
                Some(Request::RemoveOrg {
                    login: login.clone(),
                })
            }
        },
        _ => None,
    })
}

/// The account with that ID or login.
fn find(snap: &Snapshot, login: &str) -> Result<AccountView> {
    let login = login.trim_start_matches('@');
    if let Some(a) = snap.accounts.iter().find(|a| a.id.to_string() == login) {
        return Ok(a.clone());
    }
    let mut named = snap
        .accounts
        .iter()
        .filter(|a| a.login.eq_ignore_ascii_case(login));
    match (named.next(), named.next()) {
        (Some(a), None) => Ok(a.clone()),
        (Some(_), Some(_)) => Err(anyhow::anyhow!(
            "more than one account is named @{login}; give its ID instead"
        )),
        (None, _) => Err(anyhow::anyhow!("no account @{login}")),
    }
}
