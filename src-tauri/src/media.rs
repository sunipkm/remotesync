//! `fsmedia://` — serves chat attachments (images, videos, audio) to the
//! webview for inline display, with HTTP range support so videos can seek.
//!
//! URLs name a message, not a path: `fsmedia://localhost/<peer>/<message>`
//! (`http://fsmedia.localhost/…` on Windows). The file is looked up in the
//! chat store, so the webview can't use this to read arbitrary files.

use std::io::{Read, Seek, SeekFrom};
use std::path::PathBuf;

use crate::commands::Engine;
use tauri::http::{Request, Response, StatusCode, header};

/// Largest slice returned for an open-ended range request: enough for the
/// player to keep buffering without reading whole videos into memory.
const MAX_CHUNK: u64 = 4 * 1024 * 1024;

/// The attachment's file, from whoever runs the engine. Blocking.
fn message_file(engine: &Engine, peer: &str, id: &str) -> Option<PathBuf> {
    match engine {
        Engine::Local(node) => remotesync_core::api::message_file(node, peer, id),
        Engine::Remote(r) => r
            .call("chat_file", serde_json::json!({ "peer": peer, "id": id }))
            .ok()
            .and_then(|v| v.as_str().map(PathBuf::from)),
    }
}

pub fn handle(engine: &Engine, req: &Request<Vec<u8>>) -> Response<Vec<u8>> {
    let path = req.uri().path().trim_start_matches('/');
    let mut parts = path.splitn(2, '/');
    let (Some(peer), Some(id)) = (parts.next(), parts.next()) else {
        return status(StatusCode::BAD_REQUEST);
    };
    let Some(file) = message_file(engine, peer, id) else {
        log::debug!("fsmedia {path}: not found");
        return status(StatusCode::NOT_FOUND);
    };
    log::debug!(
        "fsmedia {} (range {:?})",
        file.display(),
        req.headers().get(header::RANGE)
    );
    match serve(&file, req.headers().get(header::RANGE)) {
        Ok(r) => r,
        Err(e) => {
            log::debug!("fsmedia {}: {e}", file.display());
            status(StatusCode::INTERNAL_SERVER_ERROR)
        }
    }
}

fn status(code: StatusCode) -> Response<Vec<u8>> {
    let mut r = Response::new(Vec::new());
    *r.status_mut() = code;
    r
}

fn serve(
    path: &std::path::Path,
    range: Option<&header::HeaderValue>,
) -> std::io::Result<Response<Vec<u8>>> {
    let mut f = std::fs::File::open(path)?;
    let len = f.metadata()?.len();
    let mime = mime_of(path);
    let builder = Response::builder()
        .header(header::CONTENT_TYPE, mime)
        .header(header::ACCEPT_RANGES, "bytes")
        .header(header::CACHE_CONTROL, "private, max-age=3600");

    if let Some((start, end)) = range
        .and_then(|r| r.to_str().ok())
        .and_then(|r| parse_range(r, len))
    {
        let end = end.min(start + MAX_CHUNK - 1);
        let mut buf = vec![0u8; (end - start + 1) as usize];
        f.seek(SeekFrom::Start(start))?;
        f.read_exact(&mut buf)?;
        return Ok(builder
            .status(StatusCode::PARTIAL_CONTENT)
            .header(header::CONTENT_RANGE, format!("bytes {start}-{end}/{len}"))
            .header(header::CONTENT_LENGTH, buf.len())
            .body(buf)
            .unwrap_or_else(|_| status(StatusCode::INTERNAL_SERVER_ERROR)));
    }
    let mut buf = Vec::with_capacity(len as usize);
    f.read_to_end(&mut buf)?;
    Ok(builder
        .status(StatusCode::OK)
        .header(header::CONTENT_LENGTH, buf.len())
        .body(buf)
        .unwrap_or_else(|_| status(StatusCode::INTERNAL_SERVER_ERROR)))
}

/// `bytes=START-[END]` or `bytes=-SUFFIX` → inclusive (start, end).
fn parse_range(h: &str, len: u64) -> Option<(u64, u64)> {
    if len == 0 {
        return None;
    }
    let spec = h.strip_prefix("bytes=")?.split(',').next()?.trim();
    let (a, b) = spec.split_once('-')?;
    let (start, end) = if a.is_empty() {
        let suffix: u64 = b.parse().ok()?;
        (len.saturating_sub(suffix), len - 1)
    } else {
        let start: u64 = a.parse().ok()?;
        let end = if b.is_empty() {
            len - 1
        } else {
            b.parse::<u64>().ok()?.min(len - 1)
        };
        (start, end)
    };
    (start <= end && start < len).then_some((start, end))
}

fn mime_of(path: &std::path::Path) -> &'static str {
    let ext = path
        .extension()
        .map(|e| e.to_string_lossy().to_ascii_lowercase())
        .unwrap_or_default();
    match ext.as_str() {
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "bmp" => "image/bmp",
        "svg" => "image/svg+xml",
        "heic" | "heif" => "image/heic",
        "tif" | "tiff" => "image/tiff",
        "mp4" | "m4v" => "video/mp4",
        "mov" => "video/quicktime",
        "webm" => "video/webm",
        "mkv" => "video/x-matroska",
        "mp3" => "audio/mpeg",
        "m4a" | "aac" => "audio/mp4",
        "wav" => "audio/wav",
        "flac" => "audio/flac",
        "ogg" | "opus" => "audio/ogg",
        _ => "application/octet-stream",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ranges() {
        assert_eq!(parse_range("bytes=0-99", 1000), Some((0, 99)));
        assert_eq!(parse_range("bytes=500-", 1000), Some((500, 999)));
        assert_eq!(parse_range("bytes=-100", 1000), Some((900, 999)));
        assert_eq!(parse_range("bytes=990-2000", 1000), Some((990, 999)));
        assert_eq!(parse_range("bytes=1000-", 1000), None);
        assert_eq!(parse_range("items=0-1", 1000), None);
    }
}
