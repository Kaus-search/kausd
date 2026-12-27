//! [`EventSource`] over a Kafka or Redpanda partition.
//!
//! This is the replicated half of the two deployment modes. Standalone mode
//! puts the ordered log on local disk, where it protects one machine's writes
//! from one machine's crash. Replicated mode puts it in a partition that every
//! replica consumes independently, which is what lets more than one of them
//! hold the same data without any of them talking to each other.
//!
//! # No consumer groups, on purpose
//!
//! Every replica reads the *whole* partition from its own position. That is
//! the opposite of what a consumer group does: a group divides a partition's
//! records among its members so each record is handled once, which is right
//! for work queues and exactly wrong here. Two replicas in a group would each
//! end up with half the corpus and neither would know.
//!
//! So this client has no group, no coordinator, no rebalance, and nothing to
//! misconfigure in that direction. Each replica's position lives in its own
//! checkpoint, next to the snapshot that position refers to, which is the only
//! place the two can be kept consistent with each other.
//!
//! That choice is also why the client is `rskafka`: it deliberately omits
//! consumer groups, has no C library behind it, and so adds nothing to the
//! build or to the runtime image.
//!
//! # The partition decides the order
//!
//! A [`WriteEvent`] carries an `offset` field, but on the way through Kafka it
//! is the broker that assigns offsets, not the producer. So an event's offset
//! is overwritten with the one the partition gave it. Anything else would let
//! two replicas disagree about ordering while both believed they were right.
//!
//! # One partition
//!
//! A topic with several partitions has no total order across them, and every
//! store here is updated in log order. So a Wagon topic is single-partition,
//! and that is checked rather than assumed -- a topic silently created with
//! the broker's default partition count is the likeliest way to get this
//! wrong, and the damage would be invisible until two replicas diverged.

use crate::source::EventSource;
use rskafka::client::partition::{Compression, OffsetAt, PartitionClient, UnknownTopicHandling};
use rskafka::client::ClientBuilder;
use rskafka::record::Record;
use wagon_core::{LogOffset, Result, WagonError, WriteEvent};
// Through rskafka's re-export rather than as a dependency of this crate.
// `chrono` is unmaintained (RUSTSEC-2026-0543) and arrives here only because
// `Record::timestamp` is a `DateTime<Utc>`; cargo-deny treats a workspace
// dependency as actionable and a transitive one as not, which is the right
// distinction. Taking it directly would have claimed a choice that was never
// made.
use rskafka::chrono;
use std::sync::Arc;

/// How long a fetch waits for records before coming back empty.
///
/// This is the writer's idle loop, so it wants to be long enough not to spin
/// and short enough that shutdown is not noticeably delayed.
const MAX_WAIT_MS: i32 = 500;

/// Upper bound on one fetch, in bytes. Large enough for a healthy batch,
/// small enough that a replica catching up from far behind does not try to
/// hold an unbounded amount of the log in memory at once.
const MAX_FETCH_BYTES: i32 = 8 * 1024 * 1024;

/// An ordered log on a Kafka or Redpanda partition.
///
/// `Debug` prints the topic and position and nothing else: the client holds a
/// connection pool and a runtime, neither of which is useful in a log line.
pub struct KafkaSource {
    name: String,
    client: Arc<PartitionClient>,
    rt: tokio::runtime::Runtime,
    /// Offset the next `next_batch` starts from.
    next: LogOffset,
    topic: String,
}

impl KafkaSource {
    /// Connect to `topic` on `brokers` and read from the start of what the
    /// broker still holds.
    ///
    /// `name` becomes the checkpoint key, so it must survive restarts
    /// unchanged: a renamed source looks like a log with no checkpoint, and
    /// the whole history gets replayed.
    pub fn connect(
        name: impl Into<String>,
        brokers: Vec<String>,
        topic: impl Into<String>,
    ) -> Result<Self> {
        let topic = topic.into();
        // One worker. This does one fetch at a time from one thread, and the
        // writer it feeds is itself single-threaded.
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .thread_name("wagon-kafka")
            .build()
            .map_err(|e| WagonError::Storage(format!("kafka: runtime: {e}")))?;

        let topic_for_connect = topic.clone();
        let client = rt.block_on(async move {
            let client = ClientBuilder::new(brokers)
                .build()
                .await
                .map_err(|e| WagonError::Storage(format!("kafka: connect: {e}")))?;

            // Checked, not assumed: a topic auto-created with the broker's
            // default partition count would have no total order, and every
            // store here is updated in log order.
            let topics = client
                .list_topics()
                .await
                .map_err(|e| WagonError::Storage(format!("kafka: list topics: {e}")))?;
            match topics.iter().find(|t| t.name == topic_for_connect) {
                None => {
                    return Err(WagonError::Storage(format!(
                        "kafka: topic {topic_for_connect:?} does not exist. Create it with \
                         exactly one partition; Wagon will not create it, because a topic \
                         created by accident gets the broker's default partition count"
                    )))
                }
                Some(t) if t.partitions.len() != 1 => {
                    return Err(WagonError::Storage(format!(
                        "kafka: topic {topic_for_connect:?} has {} partitions; Wagon needs \
                         exactly one. Records in different partitions have no order \
                         relative to each other, and every store here is updated in log \
                         order, so replicas would diverge without reporting anything",
                        t.partitions.len()
                    )))
                }
                Some(_) => {}
            }

            client
                .partition_client(topic_for_connect, 0, UnknownTopicHandling::Error)
                .await
                .map_err(|e| WagonError::Storage(format!("kafka: open partition: {e}")))
        })?;

        let client = Arc::new(client);
        // Start from the earliest record the broker still holds rather than
        // from zero. Retention may already have removed the beginning, and
        // asking for an offset that no longer exists is an error, not an
        // empty read.
        let earliest = {
            let c = Arc::clone(&client);
            rt.block_on(async move { c.get_offset(OffsetAt::Earliest).await })
                .map_err(|e| WagonError::Storage(format!("kafka: earliest offset: {e}")))?
        };

        Ok(KafkaSource {
            name: name.into(),
            client,
            rt,
            next: earliest.max(0) as LogOffset,
            topic,
        })
    }

    /// Append events to the log, returning the offsets the broker assigned.
    ///
    /// The offset carried in each event is ignored: the broker assigns it, and
    /// consumers overwrite it with what the partition actually gave. A caller
    /// that wants the real offsets should use the ones returned here.
    pub fn produce(&self, events: &[WriteEvent]) -> Result<Vec<LogOffset>> {
        if events.is_empty() {
            return Ok(Vec::new());
        }
        let mut records = Vec::with_capacity(events.len());
        for event in events {
            let value = serde_json::to_vec(event)
                .map_err(|e| WagonError::Internal(format!("kafka: encode event: {e}")))?;
            records.push(Record {
                // Keyed by index so a future multi-partition layout could
                // keep one index's writes ordered. It costs nothing now and
                // cannot be added later without rewriting the log.
                key: Some(event.index.as_bytes().to_vec()),
                value: Some(value),
                headers: Default::default(),
                // The time the event was accepted, not the time it reached
                // the broker. Those differ by a retry, and the first is the
                // one that means anything to a reader of the log.
                timestamp: chrono::DateTime::from_timestamp_millis(event.ts).unwrap_or_default(),
            });
        }

        let client = Arc::clone(&self.client);
        let offsets = self
            .rt
            .block_on(async move { client.produce(records, Compression::NoCompression).await })
            .map_err(|e| WagonError::Storage(format!("kafka: produce: {e}")))?;
        Ok(offsets.into_iter().map(|o| o as LogOffset).collect())
    }

    /// The offset one past the last record in the partition.
    pub fn end_offset(&self) -> Result<LogOffset> {
        let client = Arc::clone(&self.client);
        let at = self
            .rt
            .block_on(async move { client.get_offset(OffsetAt::Latest).await })
            .map_err(|e| WagonError::Storage(format!("kafka: latest offset: {e}")))?;
        Ok(at.max(0) as LogOffset)
    }

    pub fn topic(&self) -> &str {
        &self.topic
    }
}

impl std::fmt::Debug for KafkaSource {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("KafkaSource")
            .field("name", &self.name)
            .field("topic", &self.topic)
            .field("next", &self.next)
            .finish()
    }
}

impl EventSource for KafkaSource {
    fn name(&self) -> &str {
        &self.name
    }

    fn next_batch(&mut self, max: usize) -> Result<Vec<WriteEvent>> {
        if max == 0 {
            return Ok(Vec::new());
        }
        let client = Arc::clone(&self.client);
        let from = self.next as i64;
        let (records, _high_watermark) = self
            .rt
            .block_on(async move {
                client
                    .fetch_records(from, 1..MAX_FETCH_BYTES, MAX_WAIT_MS)
                    .await
            })
            .map_err(|e| WagonError::Storage(format!("kafka: fetch at {from}: {e}")))?;

        let mut out = Vec::with_capacity(records.len().min(max));
        for item in records.into_iter().take(max) {
            let bytes = item.record.value.ok_or_else(|| {
                // A tombstone has no meaning in this log: every write is an
                // event with a body. One here means something else is
                // producing to the topic.
                WagonError::Storage(format!(
                    "kafka: record at offset {} has no value; is something else \
                     producing to this topic?",
                    item.offset
                ))
            })?;
            let mut event: WriteEvent = serde_json::from_slice(&bytes).map_err(|e| {
                WagonError::Storage(format!(
                    "kafka: record at offset {} does not decode: {e}",
                    item.offset
                ))
            })?;
            // The partition decides the order, not the producer.
            event.offset = item.offset as LogOffset;
            self.next = (item.offset as LogOffset) + 1;
            out.push(event);
        }
        Ok(out)
    }

    fn commit_offset(&mut self, _offset: LogOffset) -> Result<()> {
        // Nothing to do, and that is the design rather than a gap.
        //
        // With a consumer group this would tell the coordinator where to
        // resume. There is no group: each replica's position lives in its own
        // checkpoint, written in the same operation as the snapshot that
        // position refers to. Committing anything to the broker here would
        // create a second, independent record of the same fact, and the two
        // would eventually disagree.
        //
        // Retention is the broker's business too. Dropping records because
        // *this* replica has applied them would be wrong while another replica
        // is still behind.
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
