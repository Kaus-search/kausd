//! The ordered log a node appends to, whichever kind it is.
//!
//! [`EventSource`] is the read side and has been since the beginning. This is
//! the write side, and it exists for the same reason: the engine should not
//! know whether its log is a file on this machine or a partition on a broker.
//!
//! # One topic per index
//!
//! Each index has its own log, as it has always had its own WAL. That keeps
//! every existing invariant intact -- offsets are per index, checkpoints are
//! per index, and `Writer::apply` still refuses anything but the next offset.
//! A single shared topic would have meant one offset space across indices and
//! a rewrite of all three.
//!
//! # What a leader does, and what a replica does
//!
//! A leader appends and applies in one critical section, exactly as it did
//! with a local WAL. It does not consume its own writes back: it already has
//! them, and reading them again would be a second path to the same state.
//!
//! A replica never appends. It consumes the same partition from its own
//! position and applies what it finds. That is the whole of replication here:
//! two nodes, one log, no conversation between them.

use crate::kafka::KafkaSource;
use crate::source::EventSource;
use crate::wal::Wal;
use std::sync::{Arc, Mutex};
use wagon_core::{LogOffset, Result, WagonError, WriteEvent};

/// Where a node's write events are ordered and kept.
#[derive(Clone)]
pub enum WriteLog {
    /// A file on this machine. One node, and its durability is this disk's.
    Local(Arc<Wal>),
    /// A partition on a broker, which every replica of this index reads.
    ///
    /// Behind a `Mutex` because consuming moves a cursor, and a leader uses
    /// the same connection to append and to replay its own tail at boot.
    Remote(Arc<Mutex<KafkaSource>>),
}

impl WriteLog {
    /// Hold the log open for a run of appends, ended once by `finish`.
    ///
    /// What this saves depends on the log. A local WAL takes its lock and
    /// pushes its buffer to the OS once for the run instead of once per event.
    /// A broker is told one event at a time either way -- the caller applies
    /// each before it knows the next -- but the connection's lock is taken
    /// once, and a leader replaying its own tail cannot interleave.
    pub fn batch(&self) -> LogBatch<'_> {
        match self {
            WriteLog::Local(wal) => LogBatch::Local(wal.batch()),
            WriteLog::Remote(kafka) => LogBatch::Remote(kafka.lock().expect("kafka log lock")),
        }
    }

    /// Append `event`, giving it the offset the log assigned.
    ///
    /// The offset is written back into the event because that is what the
    /// writer applies and what the checkpoint records. A local WAL chooses it;
    /// a broker does, and tells us after the fact.
    pub fn append(&self, event: &mut WriteEvent) -> Result<LogOffset> {
        match self {
            WriteLog::Local(wal) => wal.append(event),
            WriteLog::Remote(kafka) => {
                let kafka = kafka.lock().expect("kafka log lock");
                let offsets = kafka.produce(std::slice::from_ref(event))?;
                let offset = offsets.first().copied().ok_or_else(|| {
                    WagonError::Storage("kafka: produce returned no offset".into())
                })?;
                event.offset = offset;
                Ok(offset)
            }
        }
    }

    /// Make everything appended so far durable.
    ///
    /// A broker has already acknowledged the write by the time `append`
    /// returns, so there is nothing further to force.
    pub fn sync(&self) -> Result<()> {
        match self {
            WriteLog::Local(wal) => wal.sync(),
            WriteLog::Remote(_) => Ok(()),
        }
    }

    /// Whether this node may append at all.
    pub fn is_remote(&self) -> bool {
        matches!(self, WriteLog::Remote(_))
    }

    /// Read `max` events from `from`, for replaying a tail or following a
    /// leader.
    /// The offset one past the last record, or `None` for a local WAL.
    ///
    /// Only a shared log has an end that means anything to another node. A
    /// local WAL's end is a fact about this process, and leadership is not a
    /// question a single-writer deployment asks.
    pub fn end_offset(&self) -> Result<Option<LogOffset>> {
        match self {
            WriteLog::Local(_) => Ok(None),
            WriteLog::Remote(k) => {
                let source = k.lock().expect("kafka source lock");
                source.end_offset().map(Some)
            }
        }
    }

    pub fn read_from(&self, name: &str, from: LogOffset, max: usize) -> Result<Vec<WriteEvent>> {
        match self {
            WriteLog::Local(wal) => {
                let mut source = crate::source::WalSource::new(name, Arc::clone(wal));
                source.seek(from)?;
                source.next_batch(max)
            }
            WriteLog::Remote(kafka) => {
                let mut kafka = kafka.lock().expect("kafka log lock");
                kafka.seek(from)?;
                kafka.next_batch(max)
            }
        }
    }
}

impl std::fmt::Debug for WriteLog {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            WriteLog::Local(_) => f.write_str("WriteLog::Local"),
            WriteLog::Remote(k) => {
                let topic = k.lock().map(|k| k.topic().to_string()).unwrap_or_default();
                write!(f, "WriteLog::Remote({topic})")
            }
        }
    }
}

/// A run of appends on one log. See [`WriteLog::batch`].
pub enum LogBatch<'a> {
    /// The local WAL's own batch, flushed when the run ends.
    Local(crate::wal::WalBatch<'a>),
    /// The broker connection, held for the run.
    Remote(std::sync::MutexGuard<'a, KafkaSource>),
}

impl LogBatch<'_> {
    /// Append one event, giving it the offset the log assigned.
    pub fn append(&mut self, event: &mut WriteEvent) -> Result<LogOffset> {
        match self {
            LogBatch::Local(batch) => batch.append(event),
            LogBatch::Remote(kafka) => {
                let offsets = kafka.produce(std::slice::from_ref(event))?;
                let offset = offsets.first().copied().ok_or_else(|| {
                    WagonError::Storage("kafka: produce returned no offset".into())
                })?;
                event.offset = offset;
                Ok(offset)
            }
        }
    }

    /// End the run. For a local WAL this is where the buffer reaches the OS;
    /// a broker has already taken each event, so there is nothing left to do.
    pub fn finish(self) -> Result<()> {
        match self {
            LogBatch::Local(batch) => batch.finish(),
            LogBatch::Remote(_) => Ok(()),
        }
    }
}
