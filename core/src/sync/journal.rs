//! What a transfer created, for resuming or discarding an interrupted one.

use std::path::{Path, PathBuf};

use crate::fsutil;

/// What a transfer created on the receiving side, so an interrupted one
/// can be discarded (see [`Journal::discard`]). Files that already existed
/// and were updated are never listed: discarding never deletes them.
#[derive(Debug, Default)]
pub struct Journal {
    pub created_files: Vec<PathBuf>,
    pub created_dirs: Vec<PathBuf>,
    /// Partially received files kept for resuming.
    pub partials: Vec<PathBuf>,
    /// Top-level names used for this transfer's items when they had to be
    /// renamed (`Photos` → `Photos (2)`), so a resumed transfer continues
    /// into the same folder instead of starting a third copy.
    pub roots: std::collections::HashMap<String, String>,
    /// Every file this transfer wrote here, new or replaced (complete
    /// files only), in the order they arrived.
    pub received: Vec<PathBuf>,
}

impl Journal {
    pub fn is_empty(&self) -> bool {
        self.created_files.is_empty() && self.created_dirs.is_empty() && self.partials.is_empty()
    }

    /// Removes everything this transfer created; returns how many items
    /// were removed. Folders are only removed if empty (something else may
    /// have been put in them meanwhile).
    pub fn discard(&mut self) -> usize {
        self.roots.clear();
        let mut n = 0;
        for f in self.created_files.drain(..).chain(self.partials.drain(..)) {
            if std::fs::remove_file(&f).is_ok() {
                n += 1;
            }
        }
        for d in self.created_dirs.drain(..).rev() {
            if std::fs::remove_dir(&d).is_ok() {
                n += 1;
            }
        }
        n
    }
}

/// Where an interrupted file's data is kept until the transfer is resumed
/// (or discarded): next to its destination, hidden.
pub fn partial_path(target: &Path) -> PathBuf {
    let name = target
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    target.with_file_name(format!(".{name}{}", fsutil::PARTIAL_SUFFIX))
}
