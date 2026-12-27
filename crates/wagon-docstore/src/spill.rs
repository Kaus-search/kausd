//! An append-only file for document bodies, so they do not sit in the heap.
//!
//! Bodies are the larger half of what the store holds and the half it almost
//! never looks at: a query reads the sources of the handful of documents it
//! returns, not of the corpus. Keeping them in the heap costs a separate
//! allocation per document -- measured at 80 bytes for a 73-byte body, the
//! size class it rounds up to -- on top of the pointer and length in the
//! record.
//!
//! Spilling them to a file hands the caching decision to the operating
//! system, which is better placed to make it: the page cache keeps the bodies
//! that are read and drops the rest under pressure, where a heap cannot.
//!
//! Three things make it safe to do on the write path:
//!
//! * **Appends are buffered.** A body is tens of bytes and a syscall each
//!   would be most of the cost of storing one. Bytes not yet written are
//!   served from the buffer, so a reader cannot tell the difference.
//! * **Reads are positional.** No seek, no lock, no cursor another thread can
//!   move: several readers run at once against the written part of the file.
//! * **The file can be rewritten.** An overwritten or deleted body leaves its
//!   bytes behind, so a store that is churned would otherwise grow without
//!   bound. [`Spill::rewrite`] copies the live bodies to a new file and
//!   returns where they went.

use std::fs::{File, OpenOptions};
use std::io;
use std::path::{Path, PathBuf};

use parking_lot::{Mutex, RwLock};

#[cfg(unix)]
use std::os::unix::fs::FileExt;

/// Bytes held back before writing. One body is far smaller than a syscall is
/// worth, and a bulk load appends tens of thousands a second.
const BUF_BYTES: usize = 256 * 1024;

/// Where a body lives in the file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Loc {
    pub off: u64,
    pub len: u32,
}

#[derive(Debug)]
struct Tail {
    /// Where the next append goes: the end of the file plus the buffer.
    next: u64,
    /// Bytes appended that are still reachable from a record.
    live: u64,
    /// Bytes actually written. Everything from here to `next` is in `buf`.
    flushed: u64,
    buf: Vec<u8>,
}

/// An append-only body file.
#[derive(Debug)]
pub(crate) struct Spill {
    path: PathBuf,
    /// Write-locked only to swap the file during a rewrite; readers share it.
    file: RwLock<File>,
    tail: Mutex<Tail>,
}

fn open_new(path: &Path) -> io::Result<File> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    // A new file, not the old one emptied: when an index is closed and opened
    // again, a search that began before is still reading bodies out of it.
    match std::fs::remove_file(path) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        other => other?,
    }
    OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(true)
        .open(path)
}

impl Spill {
    /// Create or truncate the body file at `path`.
    ///
    /// Truncating is right: the offsets that make the file meaningful live in
    /// the store's map, which is empty here. A file left by a previous run is
    /// garbage, not state -- the store is rebuilt from its snapshot and log.
    pub(crate) fn create(path: impl AsRef<Path>) -> io::Result<Self> {
        let path = path.as_ref().to_path_buf();
        let file = open_new(&path)?;
        Ok(Spill {
            path,
            file: RwLock::new(file),
            tail: Mutex::new(Tail {
                next: 0,
                live: 0,
                flushed: 0,
                buf: Vec::with_capacity(BUF_BYTES),
            }),
        })
    }

    /// Append a body and return where it went.
    pub(crate) fn append(&self, bytes: &[u8]) -> io::Result<Loc> {
        let len = u32::try_from(bytes.len()).map_err(|_| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "document body is larger than 4 GiB",
            )
        })?;
        // Held across the copy, not just the bump: two writers handed the same
        // offset would overwrite each other, and a reader following the second
        // record would see the first one's bytes.
        let mut tail = self.tail.lock();
        let off = tail.next;
        tail.buf.extend_from_slice(bytes);
        tail.next += u64::from(len);
        tail.live += u64::from(len);
        if tail.buf.len() >= BUF_BYTES {
            self.flush_locked(&mut tail)?;
        }
        Ok(Loc { off, len })
    }

    /// Read a body back.
    pub(crate) fn read(&self, loc: Loc) -> io::Result<Vec<u8>> {
        // A body appended a moment ago may not be written yet. Serve it from
        // the buffer rather than flushing on every read, which would undo the
        // buffering entirely for a read-after-write.
        {
            let tail = self.tail.lock();
            if loc.off >= tail.flushed {
                let start = (loc.off - tail.flushed) as usize;
                let end = start + loc.len as usize;
                if end > tail.buf.len() {
                    return Err(io::Error::new(
                        io::ErrorKind::UnexpectedEof,
                        "document body is past the end of the buffer",
                    ));
                }
                return Ok(tail.buf[start..end].to_vec());
            }
        }
        let mut buf = vec![0u8; loc.len as usize];
        self.read_at(&mut buf, loc.off)?;
        Ok(buf)
    }

    /// Account for a body that is no longer reachable.
    ///
    /// The bytes stay in the file; this keeps [`live_ratio`] honest so a
    /// caller can decide when a rewrite is worth it.
    ///
    /// [`live_ratio`]: Spill::live_ratio
    pub(crate) fn released(&self, len: u32) {
        let mut tail = self.tail.lock();
        tail.live = tail.live.saturating_sub(u64::from(len));
    }

    /// The fraction of the file still reachable, from 0.0 to 1.0.
    ///
    /// An empty file reports as fully live, so a caller testing against a
    /// threshold does not try to rewrite nothing.
    pub(crate) fn live_ratio(&self) -> f64 {
        let tail = self.tail.lock();
        if tail.next == 0 {
            return 1.0;
        }
        tail.live as f64 / tail.next as f64
    }

    /// Bytes appended so far, garbage included.
    pub(crate) fn len(&self) -> u64 {
        self.tail.lock().next
    }

    /// Write out whatever is buffered.
    pub(crate) fn flush(&self) -> io::Result<()> {
        let mut tail = self.tail.lock();
        self.flush_locked(&mut tail)
    }

    fn flush_locked(&self, tail: &mut Tail) -> io::Result<()> {
        if tail.buf.is_empty() {
            return Ok(());
        }
        let at = tail.flushed;
        self.write_at(&tail.buf, at)?;
        tail.flushed = tail.next;
        tail.buf.clear();
        Ok(())
    }

    /// Copy the given bodies into a fresh file and swap it in.
    ///
    /// `live` is every location still reachable. The caller must hold the
    /// store still while this runs, and must then store the returned
    /// locations: the old ones mean nothing afterwards.
    ///
    /// The new file is built beside the old one and renamed over it, so a
    /// failure part-way leaves the original in place and the locations the
    /// caller already holds still valid.
    pub(crate) fn rewrite(&self, live: &[Loc]) -> io::Result<Vec<Loc>> {
        let tmp_path = self.path.with_extension("compacting");
        let tmp = open_new(&tmp_path)?;

        let mut moved = Vec::with_capacity(live.len());
        let mut buf: Vec<u8> = Vec::with_capacity(BUF_BYTES);
        let mut at = 0u64;
        for loc in live {
            let bytes = self.read(*loc)?;
            moved.push(Loc {
                off: at + buf.len() as u64,
                len: loc.len,
            });
            buf.extend_from_slice(&bytes);
            if buf.len() >= BUF_BYTES {
                write_all_at(&tmp, &buf, at)?;
                at += buf.len() as u64;
                buf.clear();
            }
        }
        if !buf.is_empty() {
            write_all_at(&tmp, &buf, at)?;
            at += buf.len() as u64;
        }
        tmp.sync_all()?;
        drop(tmp);

        // Swap under both locks, so no reader or writer is looking at the old
        // file while the locations that describe it are being replaced.
        let mut tail = self.tail.lock();
        let mut file = self.file.write();
        std::fs::rename(&tmp_path, &self.path)?;
        *file = OpenOptions::new().read(true).write(true).open(&self.path)?;
        tail.next = at;
        tail.live = at;
        tail.flushed = at;
        tail.buf.clear();
        Ok(moved)
    }

    /// Forget everything, and give the space back.
    pub(crate) fn clear(&self) -> io::Result<()> {
        let mut tail = self.tail.lock();
        self.file.read().set_len(0)?;
        tail.next = 0;
        tail.live = 0;
        tail.flushed = 0;
        tail.buf.clear();
        Ok(())
    }

    pub(crate) fn path(&self) -> &Path {
        &self.path
    }

    fn write_at(&self, buf: &[u8], off: u64) -> io::Result<()> {
        write_all_at(&self.file.read(), buf, off)
    }

    fn read_at(&self, buf: &mut [u8], off: u64) -> io::Result<()> {
        read_exact_at(&self.file.read(), buf, off)
    }
}

#[cfg(unix)]
fn write_all_at(file: &File, buf: &[u8], off: u64) -> io::Result<()> {
    file.write_all_at(buf, off)
}

#[cfg(unix)]
fn read_exact_at(file: &File, buf: &mut [u8], off: u64) -> io::Result<()> {
    file.read_exact_at(buf, off)
}

// Positional I/O is spelled differently off unix. The store reaches for a
// spill only when it was given a path, and holds bodies in the heap
// otherwise, so this path is not taken there.
#[cfg(not(unix))]
fn write_all_at(_file: &File, _buf: &[u8], _off: u64) -> io::Result<()> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "spilling document bodies needs positional file I/O",
    ))
}

#[cfg(not(unix))]
fn read_exact_at(_file: &File, _buf: &mut [u8], _off: u64) -> io::Result<()> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "spilling document bodies needs positional file I/O",
    ))
}
