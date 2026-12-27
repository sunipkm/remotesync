//! Backups: a consistent copy of the running database.

use std::path::Path;

use anyhow::{Context, Result};
use redb::{Database, ReadableDatabase, ReadableTable};

use super::{ALL, Db, now_ms};

/// Keeps the database (session hashes, GitHub tokens) away from other
/// local users.
/// Where backups go: `backups/` beside the database.
pub fn backups_dir(database: &Path) -> std::path::PathBuf {
    database.parent().unwrap_or(Path::new(".")).join("backups")
}

/// A finished backup.
#[derive(Debug)]
pub struct Backup {
    pub path: std::path::PathBuf,
    pub records: usize,
    /// Older backups deleted to keep the count.
    pub pruned: usize,
}

impl Db {
    /// Copies the database, as it is at this moment, into a new file
    /// `dir/server-<UTC time>.redb` while the server keeps running: one read
    /// transaction sees a consistent snapshot. The copy is written beside
    /// its final name and renamed into place once committed, so a backup
    /// file is always whole. With `keep`, only the newest `keep` backups
    /// stay. Restore one by putting it in the database's place (server
    /// stopped).
    pub fn backup_into(&self, dir: &Path, keep: Option<usize>) -> Result<Backup> {
        std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
        restrict_dir(dir);
        let stamp = utc_stamp(now_ms());
        let mut n = 0;
        let (name, path) = loop {
            let name = match n {
                0 => format!("server-{stamp}.redb"),
                n => format!("server-{stamp}-{n}.redb"),
            };
            let path = dir.join(&name);
            if !path.exists() {
                break (name, path);
            }
            n += 1;
        };
        let part = dir.join(format!(".{name}.part"));
        let _ = std::fs::remove_file(&part);
        let records = (|| -> Result<usize> {
            let snap = self.0.begin_read()?;
            let out = Database::create(&part)?;
            restrict(&part);
            let w = out.begin_write()?;
            let mut records = 0;
            for def in ALL {
                let src = snap.open_table(def)?;
                let mut dst = w.open_table(def)?;
                for row in src.iter()? {
                    let (k, v) = row?;
                    dst.insert(k.value(), v.value())?;
                    records += 1;
                }
            }
            w.commit()?;
            Ok(records)
        })();
        let records = match records {
            Ok(n) => n,
            Err(e) => {
                let _ = std::fs::remove_file(&part);
                return Err(e.context(format!("writing {}", part.display())));
            }
        };
        std::fs::rename(&part, &path)?;
        let mut pruned = 0;
        if let Some(keep) = keep {
            let mut old: Vec<_> = std::fs::read_dir(dir)?
                .filter_map(|e| e.ok())
                .map(|e| e.file_name().to_string_lossy().into_owned())
                .filter(|n| n.starts_with("server-") && n.ends_with(".redb"))
                .collect();
            // The names sort by time.
            old.sort();
            let excess = old.len().saturating_sub(keep.max(1));
            for n in old.iter().take(excess) {
                if std::fs::remove_file(dir.join(n)).is_ok() {
                    pruned += 1;
                }
            }
        }
        Ok(Backup {
            path,
            records,
            pruned,
        })
    }
}

/// `YYYYMMDD-HHMMSS` in UTC.
pub(super) fn utc_stamp(ms: i64) -> String {
    let secs = ms.div_euclid(1000);
    let (days, rem) = (secs.div_euclid(86_400), secs.rem_euclid(86_400));
    // Days since 1970-01-01 to a civil date (H. Hinnant's algorithm).
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    format!(
        "{y:04}{m:02}{d:02}-{:02}{:02}{:02}",
        rem / 3600,
        rem % 3600 / 60,
        rem % 60
    )
}

fn restrict_dir(path: &Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700));
    }
    #[cfg(not(unix))]
    let _ = path;
}

pub(super) fn restrict(path: &Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
    }
    #[cfg(not(unix))]
    let _ = path;
}
