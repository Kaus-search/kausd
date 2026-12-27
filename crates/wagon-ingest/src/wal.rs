//! The local write-ahead log: an append-only, segmented, CRC-checked record log.
//!
//! This is the ordered log of SPEC non-negotiable 4 in standalone mode. Every
//! mutation becomes a [`WriteEvent`] with a monotonically increasing offset, is
//! made durable here, and is then applied by the single [`crate::Writer`]. In
//! replicated mode the same events come from Kafka/Redpanda instead; see
//! [`crate::source`].
//!
//! # On-disk format
//!
//! The log is a directory of segment files, each named for the first offset it
//! contains (`00000000000000000000.wal`). A segment starts with a 16-byte header
//! and is then a sequence of records:
//!
//! ```text
//! segment header: "KAUSWAL\x01"  (8 bytes)  base_offset: u64 LE  (8 bytes)
//! record:         offset: u64 LE   len: u32 LE   crc: u32 LE   payload: len bytes
//!                 \________________ covered by crc ________/   \__ covered __/
//! ```
//!
//! The payload is the JSON encoding of the [`WriteEvent`]. JSON, not a compact
//! binary format, for three reasons: `WriteOp` is an internally-tagged enum and
//! `DocPut` carries an arbitrary `serde_json::Value`, neither of which a
//! non-self-describing codec such as bincode can round-trip; the log is the
//! write protocol and being able to `tail`/`grep` it during an incident is worth
//! real money; and the cost is paid once per write, not once per query.
//!
//! # Torn tails
//!
//! A crash mid-append leaves a partial record: a short header, a length that
//! runs past end-of-file, or bytes that do not match their checksum. [`Wal::open`]
//! scans forward from the start of each segment, stops at the first record that
//! fails any of those checks, and **truncates the file to the end of the last
//! good record**, deleting any later segments. The log then continues from
//! `last_good_offset + 1`. The partial write is therefore detected and discarded
//! rather than being handed to the writer as a corrupt event — which is the
//! whole point of checksumming each record.
//!
//! An important consequence: a record that was `append`ed but not yet fsynced
//! may be lost on a power cut. That is not corruption, it is the durability
//! window of the configured [`SyncPolicy`], and the client must not have been
//! told the write succeeded until the policy's guarantee was met.

use crate::crc::{crc32_begin, crc32_finish, crc32_update};
use parking_lot::{Condvar, Mutex};
use std::fs::{self, File, OpenOptions};
use std::io::{BufWriter, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};
use wagon_core::{LogOffset, Result, WagonError, WriteEvent};

/// The project's former name, kept because it opens every segment on disk.
const MAGIC: &[u8; 8] = b"KAUSWAL\x01";
const SEG_HEADER_LEN: u64 = 16;
const REC_HEADER_LEN: usize = 16;
/// A single event larger than this is treated as a torn length prefix rather
/// than an allocation request. 64 MiB is far above any legitimate document.
const MAX_RECORD_BYTES: u32 = 64 * 1024 * 1024;

/// When the log is handed to the operating system, and when the operating
/// system is told to put it on the disk.
///
/// In every policy the record is written through to the OS (the in-process
/// buffer is flushed) before `append` returns, so a crash of the Wagon process
/// alone never loses an acknowledged write. The policies differ only in what
/// survives the machine losing power.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SyncPolicy {
    /// `fsync` before `append` returns.
    ///
    /// Durability: an acknowledged write survives a power cut, assuming the
    /// drive does not lie about its write cache. Cost: one device flush per
    /// append — use [`Wal::append_batch`] to amortise it over a batch, which
    /// syncs once at the end.
    EveryWrite,
    /// `fsync` at most once per interval, from a background thread and from
    /// `append` itself when the interval has already elapsed.
    ///
    /// Durability: a power cut can lose up to one interval's worth of
    /// acknowledged writes. A process crash loses nothing. This is the default
    /// and the honest description of it is "a bounded window of data loss in
    /// exchange for not paying a device flush per write".
    Interval(Duration),
    /// Never `fsync`.
    ///
    /// Durability: a process crash loses nothing, because the bytes are in the
    /// page cache. A power cut loses everything the kernel has not written back
    /// on its own schedule — on Linux that is up to `dirty_expire_centisecs`,
    /// typically 30 seconds. Appropriate only when the log is a replica of a
    /// durable upstream (Kafka), never for a standalone deployment of record.
    Never,
}

/// Default segment size: the floor on an index's steady-state log usage.
///
/// 64 MiB was the original value and meant that an index which had written less than
/// that reclaimed nothing at all, however often it snapshotted -- a 27 MiB log stayed
/// 27 MiB forever. 8 MiB keeps the file count sane while letting a checkpoint
/// actually give space back.
pub const DEFAULT_SEGMENT_MAX_BYTES: u64 = 8 * 1024 * 1024;

#[derive(Debug, Clone)]
pub struct WalConfig {
    pub sync: SyncPolicy,
    /// Roll to a new segment once the active one reaches this size.
    ///
    /// This is the granularity at which log space comes back. A checkpoint retires
    /// whole *closed* segments, never part of one and never the active one, so an
    /// index can never hold less than one segment of log however often it snapshots.
    /// Larger segments mean fewer files and coarser reclamation; the default trades
    /// a few more files for log that is actually released.
    pub segment_max_bytes: u64,
}

impl Default for WalConfig {
    fn default() -> Self {
        WalConfig {
            sync: SyncPolicy::Interval(Duration::from_millis(200)),
            segment_max_bytes: DEFAULT_SEGMENT_MAX_BYTES,
        }
    }
}

struct WalInner {
    dir: PathBuf,
    file: BufWriter<File>,
    seg_base: LogOffset,
    seg_bytes: u64,
    /// Offset the next appended event will be given. Also the exclusive end of
    /// the log.
    next_offset: LogOffset,
    /// Base offsets of every segment on disk, ascending; the last is active.
    segments: Vec<LogOffset>,
    /// Bytes have been written to the OS but not yet fsynced.
    unsynced: bool,
    last_sync: Instant,
    cfg: WalConfig,
}

impl WalInner {
    fn sync(&mut self) -> Result<()> {
        self.file.flush()?;
        if self.unsynced {
            crate::fsutil::sync_file_data(self.file.get_ref())?;
            self.unsynced = false;
            self.last_sync = Instant::now();
        }
        Ok(())
    }

    fn roll_if_needed(&mut self, record_len: u64) -> Result<()> {
        if self.seg_bytes > SEG_HEADER_LEN
            && self.seg_bytes + record_len > self.cfg.segment_max_bytes
        {
            // Seal the current segment: everything in it is final, so make it
            // durable regardless of policy before we stop writing to it.
            self.file.flush()?;
            crate::fsutil::sync_file_all(self.file.get_ref())?;
            let base = self.next_offset;
            let (file, bytes) = create_segment(&self.dir, base)?;
            self.file = file;
            self.seg_base = base;
            self.seg_bytes = bytes;
            self.segments.push(base);
            self.unsynced = false;
            fsync_dir_quiet(&self.dir);
        }
        Ok(())
    }

    fn write_record(&mut self, event: &mut WriteEvent) -> Result<LogOffset> {
        let offset = self.next_offset;
        event.offset = offset;
        let payload = serde_json::to_vec(event)
            .map_err(|e| WagonError::Internal(format!("wal: encode event: {e}")))?;
        if payload.len() as u64 > MAX_RECORD_BYTES as u64 {
            return Err(WagonError::BadRequest(format!(
                "event is {} bytes, over the {MAX_RECORD_BYTES} byte WAL record limit",
                payload.len()
            )));
        }
        let mut header = [0u8; REC_HEADER_LEN];
        header[0..8].copy_from_slice(&offset.to_le_bytes());
        header[8..12].copy_from_slice(&(payload.len() as u32).to_le_bytes());
        let crc = crc32_finish(crc32_update(
            crc32_update(crc32_begin(), &header[0..12]),
            &payload,
        ));
        header[12..16].copy_from_slice(&crc.to_le_bytes());

        let record_len = (REC_HEADER_LEN + payload.len()) as u64;
        self.roll_if_needed(record_len)?;

        self.file.write_all(&header)?;
        self.file.write_all(&payload)?;
        self.seg_bytes += record_len;
        self.next_offset = offset + 1;
        self.unsynced = true;
        Ok(offset)
    }

    /// Push the in-process buffer to the OS, then fsync if the policy says so.
    fn after_append(&mut self) -> Result<()> {
        self.file.flush()?;
        match self.cfg.sync {
            SyncPolicy::EveryWrite => self.sync()?,
            SyncPolicy::Interval(d) => {
                if self.last_sync.elapsed() >= d {
                    self.sync()?;
                }
            }
            SyncPolicy::Never => {}
        }
        Ok(())
    }
}

/// An append-only log of [`WriteEvent`]s on the local filesystem.
///
/// Cloneable only behind an `Arc`: there is one log per index and appends are
/// serialised through a single mutex, which is also what makes offsets
/// monotonic without an atomic counter racing the file writes.
pub struct Wal {
    inner: Arc<Mutex<WalInner>>,
    flusher: Option<Flusher>,
}

struct Flusher {
    stop: Arc<(Mutex<bool>, Condvar)>,
    handle: Option<std::thread::JoinHandle<()>>,
}

impl Wal {
    /// Open (creating if absent) the log in `dir`, recovering from any torn tail.
    pub fn open(dir: impl AsRef<Path>, cfg: WalConfig) -> Result<Wal> {
        let dir = dir.as_ref().to_path_buf();
        fs::create_dir_all(&dir)?;

        let mut segments = list_segments(&dir)?;
        let recovered = recover(&dir, &mut segments)?;

        let (file, seg_base, seg_bytes) = match segments.last().copied() {
            Some(base) => {
                let f = OpenOptions::new()
                    .append(true)
                    .open(segment_path(&dir, base))?;
                let len = f.metadata()?.len();
                (BufWriter::new(f), base, len)
            }
            None => {
                let base = 0;
                let (f, len) = create_segment(&dir, base)?;
                segments.push(base);
                (f, base, len)
            }
        };
        fsync_dir_quiet(&dir);

        let inner = Arc::new(Mutex::new(WalInner {
            dir,
            file,
            seg_base,
            seg_bytes,
            next_offset: recovered,
            segments,
            unsynced: false,
            last_sync: Instant::now(),
            cfg: cfg.clone(),
        }));

        let flusher = match cfg.sync {
            SyncPolicy::Interval(d) => Some(spawn_flusher(Arc::clone(&inner), d)),
            _ => None,
        };
        Ok(Wal { inner, flusher })
    }

    /// Offset the next appended event will receive; also the exclusive end of
    /// the log.
    pub fn next_offset(&self) -> LogOffset {
        self.inner.lock().next_offset
    }

    /// Base offsets of the segments currently on disk, ascending.
    pub fn segments(&self) -> Vec<LogOffset> {
        self.inner.lock().segments.clone()
    }

    /// Append one event, stamping it with its offset. Returns that offset.
    pub fn append(&self, event: &mut WriteEvent) -> Result<LogOffset> {
        let mut inner = self.inner.lock();
        let offset = inner.write_record(event)?;
        inner.after_append()?;
        Ok(offset)
    }

    /// Append a batch under one lock, applying the sync policy once at the end.
    ///
    /// This is group commit: with [`SyncPolicy::EveryWrite`] a batch of 500
    /// events costs one device flush, not 500. Returns the offset of the last
    /// event, or `None` for an empty batch.
    pub fn append_batch(&self, events: &mut [WriteEvent]) -> Result<Option<LogOffset>> {
        if events.is_empty() {
            return Ok(None);
        }
        let mut inner = self.inner.lock();
        let mut last = None;
        for event in events.iter_mut() {
            last = Some(inner.write_record(event)?);
        }
        inner.after_append()?;
        Ok(last)
    }

    /// Hold the log open for a run of appends that are flushed once, at the end.
    ///
    /// [`append_batch`](Self::append_batch) does the same for events that are
    /// all known up front. This is for a caller that has to *apply* each event
    /// before it knows the next one -- the bulk path, where a later operation
    /// in the same request may depend on an earlier one -- and so cannot hand
    /// over the whole slice. It keeps the ordering guarantee either way: the
    /// lock is held for the run, so no other writer interleaves.
    ///
    /// The flush happens on `finish`, or on drop if the run was abandoned part
    /// way, so records already written are never left in the process buffer.
    /// Only `finish` reports whether that flush succeeded.
    pub fn batch(&self) -> WalBatch<'_> {
        WalBatch {
            inner: self.inner.lock(),
            finished: false,
        }
    }

    /// Force everything written so far onto the disk, whatever the policy.
    pub fn sync(&self) -> Result<()> {
        self.inner.lock().sync()
    }

    /// Read the log forward from `from`, in offset order.
    ///
    /// The iterator yields `Err` at most once: a checksum failure or short read
    /// mid-iteration means the tail is damaged, so it reports the error and then
    /// ends. Records before the damage are still yielded.
    pub fn replay_from(&self, from: LogOffset) -> WalReplay {
        let inner = self.inner.lock();
        // Only segments that can contain offsets >= from. A segment is relevant
        // if the next segment starts after `from` (or it is the last one).
        let mut wanted: Vec<LogOffset> = Vec::new();
        for (i, base) in inner.segments.iter().enumerate() {
            let next_base = inner.segments.get(i + 1).copied();
            let covers = match next_base {
                Some(nb) => nb > from,
                None => true,
            };
            if covers {
                wanted.push(*base);
            }
        }
        WalReplay {
            dir: inner.dir.clone(),
            segments: wanted.into_iter(),
            current: None,
            from,
            finished: false,
        }
    }

    /// Delete whole segments that contain no offset at or above `offset`.
    ///
    /// Called with a checkpoint's offset: once a snapshot has made the state at
    /// offset N durable, nothing below N will ever be replayed, so those
    /// segments are dead weight. The active segment is never removed, and a
    /// segment is removed only when the *next* segment starts at or below
    /// `offset`, so the record at `offset` itself always survives.
    ///
    /// Returns the number of segments deleted.
    pub fn truncate_before(&self, offset: LogOffset) -> Result<usize> {
        let mut inner = self.inner.lock();
        let mut removed = 0usize;
        while inner.segments.len() > 1 {
            let next_base = inner.segments[1];
            if next_base > offset {
                break;
            }
            let base = inner.segments.remove(0);
            fs::remove_file(segment_path(&inner.dir, base))?;
            removed += 1;
        }
        if removed > 0 {
            let dir = inner.dir.clone();
            fsync_dir_quiet(&dir);
            tracing::debug!(removed, offset, "wal: truncated segments below checkpoint");
        }
        Ok(removed)
    }
}

impl Drop for Wal {
    fn drop(&mut self) {
        if let Some(f) = self.flusher.take() {
            {
                let (lock, cv) = &*f.stop;
                *lock.lock() = true;
                cv.notify_all();
            }
            if let Some(h) = f.handle {
                let _ = h.join();
            }
        }
        // Last chance to get acknowledged writes onto the disk on a clean exit.
        if let Err(e) = self.inner.lock().sync() {
            tracing::warn!(error = %e, "wal: final sync failed");
        }
    }
}

/// A run of appends under one lock, flushed once when it ends.
///
/// See [`Wal::batch`].
pub struct WalBatch<'a> {
    inner: parking_lot::MutexGuard<'a, WalInner>,
    finished: bool,
}

impl WalBatch<'_> {
    /// Write one event into the log, stamping it with its offset.
    ///
    /// Nothing is pushed to the OS until the run ends.
    pub fn append(&mut self, event: &mut WriteEvent) -> Result<LogOffset> {
        self.inner.write_record(event)
    }

    /// End the run: push the buffer to the OS and apply the sync policy once.
    pub fn finish(mut self) -> Result<()> {
        self.finished = true;
        self.inner.after_append()
    }
}

impl Drop for WalBatch<'_> {
    fn drop(&mut self) {
        // Abandoned part way -- an error on one of the appends, or a panic.
        // Whatever was written is already in the buffer and belongs on the OS
        // side of it; the error that ended the run is the one worth reporting,
        // so this one is dropped.
        if !self.finished {
            let _ = self.inner.after_append();
        }
    }
}

fn spawn_flusher(inner: Arc<Mutex<WalInner>>, every: Duration) -> Flusher {
    let stop = Arc::new((Mutex::new(false), Condvar::new()));
    let thread_stop = Arc::clone(&stop);
    let handle = std::thread::Builder::new()
        .name("wagon-wal-flush".into())
        .spawn(move || loop {
            {
                let (lock, cv) = &*thread_stop;
                let mut stopped = lock.lock();
                if !*stopped {
                    cv.wait_for(&mut stopped, every);
                }
                if *stopped {
                    return;
                }
            }
            if let Err(e) = inner.lock().sync() {
                tracing::warn!(error = %e, "wal: background sync failed");
            }
        })
        .ok();
    Flusher { stop, handle }
}

/// Iterator over a range of the log. See [`Wal::replay_from`].
pub struct WalReplay {
    dir: PathBuf,
    segments: std::vec::IntoIter<LogOffset>,
    current: Option<std::io::BufReader<File>>,
    from: LogOffset,
    finished: bool,
}

impl Iterator for WalReplay {
    type Item = Result<WriteEvent>;

    fn next(&mut self) -> Option<Self::Item> {
        loop {
            if self.finished {
                return None;
            }
            if self.current.is_none() {
                let base = self.segments.next()?;
                let path = segment_path(&self.dir, base);
                let mut f = match File::open(&path) {
                    Ok(f) => f,
                    Err(e) => {
                        self.finished = true;
                        return Some(Err(WagonError::Storage(format!(
                            "wal: open {}: {e}",
                            path.display()
                        ))));
                    }
                };
                if let Err(e) = f.seek(SeekFrom::Start(SEG_HEADER_LEN)) {
                    self.finished = true;
                    return Some(Err(e.into()));
                }
                self.current = Some(std::io::BufReader::new(f));
            }
            let reader = self.current.as_mut().expect("just set");
            match read_record(reader) {
                Ok(Some((offset, payload))) => {
                    if offset < self.from {
                        continue;
                    }
                    match serde_json::from_slice::<WriteEvent>(&payload) {
                        Ok(ev) => return Some(Ok(ev)),
                        Err(e) => {
                            self.finished = true;
                            return Some(Err(WagonError::Storage(format!(
                                "wal: record at offset {offset} does not decode: {e}"
                            ))));
                        }
                    }
                }
                Ok(None) => {
                    // Clean end of this segment; move to the next one.
                    self.current = None;
                }
                Err(e) => {
                    self.finished = true;
                    return Some(Err(e));
                }
            }
        }
    }
}

/// Read one record. `Ok(None)` at a clean end of file; `Err` for a torn or
/// corrupt record.
fn read_record(reader: &mut impl Read) -> Result<Option<(LogOffset, Vec<u8>)>> {
    let mut header = [0u8; REC_HEADER_LEN];
    let got = read_as_much_as_possible(reader, &mut header)?;
    if got == 0 {
        return Ok(None);
    }
    if got < REC_HEADER_LEN {
        return Err(WagonError::Storage(format!(
            "wal: torn record header, {got} of {REC_HEADER_LEN} bytes"
        )));
    }
    let offset = LogOffset::from_le_bytes(header[0..8].try_into().expect("8 bytes"));
    let len = u32::from_le_bytes(header[8..12].try_into().expect("4 bytes"));
    let want_crc = u32::from_le_bytes(header[12..16].try_into().expect("4 bytes"));
    if len > MAX_RECORD_BYTES {
        return Err(WagonError::Storage(format!(
            "wal: record at offset {offset} claims {len} bytes; treating as a torn length prefix"
        )));
    }
    let mut payload = vec![0u8; len as usize];
    let got = read_as_much_as_possible(reader, &mut payload)?;
    if got < payload.len() {
        return Err(WagonError::Storage(format!(
            "wal: torn record payload at offset {offset}, {got} of {len} bytes"
        )));
    }
    let crc = crc32_finish(crc32_update(
        crc32_update(crc32_begin(), &header[0..12]),
        &payload,
    ));
    if crc != want_crc {
        return Err(WagonError::Storage(format!(
            "wal: checksum mismatch at offset {offset} (have {crc:08x}, want {want_crc:08x})"
        )));
    }
    Ok(Some((offset, payload)))
}

fn read_as_much_as_possible(reader: &mut impl Read, buf: &mut [u8]) -> Result<usize> {
    let mut filled = 0;
    while filled < buf.len() {
        match reader.read(&mut buf[filled..]) {
            Ok(0) => break,
            Ok(n) => filled += n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e.into()),
        }
    }
    Ok(filled)
}

fn segment_path(dir: &Path, base: LogOffset) -> PathBuf {
    dir.join(format!("{base:020}.wal"))
}

fn list_segments(dir: &Path) -> Result<Vec<LogOffset>> {
    let mut bases = Vec::new();
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if let Some(stem) = name.strip_suffix(".wal") {
            match stem.parse::<LogOffset>() {
                Ok(base) => bases.push(base),
                Err(_) => {
                    tracing::warn!(file = %name, "wal: ignoring unrecognised file in log dir")
                }
            }
        }
    }
    bases.sort_unstable();
    Ok(bases)
}

fn create_segment(dir: &Path, base: LogOffset) -> Result<(BufWriter<File>, u64)> {
    let path = segment_path(dir, base);
    let mut f = OpenOptions::new()
        .create_new(true)
        .write(true)
        .open(&path)?;
    f.write_all(MAGIC)?;
    f.write_all(&base.to_le_bytes())?;
    crate::fsutil::sync_file_all(&f)?;
    let f = OpenOptions::new().append(true).open(&path)?;
    Ok((BufWriter::new(f), SEG_HEADER_LEN))
}

/// Scan every segment, truncate at the first damaged record and drop everything
/// after it. Returns the offset the log should continue from.
fn recover(dir: &Path, segments: &mut Vec<LogOffset>) -> Result<LogOffset> {
    let mut next_offset: LogOffset = 0;
    let mut damaged_from: Option<usize> = None;

    for (i, base) in segments.iter().copied().enumerate() {
        let path = segment_path(dir, base);
        let mut f = File::open(&path)?;
        let mut magic = [0u8; 16];
        let got = read_as_much_as_possible(&mut f, &mut magic)?;
        if got < 16 || &magic[0..8] != MAGIC {
            tracing::warn!(file = %path.display(), "wal: bad segment header, discarding segment and everything after it");
            damaged_from = Some(i);
            break;
        }
        let declared = LogOffset::from_le_bytes(magic[8..16].try_into().expect("8 bytes"));
        if declared != base {
            return Err(WagonError::Storage(format!(
                "wal: {} declares base offset {declared} but is named for {base}",
                path.display()
            )));
        }

        let mut reader = std::io::BufReader::new(f);
        let mut good_len = SEG_HEADER_LEN;
        let mut last_offset: Option<LogOffset> = None;
        let mut torn = false;
        loop {
            match read_record(&mut reader) {
                Ok(Some((offset, payload))) => {
                    let expected = last_offset.map(|o| o + 1).unwrap_or(base);
                    if offset != expected {
                        tracing::warn!(
                            file = %path.display(),
                            found = offset, expected,
                            "wal: offset discontinuity, truncating here"
                        );
                        torn = true;
                        break;
                    }
                    good_len += (REC_HEADER_LEN + payload.len()) as u64;
                    last_offset = Some(offset);
                }
                Ok(None) => break,
                Err(e) => {
                    tracing::warn!(file = %path.display(), error = %e, "wal: damaged record, truncating");
                    torn = true;
                    break;
                }
            }
        }

        let on_disk = fs::metadata(&path)?.len();
        if torn || on_disk != good_len {
            // Trailing garbage of any kind: cut the file back to the last record
            // that verified, and treat every later segment as unreachable.
            let f = OpenOptions::new().write(true).open(&path)?;
            f.set_len(good_len)?;
            crate::fsutil::sync_file_all(&f)?;
            if good_len == SEG_HEADER_LEN && last_offset.is_none() && i > 0 {
                damaged_from = Some(i);
            } else {
                damaged_from = Some(i + 1);
            }
            next_offset = last_offset.map(|o| o + 1).unwrap_or(base);
            break;
        }
        next_offset = last_offset.map(|o| o + 1).unwrap_or(base);
    }

    if let Some(from) = damaged_from {
        for base in segments.split_off(from) {
            tracing::warn!(base, "wal: deleting segment that follows damaged data");
            fs::remove_file(segment_path(dir, base))?;
        }
        if segments.is_empty() {
            next_offset = 0;
        }
    }
    Ok(next_offset)
}

fn fsync_dir_quiet(dir: &Path) {
    crate::fsutil::fsync_dir(dir);
}

#[cfg(test)]
mod tests {
    use super::*;
    use wagon_core::{Document, Value, WriteOp};

    fn event(id: &str) -> WriteEvent {
        WriteEvent {
            offset: 0,
            index: "posts".into(),
            ts: 1_700_000_000_000,
            op: WriteOp::Index {
                doc: Document::new(id).with("title", Value::Str(format!("doc {id}"))),
                if_version: None,
            },
            epoch: Default::default(),
        }
    }

    fn ids(wal: &Wal, from: LogOffset) -> Vec<String> {
        wal.replay_from(from)
            .map(|r| match r.unwrap().op {
                WriteOp::Index { doc, .. } => doc.id,
                other => panic!("unexpected op {other:?}"),
            })
            .collect()
    }

    #[test]
    fn append_and_replay_round_trip() {
        let dir = tempfile::tempdir().unwrap();
        let wal = Wal::open(dir.path(), WalConfig::default()).unwrap();
        for i in 0..20 {
            let mut e = event(&format!("d{i}"));
            let off = wal.append(&mut e).unwrap();
            assert_eq!(off, i, "offsets must be dense and monotonic");
            assert_eq!(e.offset, off, "append stamps the event it was given");
        }
        assert_eq!(wal.next_offset(), 20);

        let replayed: Vec<WriteEvent> = wal.replay_from(0).map(|r| r.unwrap()).collect();
        assert_eq!(replayed.len(), 20);
        for (i, ev) in replayed.iter().enumerate() {
            assert_eq!(ev.offset, i as u64);
            assert_eq!(ev.index, "posts");
        }
        assert_eq!(
            ids(&wal, 0),
            (0..20).map(|i| format!("d{i}")).collect::<Vec<_>>()
        );
        assert_eq!(ids(&wal, 17), vec!["d17", "d18", "d19"]);
        assert!(ids(&wal, 20).is_empty());
    }

    #[test]
    fn survives_reopen_and_keeps_offsets_monotonic() {
        let dir = tempfile::tempdir().unwrap();
        {
            let wal = Wal::open(
                dir.path(),
                WalConfig {
                    sync: SyncPolicy::EveryWrite,
                    ..Default::default()
                },
            )
            .unwrap();
            for i in 0..5 {
                wal.append(&mut event(&format!("a{i}"))).unwrap();
            }
        }
        let wal = Wal::open(dir.path(), WalConfig::default()).unwrap();
        assert_eq!(wal.next_offset(), 5);
        let off = wal.append(&mut event("a5")).unwrap();
        assert_eq!(off, 5);
        assert_eq!(ids(&wal, 0).len(), 6);
    }

    #[test]
    fn batch_append_is_monotonic() {
        let dir = tempfile::tempdir().unwrap();
        let wal = Wal::open(dir.path(), WalConfig::default()).unwrap();
        let mut batch: Vec<WriteEvent> = (0..7).map(|i| event(&format!("b{i}"))).collect();
        let last = wal.append_batch(&mut batch).unwrap().unwrap();
        assert_eq!(last, 6);
        let offsets: Vec<LogOffset> = batch.iter().map(|e| e.offset).collect();
        assert_eq!(offsets, (0..7).collect::<Vec<_>>());
        assert!(wal.append_batch(&mut []).unwrap().is_none());
    }

    #[test]
    fn truncated_tail_is_detected_and_log_recovers() {
        let dir = tempfile::tempdir().unwrap();
        {
            let wal = Wal::open(
                dir.path(),
                WalConfig {
                    sync: SyncPolicy::EveryWrite,
                    ..Default::default()
                },
            )
            .unwrap();
            for i in 0..6 {
                wal.append(&mut event(&format!("t{i}"))).unwrap();
            }
        }
        let path = segment_path(dir.path(), 0);
        let full_len = fs::metadata(&path).unwrap().len();

        // Simulate a crash in the middle of writing the seventh record: a
        // partial record is appended to the file with no valid checksum.
        {
            let mut f = OpenOptions::new().append(true).open(&path).unwrap();
            f.write_all(&[0xAB; 9]).unwrap();
            f.sync_all().unwrap();
        }
        assert!(fs::metadata(&path).unwrap().len() > full_len);

        let wal = Wal::open(dir.path(), WalConfig::default()).unwrap();
        assert_eq!(
            fs::metadata(&path).unwrap().len(),
            full_len,
            "open must truncate the torn tail back to the last good record"
        );
        assert_eq!(
            wal.next_offset(),
            6,
            "the log continues after the last good record"
        );
        assert_eq!(ids(&wal, 0).len(), 6);

        // And the log is usable again.
        assert_eq!(wal.append(&mut event("t6")).unwrap(), 6);
        assert_eq!(ids(&wal, 0).len(), 7);
    }

    #[test]
    fn corrupted_payload_is_detected_and_truncated() {
        let dir = tempfile::tempdir().unwrap();
        {
            let wal = Wal::open(
                dir.path(),
                WalConfig {
                    sync: SyncPolicy::EveryWrite,
                    ..Default::default()
                },
            )
            .unwrap();
            for i in 0..4 {
                wal.append(&mut event(&format!("c{i}"))).unwrap();
            }
        }
        let path = segment_path(dir.path(), 0);
        let mut bytes = fs::read(&path).unwrap();
        // Flip a bit deep inside the last record's payload.
        let n = bytes.len();
        bytes[n - 5] ^= 0b0100_0000;
        fs::write(&path, &bytes).unwrap();

        let wal = Wal::open(dir.path(), WalConfig::default()).unwrap();
        assert_eq!(
            wal.next_offset(),
            3,
            "the record that failed its checksum is discarded"
        );
        assert_eq!(ids(&wal, 0), vec!["c0", "c1", "c2"]);
    }

    #[test]
    fn replay_reports_corruption_introduced_after_open() {
        let dir = tempfile::tempdir().unwrap();
        let wal = Wal::open(
            dir.path(),
            WalConfig {
                sync: SyncPolicy::EveryWrite,
                ..Default::default()
            },
        )
        .unwrap();
        for i in 0..3 {
            wal.append(&mut event(&format!("r{i}"))).unwrap();
        }
        let path = segment_path(dir.path(), 0);
        let mut bytes = fs::read(&path).unwrap();
        let n = bytes.len();
        bytes[n - 3] ^= 0xFF;
        fs::write(&path, &bytes).unwrap();

        let results: Vec<_> = wal.replay_from(0).collect();
        assert_eq!(results.len(), 3, "two good records then one error");
        assert!(results[0].is_ok() && results[1].is_ok());
        assert!(
            results[2].is_err(),
            "a damaged record must surface as an error, never as data"
        );
    }

    #[test]
    fn rolls_segments_and_replays_across_them() {
        let dir = tempfile::tempdir().unwrap();
        let wal = Wal::open(
            dir.path(),
            WalConfig {
                sync: SyncPolicy::Never,
                segment_max_bytes: 512,
            },
        )
        .unwrap();
        for i in 0..60 {
            wal.append(&mut event(&format!("s{i}"))).unwrap();
        }
        assert!(wal.segments().len() > 3, "segments: {:?}", wal.segments());
        assert_eq!(ids(&wal, 0).len(), 60);
        // A mid-log start position must still land exactly.
        assert_eq!(ids(&wal, 55), vec!["s55", "s56", "s57", "s58", "s59"]);
    }

    #[test]
    fn truncate_before_drops_only_fully_superseded_segments() {
        let dir = tempfile::tempdir().unwrap();
        let wal = Wal::open(
            dir.path(),
            WalConfig {
                sync: SyncPolicy::Never,
                segment_max_bytes: 512,
            },
        )
        .unwrap();
        for i in 0..60 {
            wal.append(&mut event(&format!("s{i}"))).unwrap();
        }
        let before = wal.segments();
        assert!(before.len() >= 4);

        // Checkpoint at the base of the third segment: the first two are dead.
        let checkpoint = before[2];
        let removed = wal.truncate_before(checkpoint).unwrap();
        assert_eq!(removed, 2);
        assert_eq!(wal.segments(), before[2..].to_vec());

        // Everything at or after the checkpoint is still replayable.
        let kept = ids(&wal, checkpoint);
        assert_eq!(kept.len() as u64, 60 - checkpoint);
        assert_eq!(kept[0], format!("s{checkpoint}"));

        // The active segment is never removed, however far ahead we ask.
        wal.truncate_before(u64::MAX).unwrap();
        assert_eq!(wal.segments().len(), 1);
        assert_eq!(wal.next_offset(), 60);
    }

    #[test]
    fn truncation_survives_reopen() {
        let dir = tempfile::tempdir().unwrap();
        {
            let wal = Wal::open(
                dir.path(),
                WalConfig {
                    sync: SyncPolicy::EveryWrite,
                    segment_max_bytes: 512,
                },
            )
            .unwrap();
            for i in 0..60 {
                wal.append(&mut event(&format!("s{i}"))).unwrap();
            }
            let base = wal.segments()[2];
            wal.truncate_before(base).unwrap();
        }
        let wal = Wal::open(dir.path(), WalConfig::default()).unwrap();
        assert_eq!(
            wal.next_offset(),
            60,
            "offsets never restart after truncation"
        );
        assert_eq!(wal.append(&mut event("s60")).unwrap(), 60);
    }

    #[test]
    fn every_write_policy_is_durable_without_a_clean_close() {
        let dir = tempfile::tempdir().unwrap();
        let wal = Wal::open(
            dir.path(),
            WalConfig {
                sync: SyncPolicy::EveryWrite,
                ..Default::default()
            },
        )
        .unwrap();
        wal.append(&mut event("durable")).unwrap();
        // Read the bytes back without going through Drop: the record is on disk.
        let bytes = fs::read(segment_path(dir.path(), 0)).unwrap();
        assert!(bytes.len() > SEG_HEADER_LEN as usize);
        std::mem::forget(wal); // no final sync, no flusher join
        let reopened = Wal::open(dir.path(), WalConfig::default()).unwrap();
        assert_eq!(reopened.next_offset(), 1);
    }
}
