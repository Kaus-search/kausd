//! Where the writer gets its events from.
//!
//! Kaus has two deployment modes and one write path. In standalone mode the
//! ordered log is the local [`Wal`]; in replicated mode it is a Kafka/Redpanda
//! partition that every replica consumes independently. The [`Writer`] must not
//! know which it is, so it is written against [`EventSource`] and nothing else.
//!
//! [`Writer`]: crate::Writer

use crate::wal::Wal;
use kaus_core::{LogOffset, Result, WriteEvent};
use std::sync::Arc;

/// An ordered, replayable source of write events.
///
/// # Contract
///
/// * Events are returned in strictly increasing offset order, with no gaps
///   between consecutive `next_batch` calls.
/// * Delivery is **at least once**. A source may hand back an event the writer
///   has already seen — after a reconnect, a rebalance, or a restart from a
///   committed offset that lagged the applied one. The writer deduplicates on
///   offset (see [`crate::Writer`]), so a source is never required to be
///   exactly-once, and no implementation should pretend to be.
/// * `commit_offset` is advisory about *liveness*, not correctness: it tells
///   the source that everything up to and including that offset is durable, so
///   it may release resources (WAL segments, Kafka consumer-group position).
///   Losing a commit may cause redelivery; it may never cause data loss.
/// * `seek` repositions the read cursor. The writer calls it after restoring a
///   snapshot, with the checkpoint's offset.
pub trait EventSource: Send {
    /// Stable name of this source. Used as the key in
    /// [`kaus_core::event::Checkpoint::offsets`], so it must survive restarts
    /// unchanged — a renamed source looks like a brand-new log with no
    /// checkpoint, and the whole history gets replayed.
    fn name(&self) -> &str;

    /// Up to `max` events from the current position. An empty vector means the
    /// source is caught up, not that it is finished.
    fn next_batch(&mut self, max: usize) -> Result<Vec<WriteEvent>>;

    /// Everything up to and including `offset` is durably applied.
    fn commit_offset(&mut self, offset: LogOffset) -> Result<()>;

    /// Set the offset the next `next_batch` will start from.
    fn seek(&mut self, offset: LogOffset) -> Result<()>;

    /// The offset `next_batch` would return first.
    fn position(&self) -> LogOffset;
}

/// [`EventSource`] over the local write-ahead log.
pub struct WalSource {
    name: String,
    wal: Arc<Wal>,
    next: LogOffset,
    truncate_on_commit: bool,
}

impl WalSource {
    /// `name` becomes the checkpoint key; "wal" is the conventional value for
    /// the single local log.
    pub fn new(name: impl Into<String>, wal: Arc<Wal>) -> Self {
        WalSource {
            name: name.into(),
            wal,
            next: 0,
            truncate_on_commit: true,
        }
    }

    /// Stop `commit_offset` from deleting superseded segments. Useful when the
    /// log is also the audit trail, or in tests that want to replay history
    /// after it has been checkpointed.
    pub fn without_truncation(mut self) -> Self {
        self.truncate_on_commit = false;
        self
    }

    pub fn wal(&self) -> &Arc<Wal> {
        &self.wal
    }
}

impl EventSource for WalSource {
    fn name(&self) -> &str {
        &self.name
    }

    fn next_batch(&mut self, max: usize) -> Result<Vec<WriteEvent>> {
        let mut out = Vec::new();
        for item in self.wal.replay_from(self.next).take(max) {
            let ev = item?;
            self.next = ev.offset + 1;
            out.push(ev);
        }
        Ok(out)
    }

    fn commit_offset(&mut self, offset: LogOffset) -> Result<()> {
        if self.truncate_on_commit {
            self.wal.truncate_before(offset)?;
        }
        Ok(())
    }

    fn seek(&mut self, offset: LogOffset) -> Result<()> {
        self.next = offset;
        Ok(())
    }

    fn position(&self) -> LogOffset {
        self.next
    }
}

/// A source that serves a fixed list of events. For tests and for replaying a
/// captured log into a fresh index.
pub struct VecSource {
    name: String,
    events: Vec<WriteEvent>,
    next: LogOffset,
    committed: Option<LogOffset>,
}

impl VecSource {
    pub fn new(name: impl Into<String>, events: Vec<WriteEvent>) -> Self {
        VecSource {
            name: name.into(),
            events,
            next: 0,
            committed: None,
        }
    }

    /// Last offset passed to `commit_offset`, for asserting on in tests.
    pub fn committed(&self) -> Option<LogOffset> {
        self.committed
    }
}

impl EventSource for VecSource {
    fn name(&self) -> &str {
        &self.name
    }

    fn next_batch(&mut self, max: usize) -> Result<Vec<WriteEvent>> {
        let out: Vec<WriteEvent> = self
            .events
            .iter()
            .filter(|e| e.offset >= self.next)
            .take(max)
            .cloned()
            .collect();
        if let Some(last) = out.last() {
            self.next = last.offset + 1;
        }
        Ok(out)
    }

    fn commit_offset(&mut self, offset: LogOffset) -> Result<()> {
        self.committed = Some(offset);
        Ok(())
    }

    fn seek(&mut self, offset: LogOffset) -> Result<()> {
        self.next = offset;
        Ok(())
    }

    fn position(&self) -> LogOffset {
        self.next
    }
}

/// Where a Kafka/Redpanda source goes.
///
/// **Not implemented, and deliberately not stubbed.** The workspace carries no
/// Kafka client (`rdkafka` is not in `[workspace.dependencies]`), and a fake
/// implementation of a replicated log would be worse than none: it would make
/// the replicated mode in SPEC.md look finished when nothing has ever consumed
/// a partition.
///
/// The shape it must take, so that adding it is a new file and not a redesign:
///
/// ```ignore
/// pub struct KafkaSource {
///     consumer: rdkafka::consumer::BaseConsumer,
///     topic: String,
///     partition: i32,
///     next: LogOffset,
/// }
///
/// impl EventSource for KafkaSource {
///     // name()          -> "<topic>-<partition>", stable across restarts so the
///     //                    checkpoint key survives.
///     // next_batch(max) -> poll up to `max` messages, deserialise the payload as
///     //                    a WriteEvent, and overwrite `event.offset` with the
///     //                    Kafka offset. The Kafka offset IS the log offset:
///     //                    there must not be two numbering schemes.
///     // commit_offset   -> consumer.commit(offset + 1, Async). Advisory only.
///     // seek            -> consumer.seek(topic, partition, Offset::Offset(o)).
///     //                    Called after a snapshot restore.
///     // position        -> self.next
/// }
/// ```
///
/// Two things the implementation must get right, both of which the rest of this
/// crate is already built for:
///
/// 1. **One partition per index.** Ordering is per-partition in Kafka, and SPEC
///    non-negotiable 4 is one ordered log per index. Spreading an index across
///    partitions silently gives up the ordering the single-writer design rests on.
/// 2. **At-least-once is fine.** The consumer-group offset will lag the applied
///    offset after a crash, so events get redelivered. The writer's offset fence
///    already drops them; see the idempotence section on [`crate::Writer`].
pub mod kafka {}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::wal::{Wal, WalConfig};
    use kaus_core::{Document, WriteOp};

    fn event(id: &str) -> WriteEvent {
        WriteEvent {
            offset: 0,
            index: "posts".into(),
            ts: 0,
            op: WriteOp::Index {
                doc: Document::new(id),
                if_version: None,
            },
            epoch: Default::default(),
        }
    }

    #[test]
    fn wal_source_streams_in_order_and_seeks() {
        let dir = tempfile::tempdir().unwrap();
        let wal = Arc::new(Wal::open(dir.path(), WalConfig::default()).unwrap());
        for i in 0..10 {
            wal.append(&mut event(&format!("d{i}"))).unwrap();
        }
        let mut src = WalSource::new("wal", Arc::clone(&wal)).without_truncation();
        assert_eq!(src.position(), 0);

        let first = src.next_batch(4).unwrap();
        assert_eq!(first.len(), 4);
        assert_eq!(first[0].offset, 0);
        assert_eq!(src.position(), 4);

        let rest = src.next_batch(100).unwrap();
        assert_eq!(rest.len(), 6);
        assert_eq!(rest[5].offset, 9);
        assert!(
            src.next_batch(10).unwrap().is_empty(),
            "caught up, not finished"
        );

        src.seek(7).unwrap();
        let after_seek = src.next_batch(100).unwrap();
        assert_eq!(
            after_seek.iter().map(|e| e.offset).collect::<Vec<_>>(),
            vec![7, 8, 9]
        );
    }

    #[test]
    fn wal_source_commit_truncates_segments() {
        let dir = tempfile::tempdir().unwrap();
        let wal = Arc::new(
            Wal::open(
                dir.path(),
                WalConfig {
                    segment_max_bytes: 400,
                    ..Default::default()
                },
            )
            .unwrap(),
        );
        for i in 0..60 {
            wal.append(&mut event(&format!("d{i}"))).unwrap();
        }
        let segments_before = wal.segments().len();
        assert!(segments_before > 2);

        let mut src = WalSource::new("wal", Arc::clone(&wal));
        let checkpoint = wal.segments()[2];
        src.commit_offset(checkpoint).unwrap();
        assert!(wal.segments().len() < segments_before);
        assert_eq!(wal.segments()[0], checkpoint);
    }

    #[test]
    fn vec_source_replays_and_records_commits() {
        let mut events: Vec<WriteEvent> = (0..5).map(|i| event(&format!("v{i}"))).collect();
        for (i, e) in events.iter_mut().enumerate() {
            e.offset = i as u64;
        }
        let mut src = VecSource::new("test", events);
        assert_eq!(src.next_batch(2).unwrap().len(), 2);
        src.commit_offset(1).unwrap();
        assert_eq!(src.committed(), Some(1));
        src.seek(0).unwrap();
        assert_eq!(
            src.next_batch(99).unwrap().len(),
            5,
            "a source may redeliver"
        );
    }
}
