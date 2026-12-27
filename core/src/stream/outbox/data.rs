//! A file handed over by a program: in shared memory, or in an open file.

use std::fs::File;
use std::sync::Arc;

use anyhow::Result;
use bytes::Bytes;

/// A file's contents in memory.
#[derive(Debug, Clone)]
pub enum FileData {
    /// A file a program handed over, which may still change: it is read.
    Fd(Arc<File>),
    /// Memory that does not change: the program's, shared, or a copy.
    Bytes(Bytes),
}

impl FileData {
    /// The contents of a file that a program handed over: its memory, if
    /// the file is sealed.
    pub fn of(file: File) -> Result<FileData> {
        #[cfg(target_os = "linux")]
        if let Some(m) = remotesync_stream::shared::Shared::map(&file)? {
            return Ok(FileData::Bytes(Bytes::from_owner(m)));
        }
        Ok(FileData::Fd(Arc::new(file)))
    }

    /// Its bytes from `offset`, `len` of them, or fewer at its end. Shared
    /// memory is not copied.
    pub fn read_at(&self, offset: u64, len: usize) -> Result<Bytes> {
        match self {
            FileData::Bytes(b) => {
                let start = usize::try_from(offset).unwrap_or(usize::MAX).min(b.len());
                Ok(b.slice(start..start.saturating_add(len).min(b.len())))
            }
            FileData::Fd(f) => {
                #[cfg(unix)]
                use std::os::unix::fs::FileExt;
                #[cfg(windows)]
                use std::os::windows::fs::FileExt;
                let mut out = vec![0; len];
                let mut got = 0;
                while let Some(rest) = out.get_mut(got..).filter(|r| !r.is_empty()) {
                    #[cfg(unix)]
                    let n = f.read_at(rest, offset + got as u64)?;
                    #[cfg(windows)]
                    let n = f.seek_read(rest, offset + got as u64)?;
                    if n == 0 {
                        break;
                    }
                    got += n;
                }
                out.truncate(got);
                Ok(out.into())
            }
        }
    }

    /// BLAKE3 of the first `len` bytes, hex.
    pub fn hash(&self, len: u64) -> Result<String> {
        let mut h = blake3::Hasher::new();
        let mut at = 0;
        while at < len {
            let chunk = self.read_at(at, (len - at).min(1 << 20) as usize)?;
            if chunk.is_empty() {
                break;
            }
            at += chunk.len() as u64;
            h.update(&chunk);
        }
        Ok(h.finalize().to_hex().to_string())
    }
}
