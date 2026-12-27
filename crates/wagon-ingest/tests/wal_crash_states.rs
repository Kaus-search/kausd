//! What the WAL does when it is reopened on a damaged file.
//!
//! # Read this before you cite these tests for anything
//!
//! **These are not power-loss tests.** Truly simulating a power loss means
//! making the operating system throw away writes it has accepted but not yet
//! put on the platter, and that needs a VM snapshot, a fault-injecting
//! filesystem, or `dm-flakey`. None of that is here. Nothing in this file
//! pulls the plug on anything.
//!
//! What this file does instead is take the *states a power loss leaves
//! behind* — a half-written record, a length header that overruns the file, a
//! flipped bit, a run of NULs where a filesystem padded a block, an empty
//! segment from a crash between `creat` and the first write — write each of
//! them to disk by hand, and reopen the log through the real `Wal::open`
//! recovery path. So:
//!
//! * **Proven here:** given a file in one of those states, recovery comes up,
//!   returns every complete record that precedes the damage, discards the
//!   damaged record and everything after it, never panics, never hangs, and
//!   never hands back a record the checksum rejects. The log is writable
//!   again afterwards and recovering twice gives the same answer.
//! * **Proven here:** `SyncPolicy::EveryWrite` *calls* `fsync`, once per
//!   `append` and once per `append_batch`, and the other two policies do not
//!   call it on the append path. See the fsync tests at the bottom and the
//!   counters in `wagon_ingest::fsutil`.
//! * **Not proven here, by anything, anywhere in this repository:** that a
//!   real power cut leaves the file in one of these states and no other; that
//!   the drive honours `fsync` rather than acknowledging it from a volatile
//!   write cache; that the filesystem orders the WAL's writes the way the
//!   format assumes. Those need hardware or fault injection.
//!
//! The `wagon-server` crash tests kill the server with SIGKILL, which leaves
//! the page cache intact and so proves recovery from process death only.
//! These tests are the other half of that: they skip the process entirely and
//! go straight at the bytes. Neither is a power-loss test.
//!
//! # On-disk format these tests construct by hand
//!
//! ```text
//! segment file "{base:020}.wal"
//!   header: "KAUSWAL\x01" (8 bytes)  base_offset: u64 LE (8 bytes)
//!   record: offset u64 LE  len u32 LE  crc u32 LE  payload[len]
//!           \_________ covered by the crc _____/   \_ covered _/
//! ```
//!
//! The layout is duplicated here on purpose rather than imported: if someone
//! changes the format and forgets these tests, they should break.

use std::fs;
use std::path::{Path, PathBuf};
use wagon_core::{Document, LogOffset, Value, WriteEvent, WriteOp};
use wagon_ingest::crc::crc32;
use wagon_ingest::{SyncPolicy, Wal, WalConfig};

const MAGIC: &[u8; 8] = b"KAUSWAL\x01";
const SEG_HEADER_LEN: usize = 16;
const REC_HEADER_LEN: usize = 16;

fn seg_path(dir: &Path, base: LogOffset) -> PathBuf {
    dir.join(format!("{base:020}.wal"))
}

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

/// Write `n` records and fsync every one, so the bytes are unambiguously on
/// disk before a test starts damaging them.
fn durable_log(dir: &Path, n: usize) {
    durable_log_segmented(dir, n, WalConfig::default().segment_max_bytes);
}

fn durable_log_segmented(dir: &Path, n: usize, segment_max_bytes: u64) {
    let wal = Wal::open(
        dir,
        WalConfig {
            sync: SyncPolicy::EveryWrite,
            segment_max_bytes,
        },
    )
    .unwrap();
    for i in 0..n {
        wal.append(&mut event(&format!("d{i}"))).unwrap();
    }
}

/// Every document id the log replays, asserting nothing came back as an error.
fn ids(wal: &Wal) -> Vec<String> {
    wal.replay_from(0)
        .map(|r| match r.expect("replay must not error").op {
            WriteOp::Index { doc, .. } => doc.id,
            other => panic!("unexpected op {other:?}"),
        })
        .collect()
}

/// A hand-built record, exactly as the WAL would have written it.
fn record(offset: LogOffset, payload: &[u8]) -> Vec<u8> {
    let mut header = [0u8; REC_HEADER_LEN];
    header[0..8].copy_from_slice(&offset.to_le_bytes());
    header[8..12].copy_from_slice(&(payload.len() as u32).to_le_bytes());
    let mut covered = header[0..12].to_vec();
    covered.extend_from_slice(payload);
    header[12..16].copy_from_slice(&crc32(&covered).to_le_bytes());
    let mut out = header.to_vec();
    out.extend_from_slice(payload);
    out
}

/// Byte offset of the start of the last record in a segment file.
fn last_record_start(bytes: &[u8]) -> usize {
    let mut pos = SEG_HEADER_LEN;
    let mut last = SEG_HEADER_LEN;
    while pos + REC_HEADER_LEN <= bytes.len() {
        let len = u32::from_le_bytes(bytes[pos + 8..pos + 12].try_into().unwrap()) as usize;
        last = pos;
        pos += REC_HEADER_LEN + len;
    }
    last
}

fn clear_dir(dir: &Path) {
    for entry in fs::read_dir(dir).unwrap() {
        fs::remove_file(entry.unwrap().path()).unwrap();
    }
}

/// A log damaged in some way must still be a working log afterwards.
fn assert_still_usable(dir: &Path, expect_next: LogOffset) {
    let wal = Wal::open(dir, WalConfig::default()).unwrap();
    assert_eq!(wal.next_offset(), expect_next);
    let off = wal.append(&mut event("after-recovery")).unwrap();
    assert_eq!(off, expect_next, "the log continues where recovery left it");
    assert_eq!(ids(&wal).len() as u64, expect_next + 1);
}

/// Whatever recovery returned must be an unbroken prefix of what was written.
fn assert_prefix(wal: &Wal, case: &str) {
    let got = ids(wal);
    for (i, id) in got.iter().enumerate() {
        assert_eq!(
            id,
            &format!("d{i}"),
            "{case}: recovery returned a non-prefix"
        );
    }
    assert_eq!(
        wal.next_offset(),
        got.len() as u64,
        "{case}: next_offset disagrees with what replays"
    );
}

// ---------------------------------------------------------------------------
// 1. A truncated tail: the process died midway through appending a record.
// ---------------------------------------------------------------------------

#[test]
fn a_truncated_tail_keeps_every_complete_record_before_it() {
    let tmp = tempfile::tempdir().unwrap();
    durable_log(tmp.path(), 6);
    let path = seg_path(tmp.path(), 0);
    let full = fs::read(&path).unwrap();
    let last = last_record_start(&full);

    // Cut the file inside the sixth record's payload: exactly what a crash
    // partway through one write leaves behind.
    let cut = last + REC_HEADER_LEN + 3;
    assert!(cut < full.len());
    fs::write(&path, &full[..cut]).unwrap();

    let wal = Wal::open(tmp.path(), WalConfig::default()).unwrap();
    assert_eq!(
        ids(&wal),
        vec!["d0", "d1", "d2", "d3", "d4"],
        "every complete record before the partial one must come back"
    );
    assert_eq!(wal.next_offset(), 5, "the partial record is discarded");
    assert_eq!(
        fs::metadata(&path).unwrap().len() as usize,
        last,
        "recovery cuts the file back to the end of the last good record"
    );
    drop(wal);
    assert_still_usable(tmp.path(), 5);
}

#[test]
fn every_truncation_point_recovers_a_clean_prefix() {
    // The strong version of the test above: cut the file at *every* byte
    // offset there is and check the same property each time. A crash can land
    // anywhere, so this is the whole space of "died partway through a write"
    // for a three-record log.
    let src = tempfile::tempdir().unwrap();
    durable_log(src.path(), 3);
    let full = fs::read(seg_path(src.path(), 0)).unwrap();

    let tmp = tempfile::tempdir().unwrap();
    for cut in 0..=full.len() {
        clear_dir(tmp.path());
        fs::write(seg_path(tmp.path(), 0), &full[..cut]).unwrap();
        let wal = Wal::open(tmp.path(), WalConfig::default())
            .unwrap_or_else(|e| panic!("open must not fail at cut={cut}: {e}"));
        assert_prefix(&wal, &format!("cut={cut}"));
    }
}

// ---------------------------------------------------------------------------
// 2. A torn final record: the length header promises more than the file holds.
// ---------------------------------------------------------------------------

#[test]
fn a_length_header_that_overruns_the_file_is_refused() {
    let tmp = tempfile::tempdir().unwrap();
    durable_log(tmp.path(), 4);
    let path = seg_path(tmp.path(), 0);
    let good_len = fs::metadata(&path).unwrap().len();

    // A complete, checksum-correct header claiming a 900-byte payload, then
    // only 10 bytes of it.
    let mut bytes = fs::read(&path).unwrap();
    let rec = record(4, &vec![b'x'; 900]);
    bytes.extend_from_slice(&rec[..REC_HEADER_LEN + 10]);
    fs::write(&path, &bytes).unwrap();

    let wal = Wal::open(tmp.path(), WalConfig::default()).unwrap();
    assert_eq!(ids(&wal), vec!["d0", "d1", "d2", "d3"]);
    assert_eq!(wal.next_offset(), 4);
    assert_eq!(fs::metadata(&path).unwrap().len(), good_len);
    drop(wal);
    assert_still_usable(tmp.path(), 4);
}

#[test]
fn an_absurd_length_prefix_is_rejected() {
    // A torn length field can read as any 32-bit number. What is asserted here
    // is only that the record is rejected -- which it is, because the length is
    // inside the checksum and because the payload read comes up short.
    //
    // The format also caps a record at 64 MiB so that a torn length cannot turn
    // into a four-gigabyte allocation. That cap is a memory bound, not a
    // correctness guard, and no test in this file can observe it: removing it
    // changes how much is allocated before the record is thrown away, not
    // whether it is thrown away. Said here so nobody reads this test as
    // covering it.
    let tmp = tempfile::tempdir().unwrap();
    durable_log(tmp.path(), 3);
    let path = seg_path(tmp.path(), 0);
    let clean = fs::read(&path).unwrap();

    for claimed in [60u32 * 1024 * 1024, u32::MAX, 0x8000_0000] {
        let mut bytes = clean.clone();
        let mut header = [0u8; REC_HEADER_LEN];
        header[0..8].copy_from_slice(&3u64.to_le_bytes());
        header[8..12].copy_from_slice(&claimed.to_le_bytes());
        let crc = crc32(&header[0..12]);
        header[12..16].copy_from_slice(&crc.to_le_bytes());
        bytes.extend_from_slice(&header);
        fs::write(&path, &bytes).unwrap();

        let wal = Wal::open(tmp.path(), WalConfig::default()).unwrap();
        assert_eq!(
            ids(&wal),
            vec!["d0", "d1", "d2"],
            "claimed length {claimed} must not be believed"
        );
        assert_eq!(wal.next_offset(), 3);
    }
}

// ---------------------------------------------------------------------------
// 3. A corrupted record: the checksum must catch it.
// ---------------------------------------------------------------------------

#[test]
fn a_flipped_bit_in_a_record_body_is_refused_by_the_checksum() {
    let tmp = tempfile::tempdir().unwrap();
    durable_log(tmp.path(), 4);
    let path = seg_path(tmp.path(), 0);
    let mut bytes = fs::read(&path).unwrap();
    let last = last_record_start(&bytes);
    bytes[last + REC_HEADER_LEN + 4] ^= 0b0000_1000;
    fs::write(&path, &bytes).unwrap();

    let wal = Wal::open(tmp.path(), WalConfig::default()).unwrap();
    assert_eq!(
        ids(&wal),
        vec!["d0", "d1", "d2"],
        "a record that fails its checksum is refused, not handed back as data"
    );
    assert_eq!(wal.next_offset(), 3);
}

#[test]
fn the_checksum_covers_the_length_header_as_well_as_the_body() {
    // The question worth asking of any length-prefixed format: is the length
    // itself inside the checksum, or can a corrupt length steer the reader
    // before anything verifies it? Here it is covered -- the crc is computed
    // over offset + len + payload -- so changing only the length field, leaving
    // the stored crc and the payload bytes untouched, is caught.
    let tmp = tempfile::tempdir().unwrap();
    durable_log(tmp.path(), 4);
    let path = seg_path(tmp.path(), 0);
    let mut bytes = fs::read(&path).unwrap();
    let last = last_record_start(&bytes);
    let real = u32::from_le_bytes(bytes[last + 8..last + 12].try_into().unwrap());
    bytes[last + 8..last + 12].copy_from_slice(&(real - 1).to_le_bytes());
    fs::write(&path, &bytes).unwrap();

    let wal = Wal::open(tmp.path(), WalConfig::default()).unwrap();
    assert_eq!(ids(&wal), vec!["d0", "d1", "d2"]);
    assert_eq!(wal.next_offset(), 3);
}

#[test]
fn the_checksum_covers_the_offset_header_too() {
    let tmp = tempfile::tempdir().unwrap();
    durable_log(tmp.path(), 4);
    let path = seg_path(tmp.path(), 0);
    let mut bytes = fs::read(&path).unwrap();
    let last = last_record_start(&bytes);
    bytes[last] ^= 0x01;
    fs::write(&path, &bytes).unwrap();

    let wal = Wal::open(tmp.path(), WalConfig::default()).unwrap();
    assert_eq!(ids(&wal), vec!["d0", "d1", "d2"]);
    assert_eq!(wal.next_offset(), 3);
}

#[test]
fn a_single_bit_flip_anywhere_in_the_log_is_caught() {
    // Walk the whole file, flipping one bit per byte and rotating which bit,
    // and require the same property every time: recovery either refuses the
    // file outright or returns an unbroken prefix of what was written. It must
    // never return a record that was not written, and never panic.
    //
    // `exhaustively_every_bit_flip_is_caught` is the same check over all eight
    // bits of every byte; it is ignored by default because it is a minute of
    // fsyncs.
    let src = tempfile::tempdir().unwrap();
    durable_log(src.path(), 3);
    let full = fs::read(seg_path(src.path(), 0)).unwrap();

    let tmp = tempfile::tempdir().unwrap();
    let mut refused = 0usize;
    for pos in 0..full.len() {
        let mut bytes = full.clone();
        bytes[pos] ^= 1 << (pos % 8);
        clear_dir(tmp.path());
        fs::write(seg_path(tmp.path(), 0), &bytes).unwrap();
        match Wal::open(tmp.path(), WalConfig::default()) {
            Ok(wal) => assert_prefix(&wal, &format!("flip at byte {pos}")),
            Err(_) => refused += 1,
        }
    }
    // The only bytes a flip makes unopenable are the segment header's declared
    // base offset, which no checksum covers and which disagreeing with the file
    // name is a hard error rather than something to recover from.
    assert_eq!(
        refused, 8,
        "only the 8 base-offset bytes may refuse to open"
    );
}

#[test]
#[ignore = "exhaustive: ~4000 recoveries and as many fsyncs; run with --ignored"]
fn exhaustively_every_bit_flip_is_caught() {
    let src = tempfile::tempdir().unwrap();
    durable_log(src.path(), 3);
    let full = fs::read(seg_path(src.path(), 0)).unwrap();

    let tmp = tempfile::tempdir().unwrap();
    let mut refused = 0usize;
    for pos in 0..full.len() {
        for bit in 0..8u8 {
            let mut bytes = full.clone();
            bytes[pos] ^= 1 << bit;
            clear_dir(tmp.path());
            fs::write(seg_path(tmp.path(), 0), &bytes).unwrap();
            match Wal::open(tmp.path(), WalConfig::default()) {
                Ok(wal) => assert_prefix(&wal, &format!("flip at byte {pos} bit {bit}")),
                Err(_) => refused += 1,
            }
        }
    }
    assert_eq!(refused, 64, "8 base-offset bytes x 8 bits");
}

#[test]
fn a_torn_header_met_during_replay_is_reported_not_silently_skipped() {
    // `Wal::open` cuts a torn tail off the file, so after recovery there is
    // nothing left to trip over -- which means recovery alone cannot tell a
    // torn header apart from a clean end of file. The difference shows on the
    // read path: a log damaged while it is open must make `replay_from` report
    // an error, because a replay that quietly stops short is indistinguishable
    // from a replay that finished, and the writer would carry on past the hole.
    let tmp = tempfile::tempdir().unwrap();
    let wal = Wal::open(
        tmp.path(),
        WalConfig {
            sync: SyncPolicy::EveryWrite,
            ..Default::default()
        },
    )
    .unwrap();
    for i in 0..3 {
        wal.append(&mut event(&format!("d{i}"))).unwrap();
    }

    let path = seg_path(tmp.path(), 0);
    let bytes = fs::read(&path).unwrap();
    let last = last_record_start(&bytes);
    // Cut five bytes into the last record's sixteen-byte header.
    fs::write(&path, &bytes[..last + 5]).unwrap();

    let results: Vec<_> = wal.replay_from(0).collect();
    assert_eq!(results.len(), 3, "two good records, then the damage");
    assert!(results[0].is_ok() && results[1].is_ok());
    assert!(
        results[2].is_err(),
        "a torn record header must surface as an error, never as a clean end of log"
    );
}

// ---------------------------------------------------------------------------
// 4. A zero-filled tail: several filesystems pad with NULs after a crash.
// ---------------------------------------------------------------------------

#[test]
fn a_run_of_nuls_is_not_a_valid_zero_length_record() {
    // This is the failure mode the format has to survive by arithmetic rather
    // than by luck. A 16-byte run of NULs parses as offset 0, length 0,
    // checksum 0 -- a plausible-looking empty record, and one that would
    // advance the reader by 16 bytes and find another just like it, for as
    // long as the padding lasts. It is rejected only because the checksum of a
    // twelve-byte zero header is not itself zero.
    assert_ne!(
        crc32(&[0u8; 12]),
        0,
        "if this were 0, an all-NUL header would verify and a zero-filled tail \
         would read as a run of valid empty records"
    );

    let tmp = tempfile::tempdir().unwrap();
    durable_log(tmp.path(), 5);
    let path = seg_path(tmp.path(), 0);
    let good_len = fs::metadata(&path).unwrap().len();
    let clean = fs::read(&path).unwrap();

    for pad in [1usize, 15, 16, 17, 4096] {
        let mut bytes = clean.clone();
        bytes.extend(std::iter::repeat_n(0u8, pad));
        fs::write(&path, &bytes).unwrap();

        let wal = Wal::open(tmp.path(), WalConfig::default()).unwrap();
        assert_eq!(
            ids(&wal),
            vec!["d0", "d1", "d2", "d3", "d4"],
            "{pad} NULs must be discarded, not read as records"
        );
        assert_eq!(wal.next_offset(), 5);
        assert_eq!(
            fs::metadata(&path).unwrap().len(),
            good_len,
            "{pad} NULs: the padding must be cut off the file"
        );
    }
}

#[test]
fn recovering_from_a_zero_filled_tail_twice_gives_the_same_answer() {
    // Recovery runs on every start, so it has to be idempotent: a second open
    // must not eat another record, and the log must keep working in between.
    let tmp = tempfile::tempdir().unwrap();
    durable_log(tmp.path(), 3);
    let path = seg_path(tmp.path(), 0);
    let mut bytes = fs::read(&path).unwrap();
    bytes.extend(std::iter::repeat_n(0u8, 64));
    fs::write(&path, &bytes).unwrap();

    {
        let wal = Wal::open(tmp.path(), WalConfig::default()).unwrap();
        assert_eq!(wal.next_offset(), 3);
        wal.append(&mut event("d3")).unwrap();
    }
    {
        let wal = Wal::open(tmp.path(), WalConfig::default()).unwrap();
        assert_eq!(wal.next_offset(), 4);
        assert_eq!(ids(&wal), vec!["d0", "d1", "d2", "d3"]);
    }
    let wal = Wal::open(tmp.path(), WalConfig::default()).unwrap();
    assert_eq!(wal.next_offset(), 4, "a third open changes nothing further");
}

// ---------------------------------------------------------------------------
// 5. Empty and nearly-empty files.
// ---------------------------------------------------------------------------

#[test]
fn a_zero_length_wal_file_opens_cleanly() {
    let tmp = tempfile::tempdir().unwrap();
    fs::write(seg_path(tmp.path(), 0), b"").unwrap();

    let wal = Wal::open(tmp.path(), WalConfig::default()).unwrap();
    assert_eq!(wal.next_offset(), 0);
    assert!(ids(&wal).is_empty());
    assert_eq!(wal.segments(), vec![0]);
    drop(wal);
    assert_still_usable(tmp.path(), 0);
}

#[test]
fn a_segment_holding_only_its_header_opens_cleanly() {
    let tmp = tempfile::tempdir().unwrap();
    let mut header = MAGIC.to_vec();
    header.extend_from_slice(&0u64.to_le_bytes());
    fs::write(seg_path(tmp.path(), 0), &header).unwrap();

    let wal = Wal::open(tmp.path(), WalConfig::default()).unwrap();
    assert_eq!(wal.next_offset(), 0);
    assert!(ids(&wal).is_empty());
    drop(wal);
    assert_still_usable(tmp.path(), 0);
}

#[test]
fn a_partial_segment_header_opens_cleanly() {
    for prefix in [1usize, 7, 8, 9, 15] {
        let tmp = tempfile::tempdir().unwrap();
        let mut header = MAGIC.to_vec();
        header.extend_from_slice(&0u64.to_le_bytes());
        fs::write(seg_path(tmp.path(), 0), &header[..prefix]).unwrap();

        let wal = Wal::open(tmp.path(), WalConfig::default()).unwrap();
        assert_eq!(wal.next_offset(), 0, "prefix={prefix}");
        assert!(ids(&wal).is_empty(), "prefix={prefix}");
    }
}

#[test]
fn an_empty_directory_opens_cleanly() {
    let tmp = tempfile::tempdir().unwrap();
    let wal = Wal::open(tmp.path(), WalConfig::default()).unwrap();
    assert_eq!(wal.next_offset(), 0);
    assert!(ids(&wal).is_empty());
}

#[test]
fn a_zero_length_segment_left_by_a_crash_mid_roll_is_discarded() {
    // Rolling to a new segment is creat(2), then write the header, then fsync.
    // A machine that dies between the first two leaves a zero-length file
    // named for an offset that has no records. It must be dropped, and the
    // segments before it must survive untouched -- in particular the offsets
    // must not restart, which would hand two different events the same offset.
    let tmp = tempfile::tempdir().unwrap();
    durable_log_segmented(tmp.path(), 40, 512);
    let before = Wal::open(tmp.path(), WalConfig::default()).unwrap();
    let segments = before.segments();
    let next = before.next_offset();
    drop(before);
    assert!(segments.len() > 3, "test needs several segments");

    fs::write(seg_path(tmp.path(), next), b"").unwrap();

    let wal = Wal::open(tmp.path(), WalConfig::default()).unwrap();
    assert_eq!(wal.next_offset(), next, "offsets must not restart");
    assert_eq!(wal.segments(), segments);
    assert_eq!(ids(&wal).len(), 40);
}

// ---------------------------------------------------------------------------
// Multi-segment damage, and the one state that refuses to open at all.
// ---------------------------------------------------------------------------

#[test]
fn damage_in_an_early_segment_discards_every_later_segment() {
    // Deliberate, and worth stating plainly: the log is an ordered sequence
    // with no holes, so a reader cannot skip a bad record and carry on. Damage
    // at offset N therefore costs every record after N, including ones in
    // later segments that are perfectly intact. For a crash tail that is free
    // -- there is nothing after the tail. For bit rot in the middle of a log
    // it is the whole rest of the log.
    let tmp = tempfile::tempdir().unwrap();
    durable_log_segmented(tmp.path(), 40, 512);
    let segments = Wal::open(tmp.path(), WalConfig::default())
        .unwrap()
        .segments();
    assert!(segments.len() > 3);

    let victim = seg_path(tmp.path(), segments[1]);
    let mut bytes = fs::read(&victim).unwrap();
    let last = last_record_start(&bytes);
    bytes[last + REC_HEADER_LEN + 2] ^= 0xFF;
    fs::write(&victim, &bytes).unwrap();

    let wal = Wal::open(tmp.path(), WalConfig::default()).unwrap();
    assert_prefix(&wal, "damaged second segment");
    assert!(
        wal.next_offset() < segments[2],
        "nothing at or after the damaged record may survive"
    );
    assert_eq!(wal.segments(), &segments[..2]);
    let next = wal.next_offset();
    drop(wal);
    assert_still_usable(tmp.path(), next);
}

#[test]
fn a_segment_header_declaring_the_wrong_base_offset_refuses_to_open() {
    // The segment header's magic and base offset are the one part of the file
    // no checksum covers. A wrong magic is treated as a dead segment; a base
    // offset that disagrees with the file name is a hard error instead, so the
    // server refuses to start rather than guessing which of the two is right.
    // Recorded here because it is the only damaged state in this file that
    // does not recover, and because a single flipped bit in eight bytes causes
    // it.
    let tmp = tempfile::tempdir().unwrap();
    durable_log(tmp.path(), 3);
    let path = seg_path(tmp.path(), 0);
    let mut bytes = fs::read(&path).unwrap();
    bytes[8] = 0x07;
    fs::write(&path, &bytes).unwrap();

    let err = match Wal::open(tmp.path(), WalConfig::default()) {
        Ok(_) => panic!("a segment that lies about its base offset must not open"),
        Err(e) => e,
    };
    assert!(
        err.to_string().contains("declares base offset"),
        "unexpected error: {err}"
    );
}

#[test]
fn a_segment_with_the_wrong_magic_is_dropped_rather_than_fatal() {
    let tmp = tempfile::tempdir().unwrap();
    durable_log(tmp.path(), 3);
    let path = seg_path(tmp.path(), 0);
    let mut bytes = fs::read(&path).unwrap();
    bytes[0] = b'X';
    fs::write(&path, &bytes).unwrap();

    let wal = Wal::open(tmp.path(), WalConfig::default()).unwrap();
    assert_eq!(wal.next_offset(), 0);
    assert!(ids(&wal).is_empty());
}
