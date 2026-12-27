//! The administration commands while the server is not running: they open
//! its database.

use anyhow::{Result, bail};
use remotesync_server::{config::Config, db::Db};

use super::{Cmd, KeyCmd, OrgCmd, banned_id, device_key, org_role, print_bans};

/// Runs `cmd` on the database.
pub fn run(cfg: &Config, db: &Db, cmd: Cmd) -> Result<()> {
    match cmd {
        Cmd::Serve
        | Cmd::Tui { .. }
        | Cmd::Setup
        | Cmd::Update { .. }
        | Cmd::GithubToken { .. }
        | Cmd::Completions { .. }
        | Cmd::GenDocs { .. } => {
            bail!("handled before opening the database")
        }
        Cmd::Accounts => {
            for (a, n) in db.accounts()? {
                let tag = if a.owner { "  owner" } else { "" };
                println!("@{:<24} {:>16}  {n} device(s){tag}", a.login, a.id);
            }
        }
        Cmd::Devices { login } => {
            let a = find(db, &login)?;
            for d in db.devices(a.id)? {
                println!(
                    "{}  {:<24} {:<16} {}",
                    remotesync_server::short(&d.key, 16),
                    d.name,
                    d.platform,
                    db.device_kind(&d.key).unwrap_or_default()
                );
            }
        }
        Cmd::Device { cmd } => {
            let (id, managed) = cmd.parts();
            let mut keys = Vec::new();
            for (a, _) in db.accounts()? {
                keys.extend(db.devices(a.id)?.into_iter().map(|d| d.key));
            }
            let key = device_key(keys.iter().map(String::as_str), id)?;
            let (_, name) = db.set_device_user(&key, !managed)?;
            let kind = if managed { "managed" } else { "user" };
            println!("{name} is recorded as a {kind} device (the server is not running).");
        }
        Cmd::Revoke { login } => {
            let a = find(db, &login)?;
            db.delete_sessions_of_account(a.id)?;
            db.delete_keys_of_account(a.id)?;
            println!("Signed out @{} (the server is not running).", a.login);
        }
        Cmd::DeleteAccount { login } => {
            let a = find(db, &login)?;
            db.delete_account(a.id)?;
            println!("Deleted @{} (the server is not running).", a.login);
        }
        Cmd::Stats { json } => {
            let stats =
                remotesync_server::stats::Stats::new(db.stats_hours()?, db.stats_earlier()?);
            let view = stats.view(0, remotesync_server::stats::system(&cfg.database));
            if json {
                println!("{}", serde_json::to_string_pretty(&view)?);
            } else {
                print!("{}", remotesync_server::stats::report(&view, false));
            }
        }
        Cmd::Backup { keep } => {
            let b = db.backup_into(&remotesync_server::db::backups_dir(&cfg.database), keep)?;
            println!("{}", remotesync_server::app::backup_message(&b));
        }
        Cmd::Ban { login } => {
            let a = find(db, &login)?;
            db.delete_account(a.id)?;
            db.ban(a.id, &a.login)?;
            println!("Banned @{} (the server is not running).", a.login);
        }
        Cmd::Unban { login } => {
            let id = banned_id(&db.bans()?, &login)?;
            db.unban(id)?;
            println!("Lifted the ban on account {id}.");
        }
        Cmd::Bans => print_bans(&db.bans()?),
        Cmd::RotateCapsKey => {
            let key = db.rotate_caps_key()?;
            println!(
                "New Capability Signing Key: {}…, vouched for by the previous key (the server is not running).",
                remotesync_server::short(&key, 16)
            );
        }
        Cmd::Owner { login, remove } => {
            let a = db.set_owner(find(db, &login)?.id, !remove)?;
            println!(
                "@{} is {} (the server is not running).",
                a.login,
                if remove {
                    "no longer an Owner"
                } else {
                    "one of the server's Owners"
                }
            );
        }
        Cmd::Service { name } => {
            let a = db.create_service_account(&name)?;
            println!("Created service account @{} (ID {})", a.login, a.id);
        }
        Cmd::Org { cmd } => org(db, cmd)?,
        Cmd::Key { cmd } => key(cfg, db, cmd)?,
    }
    Ok(())
}

/// `org`: the organizations recorded in the database.
fn org(db: &Db, cmd: OrgCmd) -> Result<()> {
    match cmd {
        OrgCmd::List => {
            let orgs = db.orgs()?;
            let members = db.org_members()?;
            if orgs.is_empty() {
                println!("No organization recorded (the server is not running).");
            }
            for o in orgs {
                let n = members.get(&o.id).copied().unwrap_or(0);
                println!("{:<24} {:>20}  {n} member(s)", o.login, o.id);
            }
        }
        OrgCmd::Add { .. } => {
            bail!("adding an organization requires a GitHub lookup: start the server first")
        }
        OrgCmd::Token { .. } => {
            bail!("a token is checked with GitHub: start the server first")
        }
        OrgCmd::Check { .. } => {
            bail!("memberships are checked with GitHub: start the server first")
        }
        OrgCmd::Role { org, login, role } => {
            let o = db
                .orgs()?
                .into_iter()
                .find(|o| o.login.eq_ignore_ascii_case(&org))
                .ok_or_else(|| anyhow::anyhow!("no organization {org} recorded"))?;
            db.set_role(o.id, find(db, &login)?.id, org_role(&role), 0)?;
            println!(
                "@{login}: {role} of {} (the server is not running).",
                o.login
            );
        }
        OrgCmd::Remove { login, yes } => {
            if !yes {
                bail!(
                    "removing {login} signs out its members who have no other organization \
                     on this server: add --yes to confirm"
                );
            }
            let org = db
                .orgs()?
                .into_iter()
                .find(|o| o.login.eq_ignore_ascii_case(&login))
                .ok_or_else(|| anyhow::anyhow!("no organization {login} recorded"))?;
            let members = db.remove_org(org.id)?;
            let mut ended = 0;
            if !db.orgs()?.is_empty() {
                for account in members {
                    if db.memberships(account)?.is_empty() {
                        db.delete_sessions_of_account(account)?;
                        ended += 1;
                    }
                }
            }
            println!(
                "Removed {}; signed out {ended} account(s) without another organization \
                 (the server is not running).",
                org.login
            );
        }
    }
    Ok(())
}

/// `key`: an account's enrollment keys.
fn key(cfg: &Config, db: &Db, cmd: KeyCmd) -> Result<()> {
    use remotesync_server::app;
    let id = find(db, cmd.account())?.id;
    let out = match cmd {
        KeyCmd::Create {
            name,
            hours,
            role,
            manage,
            ..
        } => app::issue_key(db, &cfg.public_url, id, &name, hours, role, manage)?.message,
        KeyCmd::List { .. } => app::list_keys(db, id)?,
        KeyCmd::Revoke { key, .. } => app::revoke_key(db, id, &key)?,
    };
    println!("{out}");
    Ok(())
}

fn find(db: &Db, login: &str) -> Result<remotesync_coord::proto::Account> {
    match db.account_by_login(login.trim_start_matches('@'))? {
        Some(a) => Ok(a),
        None => bail!("no account @{login}"),
    }
}
