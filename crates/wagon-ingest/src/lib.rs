//! Write-ahead log and event consumption; the single writer per index.
//!
//! Every mutation in Wagon is a [`wagon_core::WriteEvent`] in an ordered log,
//! applied by one writer (SPEC non-negotiable 4). This crate owns both halves of
//! that sentence:
//!
//! * [`Wal`] — the durable, segmented, CRC-checked local log, with a configurable
//!   sync policy and a recovery path that detects and discards a torn tail.
//! * [`EventSource`] — the seam between the log and the writer. [`WalSource`]
//!   implements it over the local WAL; a Kafka/Redpanda source implements the
//!   same trait for replicated mode (see [`source::kafka`] for the shape, and
//!   the crate README for why it is not stubbed here).
//! * [`Writer`] — the single writer. Routes each op to exactly one store, keeps
//!   the index commit cadence, and is **idempotent on replay**. The how and why
//!   of that idempotence is documented on [`writer`]; it is the subtlest thing
//!   in this crate and the module docs are the reference, not this list.
//! * [`ApplyGate`] — mutual exclusion between applying an event and snapshotting,
//!   holding the authoritative log offset so a snapshot's checkpoint provably
//!   matches the files in it.
//!
//! # Putting it together
//!
//! ```no_run
//! # use std::sync::Arc;
//! # use std::sync::atomic::AtomicBool;
//! # use std::time::Duration;
//! # use wagon_ingest::*;
//! # fn wire(
//! #     index: Arc<dyn IndexSink>,
//! #     counters: Arc<dyn wagon_core::store::CounterStore>,
//! #     docs: Arc<dyn wagon_core::store::DocStore>,
//! #     resume_from: u64,
//! # ) -> wagon_core::Result<()> {
//! let wal = Arc::new(Wal::open("/var/lib/wagon/posts/wal", WalConfig::default())?);
//! let mut source = WalSource::new("wal", Arc::clone(&wal));
//! source.seek(resume_from)?;              // from the restored snapshot's checkpoint
//!
//! let writer = Writer::new(
//!     WriterConfig {
//!         index_name: "posts".into(),
//!         source_name: "wal".into(),
//!         commit_interval: Duration::from_millis(1000),
//!         resume_from,
//!     },
//!     index, counters, docs,
//! );
//!
//! let stop = AtomicBool::new(false);
//! writer.run(&mut source, &stop, &RunConfig::default())?;
//! # Ok(())
//! # }
//! ```

pub mod crc;
pub mod fsutil;
pub mod kafka;
pub mod source;
pub mod testing;
pub mod wal;
pub mod write_log;
pub mod writer;

pub use source::{EventSource, VecSource, WalSource};
pub use wal::{SyncPolicy, Wal, WalBatch, WalConfig, WalReplay, DEFAULT_SEGMENT_MAX_BYTES};
pub use writer::{
    now_ms, ApplyGate, ApplyGuard, ApplyOutcome, IndexSink, RunConfig, WagonIndexSink, Writer,
    WriterConfig, WriterStats,
};
