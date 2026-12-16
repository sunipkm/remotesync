//! What the account server says, kept apart from the user's settings
//! (`config.toml`): the account's devices and collaborators ([`Peer`],
//! [`Person`]) with their roles, and what the server said about this
//! device's account ([`AccountFacts`]). Stored in `<home>/state.redb`
//! (redb: crash-safe transactions), one row per device and person.
//!
//! The file is opened for each load and save, never held: RemoteSync's
//! other processes (a terminal command while the daemon runs) take turns.
//!
//! In memory it's all on [`Config`], as before: [`Config::load`] reads both
//! files and [`Config::save`] writes both. Lists older versions kept in
//! `config.toml` move here the first time.

use std::path::Path;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use redb::{ReadableDatabase, ReadableTable, TableDefinition};
use remotesync_coord::proto::Role;
use serde::{Deserialize, Serialize};

use crate::config::{AccountConfig, Config, Peer, Person};

const FILE: &str = "state.redb";

type Def = TableDefinition<'static, &'static str, &'static [u8]>;
/// Device ID → [`Peer`].
const PEERS: Def = TableDefinition::new("peers");
/// Account ID → [`Person`].
const PEOPLE: Def = TableDefinition::new("people");
/// [`ME`] → [`AccountFacts`].
const ACCOUNT: Def = TableDefinition::new("account");
const ME: &str = "me";

/// How long to wait for another RemoteSync process to finish with the file.
const WAIT: Duration = Duration::from_secs(3);

/// What the server said about this device's account.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct AccountFacts {
    pub login: Option<String>,
    pub id: Option<u64>,
    pub listed: bool,
    pub role: Role,
    #[serde(default)]
    pub key: Option<String>,
    #[serde(default)]
    pub caps: Option<remotesync_coord::caps::Signed>,
    #[serde(default)]
    pub caps_key: Option<String>,
    #[serde(default)]
    pub caps_confirmed_ms: i64,
}

impl AccountFacts {
    fn of(a: &AccountConfig) -> AccountFacts {
        AccountFacts {
            login: a.login.clone(),
            id: a.id,
            listed: a.listed,
            role: a.role,
            key: a.key.clone(),
            caps: a.caps.clone(),
            caps_key: a.caps_key.clone(),
            caps_confirmed_ms: a.caps_confirmed_ms,
        }
    }

    fn apply(&self, a: &mut AccountConfig) {
        a.login = self.login.clone();
        a.id = self.id;
        a.listed = self.listed;
        a.role = self.role;
        a.key = self.key.clone();
        a.caps = self.caps.clone();
        a.caps_key = self.caps_key.clone();
        a.caps_confirmed_ms = self.caps_confirmed_ms;
    }
}

fn open(home: &Path) -> Result<redb::Database> {
    let path = home.join(FILE);
    let start = std::time::Instant::now();
    let db = loop {
        match redb::Database::create(&path) {
            Ok(db) => break db,
            Err(redb::DatabaseError::DatabaseAlreadyOpen) if start.elapsed() < WAIT => {
                std::thread::sleep(Duration::from_millis(20));
            }
            Err(redb::DatabaseError::DatabaseAlreadyOpen) => {
                bail!("{} is in use by another RemoteSync", path.display())
            }
            Err(e) => return Err(e).with_context(|| format!("opening {}", path.display())),
        }
    };
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600));
    }
    Ok(db)
}

fn rows<R: for<'a> Deserialize<'a>>(
    tx: &redb::ReadTransaction,
    def: Def,
) -> Result<Vec<(String, R)>> {
    let t = match tx.open_table(def) {
        Ok(t) => t,
        Err(redb::TableError::TableDoesNotExist(_)) => return Ok(Vec::new()),
        Err(e) => return Err(e.into()),
    };
    let mut out = Vec::new();
    for row in t.iter()? {
        let (k, v) = row?;
        // A row this version can't read is skipped, not fatal.
        if let Ok(r) = serde_json::from_slice(v.value()) {
            out.push((k.value().to_string(), r));
        }
    }
    Ok(out)
}

/// Fills `cfg`'s lists from the file, if there is one: whether there was.
pub fn load(home: &Path, cfg: &mut Config) -> Result<bool> {
    if !home.join(FILE).exists() {
        return Ok(false);
    }
    let db = open(home)?;
    let tx = db.begin_read()?;
    cfg.peers = rows::<Peer>(&tx, PEERS)?
        .into_iter()
        .map(|(_, p)| p)
        .collect();
    cfg.people = rows::<Person>(&tx, PEOPLE)?
        .into_iter()
        .map(|(_, p)| p)
        .collect();
    let facts = rows::<AccountFacts>(&tx, ACCOUNT)?
        .into_iter()
        .find(|(k, _)| k == ME)
        .map(|(_, f)| f);
    if let (Some(f), Some(a)) = (facts, cfg.account.as_mut()) {
        f.apply(a);
    }
    Ok(true)
}

/// Writes `cfg`'s lists, replacing what the file had.
pub fn save(home: &Path, cfg: &Config) -> Result<()> {
    std::fs::create_dir_all(home)?;
    let db = open(home)?;
    let tx = db.begin_write()?;
    {
        let put = |def: Def, rows: Vec<(String, Vec<u8>)>| -> Result<()> {
            tx.delete_table(def)?;
            let mut t = tx.open_table(def)?;
            for (k, v) in rows {
                t.insert(k.as_str(), v.as_slice())?;
            }
            Ok(())
        };
        put(
            PEERS,
            cfg.peers
                .iter()
                .map(|p| Ok((p.id.clone(), serde_json::to_vec(p)?)))
                .collect::<Result<_>>()?,
        )?;
        put(
            PEOPLE,
            cfg.people
                .iter()
                .map(|p| Ok((p.id.clone(), serde_json::to_vec(p)?)))
                .collect::<Result<_>>()?,
        )?;
        put(
            ACCOUNT,
            cfg.account
                .as_ref()
                .map(|a| Ok((ME.to_string(), serde_json::to_vec(&AccountFacts::of(a))?)))
                .into_iter()
                .collect::<Result<_>>()?,
        )?;
    }
    tx.commit()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Relation;

    #[test]
    fn lists_live_apart_from_the_settings() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path();
        // An older config.toml, with the lists in it.
        let mut old = Config {
            name: "box".into(),
            ..Config::default()
        };
        old.peers.push(Peer {
            id: "aa".into(),
            name: "laptop".into(),
            relation: Relation::Device,
            role: Role::Sender,
            ..Default::default()
        });
        old.people.push(Person {
            id: "7".into(),
            name: "ann".into(),
            devices: vec!["aa".into()],
        });
        old.account = Some(AccountConfig {
            server: "https://s".into(),
            login: Some("ann".into()),
            id: Some(7),
            listed: true,
            role: Role::Receiver,
            ..Default::default()
        });
        let text = toml::to_string_pretty(&OldConfig(&old)).unwrap();
        std::fs::write(home.join("config.toml"), text).unwrap();

        // Loaded: the lists move to state.redb, out of config.toml.
        let cfg = Config::load(home).unwrap();
        assert_eq!(cfg.peers, old.peers);
        assert_eq!(cfg.people, old.people);
        assert_eq!(cfg.account, old.account);
        let toml_now = std::fs::read_to_string(home.join("config.toml")).unwrap();
        assert!(
            !toml_now.contains("laptop") && !toml_now.contains("ann"),
            "{toml_now}"
        );
        assert!(toml_now.contains("https://s") && toml_now.contains("box"));
        assert!(home.join(FILE).exists());

        // And read back from there.
        let again = Config::load(home).unwrap();
        assert_eq!(again.peers, old.peers);
        assert_eq!(again.account, old.account);

        // Signed out: the account's facts go too.
        let mut out = again;
        out.account = None;
        out.peers.clear();
        out.save(home).unwrap();
        let after = Config::load(home).unwrap();
        assert!(after.peers.is_empty() && after.account.is_none());
    }

    /// Writes a config the way versions before state.redb did: lists and
    /// all.
    struct OldConfig<'a>(&'a Config);

    impl Serialize for OldConfig<'_> {
        fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
            use serde::ser::SerializeStruct;
            let c = self.0;
            let mut st = s.serialize_struct("Config", 5)?;
            st.serialize_field("name", &c.name)?;
            st.serialize_field("download_dir", &c.download_dir)?;
            st.serialize_field("peers", &c.peers)?;
            st.serialize_field("people", &c.people)?;
            #[derive(Serialize)]
            struct A<'a> {
                server: &'a str,
                login: &'a Option<String>,
                id: &'a Option<u64>,
                listed: bool,
                role: Role,
            }
            let a = c.account.as_ref().unwrap();
            st.serialize_field(
                "account",
                &A {
                    server: &a.server,
                    login: &a.login,
                    id: &a.id,
                    listed: a.listed,
                    role: a.role,
                },
            )?;
            st.end()
        }
    }
}
