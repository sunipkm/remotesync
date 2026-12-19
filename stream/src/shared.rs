//! Memory shared between programs: a sealed memory file (Linux `memfd`),
//! mapped read-only.
//!
//! A program writes data into a memory file, seals it ([`seal`]) and passes
//! its descriptor on. The kernel then permits no one to change the data or
//! the size of the file, whoever holds the descriptor, so every program
//! reads the same memory without copying it, also one that does not trust
//! the program that wrote it.

use std::fs::File;
use std::io;
use std::ops::Deref;
use std::ptr::NonNull;

use rustix::fs::SealFlags;
use rustix::mm::{MapFlags, ProtFlags};

/// What makes a mapping valid for as long as it lives: without these, the
/// data might change under a reader, or end before it.
const FIXED: SealFlags = SealFlags::SHRINK.union(SealFlags::WRITE);

/// Seals a memory file: its data and size are final. The file must have
/// been created with sealing permitted, as [`crate::unix::memfd`] does, and
/// have no writable mapping.
pub fn seal(file: &File) -> io::Result<()> {
    let all = FIXED | SealFlags::GROW | SealFlags::SEAL;
    Ok(rustix::fs::fcntl_add_seals(file, all)?)
}

/// A sealed memory file, mapped. It dereferences to its data.
pub struct Shared {
    at: NonNull<u8>,
    len: usize,
}

// SAFETY: the memory is read-only, and the seals keep every other holder of
// the file from writing to it, so it is like an `Arc<[u8]>`'s.
unsafe impl Send for Shared {}
// SAFETY: as above.
unsafe impl Sync for Shared {}

impl Shared {
    /// Maps `file`. None: it is not a sealed memory file, and is to be read
    /// instead.
    pub fn map(file: &File) -> io::Result<Option<Shared>> {
        // Files that are not memory files have no seals (EINVAL).
        let sealed = rustix::fs::fcntl_get_seals(file).is_ok_and(|s| s.contains(FIXED));
        if !sealed {
            return Ok(None);
        }
        let len = usize::try_from(file.metadata()?.len()).map_err(io::Error::other)?;
        if len == 0 {
            // An empty mapping does not exist.
            return Ok(Some(Shared {
                at: NonNull::dangling(),
                len,
            }));
        }
        // SAFETY: a new mapping at an address that the kernel chooses, so it
        // replaces no memory of this process. `file` is open for reading.
        let at = unsafe {
            rustix::mm::mmap(
                std::ptr::null_mut(),
                len,
                ProtFlags::READ,
                MapFlags::SHARED,
                file,
                0,
            )?
        };
        let at = NonNull::new(at.cast::<u8>()).ok_or_else(|| io::Error::other("mapped at null"))?;
        Ok(Some(Shared { at, len }))
    }
}

impl Deref for Shared {
    type Target = [u8];
    fn deref(&self) -> &[u8] {
        // SAFETY: `at` is valid for `len` bytes until `drop` unmaps it (or
        // dangling, for no bytes). The seals, checked in `map`, guarantee
        // that the file does not become shorter, which would make a read
        // fault, and that its data does not change.
        unsafe { std::slice::from_raw_parts(self.at.as_ptr(), self.len) }
    }
}

impl AsRef<[u8]> for Shared {
    fn as_ref(&self) -> &[u8] {
        self
    }
}

impl Drop for Shared {
    fn drop(&mut self) {
        if self.len > 0 {
            // SAFETY: the mapping `map` created, unmapped once; no
            // reference to it outlives `self`.
            let _ = unsafe { rustix::mm::munmap(self.at.as_ptr().cast(), self.len) };
        }
    }
}

impl std::fmt::Debug for Shared {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Shared({} bytes)", self.len)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use std::os::unix::fs::FileExt;

    #[test]
    fn sealed_memory_is_shared_and_fixed() {
        let data: Vec<u8> = (0..300_000u32).map(|i| i as u8).collect();
        let f = crate::unix::memfd("x", &data).unwrap();
        let a = Shared::map(&f).unwrap().unwrap();
        let b = Shared::map(&f).unwrap().unwrap();
        assert!(*a == data && *b == data);
        // Nobody changes it, also with the descriptor it was written with.
        assert!(f.write_at(b"z", 0).is_err());
        assert!(f.set_len(10).is_err());
        assert!(f.set_len(1 << 20).is_err());
        // It outlives the descriptor, and moves between threads.
        drop(f);
        assert!(std::thread::spawn(move || *a == data).join().unwrap());
        assert!(
            Shared::map(&crate::unix::memfd("e", b"").unwrap())
                .unwrap()
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn a_file_that_may_change_is_not_mapped() {
        let mut f = tempfile::tempfile().unwrap();
        f.write_all(b"abc").unwrap();
        assert!(Shared::map(&f).unwrap().is_none());
        let open = rustix::fs::memfd_create("m", rustix::fs::MemfdFlags::ALLOW_SEALING).unwrap();
        let open = File::from(open);
        assert!(Shared::map(&open).unwrap().is_none());
        // Sealed against growing only.
        rustix::fs::fcntl_add_seals(&open, SealFlags::GROW).unwrap();
        assert!(Shared::map(&open).unwrap().is_none());
        seal(&open).unwrap();
        assert!(Shared::map(&open).unwrap().is_some());
    }
}
