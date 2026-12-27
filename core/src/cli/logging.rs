//! The log: to stderr, and for the app and daemon to a file as well.

use std::io::Write;

/// Logs to `file` in `home`, besides stderr: for a program of the app's own
/// that runs beside it (remote desktop's viewer).
pub fn log_to(home: &std::path::Path, file: &str) {
    let mut logger = env_logger::Builder::from_env(
        env_logger::Env::default().default_filter_or("remotesync_core=info,remotesync=info"),
    );
    logger.format_target(false);
    if let Some(file) = open_log(home, file) {
        logger.target(env_logger::Target::Pipe(Box::new(Tee(file))));
    }
    let _ = logger.try_init();
}

pub const LOG_FILE: &str = "remotesync.log";
/// Size at which the log is rotated (to `remotesync.log.1`) at start-up.
const LOG_MAX: u64 = 4 * 1024 * 1024;

pub(super) fn open_log_file(home: &std::path::Path) -> Option<std::fs::File> {
    open_log(home, LOG_FILE)
}

pub(super) fn open_log(home: &std::path::Path, name: &str) -> Option<std::fs::File> {
    std::fs::create_dir_all(home).ok()?;
    let path = home.join(name);
    if std::fs::metadata(&path).is_ok_and(|m| m.len() > LOG_MAX) {
        let _ = std::fs::rename(&path, home.join(format!("{name}.1")));
    }
    std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .ok()
}

/// Writes log lines to both stderr and the log file.
pub(super) struct Tee(pub(super) std::fs::File);

impl Write for Tee {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        let _ = std::io::stderr().write_all(buf);
        self.0.write_all(buf)?;
        Ok(buf.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        let _ = std::io::stderr().flush();
        self.0.flush()
    }
}
