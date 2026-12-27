//! `KafkaSource` against a real broker.
//!
//! Skipped unless `WAGON_KAFKA_BROKERS` is set, so a normal `cargo test` stays
//! offline. CI sets it, pointing at a Redpanda it starts.
//!
//! There is no in-process Kafka worth testing against. The things most likely
//! to be wrong here -- who assigns offsets, what a fetch past the end does,
//! whether a multi-partition topic is caught -- are all broker behaviour, and
//! a fake would be a second implementation of the guesses being checked.
//!
//! Run it locally with:
//!
//! ```text
//! docker run -d -p 9092:9092 redpandadata/redpanda:latest \
//!   redpanda start --overprovisioned --smp 1 --memory 1G \
//!   --kafka-addr PLAINTEXT://0.0.0.0:9092 \
//!   --advertise-kafka-addr PLAINTEXT://127.0.0.1:9092
//! export WAGON_KAFKA_BROKERS=127.0.0.1:9092
//! cargo test -p wagon-ingest --test kafka_source
//! ```

use wagon_core::doc::Document;
use wagon_core::event::{WriteEvent, WriteOp};
use wagon_ingest::kafka::KafkaSource;
use wagon_ingest::source::EventSource;

fn brokers() -> Option<Vec<String>> {
    let raw = std::env::var("WAGON_KAFKA_BROKERS").ok()?;
    if raw.is_empty() {
        return None;
    }
    Some(raw.split(',').map(|s| s.trim().to_string()).collect())
}

/// A topic per test, so one test's records can never be another's.
fn topic(tag: &str) -> String {
    let n = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    format!("wagon-{tag}-{n}")
}

/// Create a topic with `partitions` partitions, through the same client the
/// source uses, so the test needs no broker CLI on the machine running it.
fn create_topic(brokers: Vec<String>, name: &str, partitions: i32) {
    let rt = tokio::runtime::Runtime::new().unwrap();
    rt.block_on(async {
        let client = rskafka::client::ClientBuilder::new(brokers)
            .build()
            .await
            .unwrap();
        client
            .controller_client()
            .unwrap()
            .create_topic(name, partitions, 1, 5_000)
            .await
            .unwrap();
    });
}

fn event(index: &str, id: &str) -> WriteEvent {
    WriteEvent {
        // Deliberately a lie. The broker assigns the real one, and a consumer
        // must overwrite this -- which is what one of the tests below checks.
        offset: 999_999,
        index: index.to_string(),
        ts: 1_700_000_000_000,
        op: WriteOp::Index {
            doc: Document::new(id).with("body", wagon_core::Value::Str("x".into())),
            if_version: None,
        },
        epoch: Default::default(),
    }
}

#[test]
fn events_come_back_in_order_with_the_offsets_the_broker_gave_them() {
    let Some(brokers) = brokers() else {
        eprintln!("WAGON_KAFKA_BROKERS not set; skipping");
        return;
    };
    let topic = topic("roundtrip");
    create_topic(brokers.clone(), &topic, 1);

    let mut source = KafkaSource::connect("kafka", brokers, &topic).unwrap();
    assert_eq!(source.position(), 0);
    assert!(
        source.next_batch(10).unwrap().is_empty(),
        "an empty topic is caught up, not finished"
    );

    let written = source
        .produce(&[event("posts", "a"), event("posts", "b")])
        .unwrap();
    assert_eq!(written, vec![0, 1], "the broker assigns offsets from zero");

    let got = source.next_batch(10).unwrap();
    assert_eq!(got.len(), 2);
    // The producer's offset field said 999999. The partition's answer wins,
    // because otherwise two replicas could disagree about order while both
    // believed they were right.
    assert_eq!(got[0].offset, 0);
    assert_eq!(got[1].offset, 1);
    assert_eq!(source.position(), 2);

    assert!(source.next_batch(10).unwrap().is_empty());
}

#[test]
fn a_batch_is_capped_and_the_rest_comes_next_time() {
    let Some(brokers) = brokers() else {
        eprintln!("WAGON_KAFKA_BROKERS not set; skipping");
        return;
    };
    let topic = topic("cap");
    create_topic(brokers.clone(), &topic, 1);
    let mut source = KafkaSource::connect("kafka", brokers, &topic).unwrap();

    let events: Vec<_> = (0..5).map(|i| event("posts", &i.to_string())).collect();
    source.produce(&events).unwrap();

    let first = source.next_batch(2).unwrap();
    assert_eq!(first.len(), 2);
    assert_eq!(
        source.position(),
        2,
        "position follows what was handed back"
    );

    let rest = source.next_batch(10).unwrap();
    assert_eq!(rest.len(), 3);
    assert_eq!(rest[0].offset, 2, "no gap between consecutive batches");
}

#[test]
fn seeking_replays_from_where_it_was_told() {
    let Some(brokers) = brokers() else {
        eprintln!("WAGON_KAFKA_BROKERS not set; skipping");
        return;
    };
    let topic = topic("seek");
    create_topic(brokers.clone(), &topic, 1);
    let mut source = KafkaSource::connect("kafka", brokers, &topic).unwrap();

    source
        .produce(&[event("p", "a"), event("p", "b"), event("p", "c")])
        .unwrap();
    source.next_batch(10).unwrap();

    // This is what a replica does after restoring a snapshot: seek to the
    // checkpoint's offset and replay forward.
    source.seek(1).unwrap();
    let again = source.next_batch(10).unwrap();
    assert_eq!(again.len(), 2);
    assert_eq!(again[0].offset, 1);
}

#[test]
fn committing_an_offset_changes_nothing_and_is_not_an_error() {
    let Some(brokers) = brokers() else {
        eprintln!("WAGON_KAFKA_BROKERS not set; skipping");
        return;
    };
    let topic = topic("commit");
    create_topic(brokers.clone(), &topic, 1);
    let mut source = KafkaSource::connect("kafka", brokers.clone(), &topic).unwrap();
    source.produce(&[event("p", "a")]).unwrap();
    source.next_batch(10).unwrap();
    source.commit_offset(0).unwrap();

    // The position lives in the checkpoint, not in the broker. A fresh source
    // on the same topic must therefore start at the beginning, not resume --
    // if it resumed, there would be two records of the same fact.
    let fresh = KafkaSource::connect("kafka", brokers, &topic).unwrap();
    assert_eq!(fresh.position(), 0);
}

#[test]
fn a_topic_with_more_than_one_partition_is_refused() {
    let Some(brokers) = brokers() else {
        eprintln!("WAGON_KAFKA_BROKERS not set; skipping");
        return;
    };
    let topic = topic("split");
    create_topic(brokers.clone(), &topic, 3);

    // The likeliest way to get this wrong is a topic auto-created with the
    // broker's default partition count. Two replicas would then apply records
    // in different orders and diverge, reporting nothing.
    let err = KafkaSource::connect("kafka", brokers, &topic).unwrap_err();
    let msg = format!("{err}");
    assert!(msg.contains("3 partitions"), "{msg}");
    assert!(msg.contains("exactly one"), "{msg}");
}

#[test]
fn a_topic_that_does_not_exist_is_refused_rather_than_created() {
    let Some(brokers) = brokers() else {
        eprintln!("WAGON_KAFKA_BROKERS not set; skipping");
        return;
    };
    // Creating it here would get the broker's default partition count, which
    // is the failure the previous test describes. Better to say so.
    let err = KafkaSource::connect("kafka", brokers, topic("absent")).unwrap_err();
    assert!(format!("{err}").contains("does not exist"), "{err}");
}
