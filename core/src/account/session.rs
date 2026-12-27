//! This device's session with the server, kept in a file of its own.

use std::path::Path;

use remotesync_net::identity;

const SESSION_FILE: &str = "session.token";

pub fn read_session(home: &Path) -> Option<String> {
    std::fs::read_to_string(home.join(SESSION_FILE))
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

pub(super) fn write_session(home: &Path, token: Option<&str>) {
    let path = home.join(SESSION_FILE);
    match token {
        Some(t) => {
            if let Err(e) = identity::write_private(&path, t.as_bytes()) {
                log::warn!("saving the session: {e:#}");
            }
        }
        None => {
            let _ = std::fs::remove_file(path);
        }
    }
}
