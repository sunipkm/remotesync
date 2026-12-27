//! Filesystem helpers: remote-path validation and share resolution,
//! directory listings, and building transfer manifests.
//!
//! Everything a peer sends is treated as hostile: remote paths may only
//! contain plain name components (no `..`, roots, drive prefixes or
//! separators other than `/`), and the receiver never writes *through* a
//! symlink, so a transfer can't escape its destination directory.

use std::path::{Component, Path, PathBuf};
use std::time::UNIX_EPOCH;

use anyhow::{Context, Result, anyhow, bail};

use crate::config::Config;
use crate::protocol::{DirEntry, EntryKind, FileEntry};

/// Validates one `/`-separated relative path from the network and turns it
/// into a native relative `PathBuf`.
pub fn validate_rel(rel: &str) -> Result<PathBuf> {
    let mut out = PathBuf::new();
    for part in rel.split('/') {
        if part.is_empty() || part == "." {
            continue;
        }
        if part == ".."
            || part.contains('\\')
            || part.contains('\0')
            || (cfg!(windows) && part.contains(':'))
        {
            bail!("unsafe path component {part:?} in {rel:?}");
        }
        let p = Path::new(part);
        if !matches!(p.components().next(), Some(Component::Normal(_)))
            || p.components().count() != 1
        {
            bail!("unsafe path component {part:?} in {rel:?}");
        }
        out.push(part);
    }
    Ok(out)
}

/// Resolves a remote path `<share>/<rest>` against this device's shares.
pub fn resolve_share_path(cfg: &Config, remote: &str, need_write: bool) -> Result<PathBuf> {
    let remote = remote.trim_matches('/');
    let (share_name, rest) = remote.split_once('/').unwrap_or((remote, ""));
    let share = cfg
        .share(share_name)
        .ok_or_else(|| anyhow!("no share named {share_name:?}"))?;
    if need_write && !share.writable {
        bail!("share {share_name:?} is read-only");
    }
    let rel = validate_rel(rest)?;
    let full = share.path.join(&rel);
    ensure_no_symlink_ancestors(&share.path, &rel)?;
    Ok(full)
}

/// Fails if any existing component of `base/rel` (below `base`) is a
/// symlink: following one would let a remote peer read or write outside
/// the share or destination directory.
pub fn ensure_no_symlink_ancestors(base: &Path, rel: &Path) -> Result<()> {
    let mut cur = base.to_path_buf();
    for comp in rel.components() {
        cur.push(comp);
        match std::fs::symlink_metadata(&cur) {
            Ok(md) if md.file_type().is_symlink() => {
                bail!("refusing to traverse symlink {}", cur.display())
            }
            Ok(_) => {}
            Err(_) => break, // doesn't exist yet: nothing further can be a symlink
        }
    }
    Ok(())
}

/// Joins a validated manifest path onto `dest`, refusing symlink traversal.
pub fn safe_join(dest: &Path, rel: &str) -> Result<PathBuf> {
    let rel = validate_rel(rel)?;
    if rel.as_os_str().is_empty() {
        bail!("empty path");
    }
    ensure_no_symlink_ancestors(dest, &rel)?;
    Ok(dest.join(rel))
}

pub fn list_shares(cfg: &Config) -> Vec<DirEntry> {
    cfg.shares
        .iter()
        .map(|s| DirEntry {
            name: s.name.clone(),
            is_dir: true,
            size: 0,
            mtime: 0,
            hidden: false,
        })
        .collect()
}

/// Whether a file is hidden by its own platform's conventions: dotfiles
/// everywhere, plus the hidden attribute on Windows and the `UF_HIDDEN`
/// flag on macOS (e.g. `~/Library`).
pub fn is_hidden(name: &str, md: &std::fs::Metadata) -> bool {
    if name.starts_with('.') {
        return true;
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_HIDDEN: u32 = 0x2;
        if md.file_attributes() & FILE_ATTRIBUTE_HIDDEN != 0 {
            return true;
        }
    }
    #[cfg(target_os = "macos")]
    {
        use std::os::macos::fs::MetadataExt;
        const UF_HIDDEN: u32 = 0x8000;
        if md.st_flags() & UF_HIDDEN != 0 {
            return true;
        }
    }
    let _ = md;
    false
}

fn dir_entry(name: String, md: &std::fs::Metadata) -> DirEntry {
    DirEntry {
        hidden: is_hidden(&name, md),
        is_dir: md.is_dir(),
        size: if md.is_dir() { 0 } else { md.len() },
        mtime: mtime(md).0,
        name,
    }
}

pub const SEARCH_MAX_HITS: usize = 1000;
pub const SEARCH_MAX_TIME: std::time::Duration = std::time::Duration::from_secs(10);

/// Recursive, case-insensitive name search below each `(remote prefix,
/// local dir)` root. Never follows symlinks; skips hidden folders unless
/// `include_hidden`. Stops at [`SEARCH_MAX_HITS`] or [`SEARCH_MAX_TIME`]
/// and reports whether it was cut short.
pub fn search(
    roots: &[(String, PathBuf)],
    query: &str,
    include_hidden: bool,
) -> (Vec<crate::protocol::SearchHit>, bool) {
    let q = query.to_lowercase();
    let deadline = std::time::Instant::now() + SEARCH_MAX_TIME;
    let mut hits = Vec::new();
    for (prefix, dir) in roots {
        let mut walker = walkdir::WalkDir::new(dir)
            .follow_links(false)
            .min_depth(1)
            .into_iter();
        while let Some(item) = walker.next() {
            if std::time::Instant::now() > deadline || hits.len() >= SEARCH_MAX_HITS {
                return (hits, true);
            }
            let Ok(item) = item else { continue };
            if item.file_type().is_symlink() {
                continue;
            }
            let Ok(md) = item.metadata() else { continue };
            let name = item.file_name().to_string_lossy().into_owned();
            if is_hidden(&name, &md) && !include_hidden {
                if md.is_dir() {
                    walker.skip_current_dir();
                }
                continue;
            }
            if !name.to_lowercase().contains(&q) {
                continue;
            }
            let Ok(rel) = item.path().strip_prefix(dir) else {
                continue;
            };
            let mut path = prefix.trim_end_matches('/').to_string();
            for comp in rel.components() {
                if !path.is_empty() {
                    path.push('/');
                }
                path.push_str(&comp.as_os_str().to_string_lossy());
            }
            hits.push(crate::protocol::SearchHit {
                path,
                entry: dir_entry(name, &md),
            });
        }
    }
    (hits, false)
}

/// What kind of thing a file is, from its extension: for the Kind column
/// and grouping.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Kind {
    Folder,
    Image,
    Video,
    Audio,
    Document,
    Archive,
    Code,
    Other,
}

impl Kind {
    pub fn of(name: &str, is_dir: bool) -> Kind {
        if is_dir {
            return Kind::Folder;
        }
        let ext = match name.rsplit_once('.') {
            Some((stem, ext)) if !stem.is_empty() => ext.to_ascii_lowercase(),
            _ => return Kind::Other,
        };
        match ext.as_str() {
            "png" | "jpg" | "jpeg" | "gif" | "webp" | "bmp" | "heic" | "heif" | "tif" | "tiff"
            | "svg" | "raw" | "cr2" | "nef" | "dng" | "psd" | "ico" => Kind::Image,
            "mp4" | "mov" | "m4v" | "mkv" | "webm" | "avi" | "wmv" | "flv" | "mpg" | "mpeg" => {
                Kind::Video
            }
            "mp3" | "m4a" | "aac" | "wav" | "flac" | "ogg" | "opus" | "aiff" | "aif" | "wma" => {
                Kind::Audio
            }
            "pdf" | "doc" | "docx" | "xls" | "xlsx" | "ppt" | "pptx" | "odt" | "ods" | "odp"
            | "txt" | "md" | "rtf" | "csv" | "pages" | "numbers" | "key" | "epub" | "tex" => {
                Kind::Document
            }
            "zip" | "tar" | "gz" | "tgz" | "bz2" | "xz" | "7z" | "rar" | "zst" | "dmg" | "iso"
            | "pkg" | "deb" | "rpm" | "msi" => Kind::Archive,
            "rs" | "c" | "h" | "cpp" | "hpp" | "cc" | "py" | "js" | "ts" | "tsx" | "jsx" | "go"
            | "java" | "kt" | "swift" | "rb" | "php" | "sh" | "zsh" | "ps1" | "toml" | "yaml"
            | "yml" | "json" | "xml" | "html" | "css" | "sql" | "lua" | "cs" => Kind::Code,
            _ => Kind::Other,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Kind::Folder => "Folder",
            Kind::Image => "Image",
            Kind::Video => "Video",
            Kind::Audio => "Audio",
            Kind::Document => "Document",
            Kind::Archive => "Archive",
            Kind::Code => "Code",
            Kind::Other => "File",
        }
    }

    /// Plural heading for grouping.
    pub fn group_label(self) -> &'static str {
        match self {
            Kind::Folder => "Folders",
            Kind::Image => "Images",
            Kind::Video => "Videos",
            Kind::Audio => "Audio",
            Kind::Document => "Documents",
            Kind::Archive => "Archives",
            Kind::Code => "Code",
            Kind::Other => "Other",
        }
    }
}

pub fn list_dir(dir: &Path) -> Result<Vec<DirEntry>> {
    let mut out = Vec::new();
    for entry in std::fs::read_dir(dir).with_context(|| format!("listing {}", dir.display()))? {
        let Ok(entry) = entry else { continue };
        let Ok(md) = entry.metadata() else { continue };
        if md.file_type().is_symlink() {
            continue;
        }
        out.push(dir_entry(
            entry.file_name().to_string_lossy().into_owned(),
            &md,
        ));
    }
    out.sort_by(|a, b| {
        b.is_dir
            .cmp(&a.is_dir)
            .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
    });
    Ok(out)
}

pub fn mtime(md: &std::fs::Metadata) -> (i64, u32) {
    match md.modified() {
        Ok(t) => match t.duration_since(UNIX_EPOCH) {
            Ok(d) => (d.as_secs() as i64, d.subsec_nanos()),
            Err(e) => (-(e.duration().as_secs() as i64), 0),
        },
        Err(_) => (0, 0),
    }
}

pub fn mode(md: &std::fs::Metadata) -> u32 {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        md.permissions().mode() & 0o7777
    }
    #[cfg(not(unix))]
    {
        let _ = md;
        0
    }
}

fn entry_for(path: &Path, rel: String, md: &std::fs::Metadata) -> FileEntry {
    let _ = path;
    let (mtime_s, mtime_ns) = mtime(md);
    FileEntry {
        path: rel,
        kind: if md.is_dir() {
            EntryKind::Dir
        } else {
            EntryKind::File
        },
        size: if md.is_dir() { 0 } else { md.len() },
        mtime_s,
        mtime_ns,
        mode: mode(md),
    }
}

/// A transfer manifest, plus where each entry lives locally on the sender.
pub struct Manifest {
    pub entries: Vec<FileEntry>,
    pub local: Vec<PathBuf>,
    pub roots: Vec<String>,
    pub skipped: Vec<String>,
}

impl Manifest {
    pub fn total_bytes(&self) -> u64 {
        self.entries.iter().map(|e| e.size).sum()
    }
    pub fn total_files(&self) -> u64 {
        self.entries
            .iter()
            .filter(|e| e.kind == EntryKind::File)
            .count() as u64
    }
}

/// Builds the manifest for `sources` the way `rsync -a src1 src2 dest/`
/// would: each source lands in the destination under its own name.
/// Symlinks and special files are skipped (and reported in `skipped`).
/// Builds the list of what to send. With `gitignore`, files and folders
/// matched by `.gitignore` files (in the sent folders and their parents),
/// `.git/info/exclude` and git's global excludes are left out, the way
/// `git` would; sources given explicitly are always sent.
pub fn build_manifest(sources: &[PathBuf], gitignore: bool) -> Result<Manifest> {
    let mut m = Manifest {
        entries: Vec::new(),
        local: Vec::new(),
        roots: Vec::new(),
        skipped: Vec::new(),
    };
    for src in sources {
        let name = src
            .file_name()
            .ok_or_else(|| anyhow!("cannot send {} (no file name)", src.display()))?
            .to_string_lossy()
            .into_owned();
        if m.roots.contains(&name) {
            bail!("two sources are both named {name:?}");
        }
        let md =
            std::fs::symlink_metadata(src).with_context(|| format!("reading {}", src.display()))?;
        if md.file_type().is_symlink() {
            // A symlink given explicitly as a source is followed (like a
            // file dropped from a desktop shortcut); ones found while
            // walking a directory are not.
            let target = std::fs::canonicalize(src)?;
            let tmd = std::fs::metadata(&target)?;
            m.roots.push(name.clone());
            push_tree(&mut m, &target, &name, &tmd, gitignore)?;
            continue;
        }
        m.roots.push(name.clone());
        push_tree(&mut m, src, &name, &md, gitignore)?;
    }
    Ok(m)
}

/// A walker over `root` that skips what `.gitignore` rules exclude (when
/// `gitignore`) and never yields this app's own partial files. Hidden
/// files are included: only ignore rules decide.
pub fn walker(root: &Path, gitignore: bool) -> ignore::Walk {
    ignore::WalkBuilder::new(root)
        .standard_filters(false)
        .git_ignore(gitignore)
        .git_exclude(gitignore)
        .git_global(gitignore)
        .parents(gitignore)
        // rsync applies `.gitignore` files anywhere, not only in repos.
        .require_git(false)
        .follow_links(false)
        .sort_by_file_name(|a, b| a.cmp(b))
        .filter_entry(|e| !e.file_name().to_string_lossy().ends_with(PARTIAL_SUFFIX))
        .build()
}

/// Suffix of the hidden files interrupted transfers leave (see
/// `sync::partial_path`): never sent, never deleted by `--delete`.
pub const PARTIAL_SUFFIX: &str = ".remotesync-partial";

fn push_tree(
    m: &mut Manifest,
    src: &Path,
    name: &str,
    md: &std::fs::Metadata,
    gitignore: bool,
) -> Result<()> {
    if md.is_file() {
        m.entries.push(entry_for(src, name.to_string(), md));
        m.local.push(src.to_path_buf());
        return Ok(());
    }
    if !md.is_dir() {
        m.skipped.push(name.to_string());
        return Ok(());
    }
    for item in walker(src, gitignore) {
        let item = match item {
            Ok(i) => i,
            Err(e) => {
                m.skipped.push(format!("{e}"));
                continue;
            }
        };
        let Ok(rel) = item.path().strip_prefix(src) else {
            m.skipped.push(format!(
                "{}: outside {}",
                item.path().display(),
                src.display()
            ));
            continue;
        };
        let mut rel_str = name.to_string();
        for comp in rel.components() {
            rel_str.push('/');
            rel_str.push_str(&comp.as_os_str().to_string_lossy());
        }
        let Some(ft) = item.file_type() else {
            m.skipped.push(rel_str);
            continue;
        };
        if ft.is_symlink() || !(ft.is_file() || ft.is_dir()) {
            m.skipped.push(rel_str);
            continue;
        }
        let Ok(imd) = item.metadata() else {
            m.skipped.push(rel_str);
            continue;
        };
        m.entries.push(entry_for(item.path(), rel_str, &imd));
        m.local.push(item.path().to_path_buf());
    }
    Ok(())
}

pub fn human_bytes(n: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    let mut v = n as f64;
    let mut u = 0;
    while v >= 1024.0 && u < UNITS.len() - 1 {
        v /= 1024.0;
        u += 1;
    }
    if u == 0 {
        format!("{n} B")
    } else {
        format!("{v:.1} {}", UNITS.get(u).unwrap_or(&""))
    }
}

pub fn human_rate(bytes_per_sec: f64) -> String {
    format!("{}/s", human_bytes(bytes_per_sec.max(0.0) as u64))
}

/// `4.2s`, `42s`, `3:07`, `1:02:09`.
pub fn human_duration(d: std::time::Duration) -> String {
    let s = d.as_secs();
    match s {
        0..10 => format!("{:.1}s", d.as_secs_f64()),
        10..60 => format!("{s}s"),
        60..3600 => format!("{}:{:02}", s / 60, s % 60),
        _ => format!("{}:{:02}:{:02}", s / 3600, (s / 60) % 60, s % 60),
    }
}

/// Picks a name that doesn't exist yet in `dir`: `name`, `name (2)`, ...
pub fn unique_child(dir: &Path, name: &str) -> String {
    if !dir.join(name).exists() {
        return name.to_string();
    }
    let (stem, ext) = name
        .rfind('.')
        .filter(|&i| i > 0)
        .and_then(|i| name.split_at_checked(i))
        .unwrap_or((name, ""));
    let mut n = 2u64;
    loop {
        let candidate = format!("{stem} ({n}){ext}");
        if !dir.join(&candidate).exists() {
            return candidate;
        }
        n += 1;
    }
}

/// This program's file. After a package upgrade replaced it, Linux reports
/// the running one's as `<path> (deleted)`: the path, which is the new
/// version's, is what's wanted (to run it again, or to name it in ssh's
/// config).
pub fn current_exe() -> std::io::Result<std::path::PathBuf> {
    let p = std::env::current_exe()?;
    Ok(match p.to_string_lossy().strip_suffix(" (deleted)") {
        Some(path) => std::path::PathBuf::from(path),
        None => p,
    })
}

/// Open files (sockets included) this process may have, where the system
/// allows it: macOS permits no more than this without a fixed hard limit.
#[cfg(unix)]
const OPEN_FILES: u64 = 10_240;

/// Raises this process's limit on open files towards [`OPEN_FILES`]: a
/// margin for many connections, tunnels and transfers at once. The default
/// is 256 for a macOS app and 1024 on most Linux systems. (Hole punching
/// keeps to 64 sockets in all: `remotesync_net::punch::Pool`.)
#[cfg(unix)]
pub fn raise_open_files() {
    use rustix::process::{Resource, Rlimit, getrlimit, setrlimit};
    let now = getrlimit(Resource::Nofile);
    let most = now.maximum.map_or(OPEN_FILES, |m| m.min(OPEN_FILES));
    // None: unlimited already.
    let Some(current) = now.current.filter(|c| *c < most) else {
        return;
    };
    let wanted = Rlimit {
        current: Some(most),
        maximum: now.maximum,
    };
    match setrlimit(Resource::Nofile, wanted) {
        Ok(()) => log::debug!("open files: up to {most} (was {current})"),
        Err(e) => log::warn!("open files: limited to {current} ({e})"),
    }
}

/// Windows has no such limit on sockets.
#[cfg(not(unix))]
pub fn raise_open_files() {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_traversal() {
        assert!(validate_rel("../etc/passwd").is_err());
        assert!(validate_rel("a/../../b").is_err());
        assert!(validate_rel("a\\..\\b").is_err());
        assert!(validate_rel("/abs").is_ok()); // leading slash is just stripped
        assert_eq!(
            validate_rel("a/b/c").unwrap(),
            PathBuf::from("a").join("b").join("c")
        );
        assert_eq!(validate_rel("").unwrap(), PathBuf::new());
    }

    #[cfg(unix)]
    #[test]
    fn refuses_symlink_traversal() {
        let dir = tempfile::tempdir().unwrap();
        std::os::unix::fs::symlink("/tmp", dir.path().join("link")).unwrap();
        assert!(safe_join(dir.path(), "link/x").is_err());
        assert!(safe_join(dir.path(), "real/x").is_ok());
    }

    #[test]
    fn search_finds_names_and_skips_hidden_dirs() {
        let dir = tempfile::tempdir().unwrap();
        let d = dir.path();
        std::fs::create_dir_all(d.join("Projects/report-draft")).unwrap();
        std::fs::create_dir_all(d.join(".cache/report-old")).unwrap();
        std::fs::write(d.join("Projects/Q3 Report.pdf"), b"x").unwrap();
        std::fs::write(d.join("Projects/.report.swp"), b"x").unwrap();
        std::fs::write(d.join("notes.txt"), b"x").unwrap();
        let roots = vec![("Home".to_string(), d.to_path_buf())];

        let (hits, truncated) = search(&roots, "REPORT", false);
        let mut paths: Vec<_> = hits.iter().map(|h| h.path.as_str()).collect();
        paths.sort();
        assert!(!truncated);
        assert_eq!(
            paths,
            ["Home/Projects/Q3 Report.pdf", "Home/Projects/report-draft"]
        );

        let (hits, _) = search(&roots, "report", true);
        assert_eq!(hits.len(), 4, "hidden entries included on request");
        // Found inside a hidden folder only when hidden items are requested.
        assert!(hits.iter().any(|h| h.path == "Home/.cache/report-old"));
        assert!(
            hits.iter()
                .any(|h| h.entry.hidden && h.path == "Home/Projects/.report.swp")
        );
    }

    #[test]
    fn dotfiles_are_hidden_and_kinds_detected() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join(".env"), b"x").unwrap();
        std::fs::write(dir.path().join("visible"), b"x").unwrap();
        let listing = list_dir(dir.path()).unwrap();
        let hidden: Vec<_> = listing
            .iter()
            .map(|e| (e.name.as_str(), e.hidden))
            .collect();
        assert!(hidden.contains(&(".env", true)));
        assert!(hidden.contains(&("visible", false)));
        assert_eq!(Kind::of("Trip.JPG", false), Kind::Image);
        assert_eq!(Kind::of("src", true), Kind::Folder);
        assert_eq!(Kind::of(".bashrc", false), Kind::Other);
        assert_eq!(Kind::of("a.tar.gz", false), Kind::Archive);
    }

    #[test]
    fn manifest_places_sources_under_their_names() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("proj/sub")).unwrap();
        std::fs::write(dir.path().join("proj/sub/a.txt"), b"hi").unwrap();
        std::fs::write(dir.path().join("lone.bin"), b"xyz").unwrap();
        let m = build_manifest(
            &[dir.path().join("proj"), dir.path().join("lone.bin")],
            true,
        )
        .unwrap();
        let paths: Vec<_> = m.entries.iter().map(|e| e.path.as_str()).collect();
        assert_eq!(paths, ["proj", "proj/sub", "proj/sub/a.txt", "lone.bin"]);
        assert_eq!(m.total_bytes(), 5);
        assert_eq!(m.total_files(), 2);
    }
}

#[cfg(all(test, unix))]
mod open_files_tests {
    /// More sockets than a macOS app may open by default. Run under
    /// `ulimit -Sn 256` to see the limit raised.
    #[test]
    fn enough_sockets_for_hole_punching() {
        use rustix::process::{Resource, getrlimit};
        super::raise_open_files();
        let limit = getrlimit(Resource::Nofile);
        let most = limit
            .maximum
            .map_or(super::OPEN_FILES, |m| m.min(super::OPEN_FILES));
        assert!(limit.current.is_none_or(|c| c >= most));
        if most >= 1024 {
            let sockets: Vec<_> = (0..600)
                .map(|_| std::net::UdpSocket::bind("127.0.0.1:0").unwrap())
                .collect();
            assert_eq!(sockets.len(), 600);
        }
    }
}
