//! A round trip against a real S3 server.
//!
//! `memory://` and `file://` exercise the backend's logic, but not the thing
//! most likely to be wrong about an S3 backend: whether it authenticates at
//! all. `object_store::parse_url` builds its S3 client with
//! `AmazonS3Builder::new()`, which reads nothing from the environment -- so a
//! backend that looked correct under both in-process stores ignored every AWS
//! variable and could not have talked to a bucket. Nothing but a real server
//! finds that, because it is the one difference the fakes do not have.
//!
//! Skipped unless `KAUS_S3_TEST_URL` is set, so the normal `cargo test` stays
//! offline. CI sets it, pointing at a MinIO service container.
//!
//! Run it locally against MinIO with:
//!
//! ```text
//! docker run -d -p 9000:9000 -e MINIO_ROOT_USER=minioadmin \
//!   -e MINIO_ROOT_PASSWORD=minioadmin minio/minio server /data
//! export AWS_ACCESS_KEY_ID=minioadmin AWS_SECRET_ACCESS_KEY=minioadmin
//! export AWS_ENDPOINT=http://127.0.0.1:9000 AWS_ALLOW_HTTP=true
//! export AWS_REGION=us-east-1 KAUS_S3_TEST_URL=s3://kaus-test
//! cargo test -p kaus-snapshot --test s3_round_trip
//! ```

use kaus_snapshot::remote::RemoteSnapshotStore;
use kaus_snapshot::store::{SnapshotStore, CHECKPOINT_FILE};

/// The bucket to use, or `None` when this test is not configured.
fn target() -> Option<String> {
    std::env::var("KAUS_S3_TEST_URL")
        .ok()
        .filter(|u| !u.is_empty())
}

/// A fresh prefix per run, so repeated runs against one bucket cannot see
/// each other's snapshots and call it a bug.
fn unique(base: &str) -> String {
    let n = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    format!("{}/run-{n}", base.trim_end_matches('/'))
}

#[test]
fn a_snapshot_survives_a_round_trip_through_a_real_bucket() {
    let Some(base) = target() else {
        eprintln!("KAUS_S3_TEST_URL not set; skipping");
        return;
    };
    let scratch = tempfile::tempdir().unwrap();
    let url = unique(&base);
    let store = RemoteSnapshotStore::open(&url, scratch.path()).unwrap();

    // The check that would have failed before credentials were read from the
    // environment -- and the reason this test exists.
    store.check().expect("the bucket must be reachable");

    assert!(store.list().unwrap().is_empty());

    let staging = store.staging_dir("snap-1").unwrap();
    std::fs::create_dir_all(staging.join("index")).unwrap();
    std::fs::write(staging.join("index").join("seg.bin"), b"segment bytes").unwrap();
    std::fs::write(staging.join(CHECKPOINT_FILE), br#"{"offset":7}"#).unwrap();
    store.publish("snap-1", &staging).unwrap();

    assert_eq!(store.list().unwrap(), vec!["snap-1"]);
    // A remote store has no local copy; restore must fetch.
    assert_eq!(store.local_path("snap-1"), None);

    let into = tempfile::tempdir().unwrap();
    store.fetch("snap-1", into.path()).unwrap();
    assert_eq!(
        std::fs::read(into.path().join("index").join("seg.bin")).unwrap(),
        b"segment bytes",
        "nested files must come back with their layout intact"
    );
    assert_eq!(
        std::fs::read(into.path().join(CHECKPOINT_FILE)).unwrap(),
        br#"{"offset":7}"#
    );

    store.delete("snap-1").unwrap();
    assert!(store.list().unwrap().is_empty());
}

#[test]
fn an_upload_that_never_reached_its_checkpoint_is_not_a_backup() {
    let Some(base) = target() else {
        eprintln!("KAUS_S3_TEST_URL not set; skipping");
        return;
    };
    let scratch = tempfile::tempdir().unwrap();
    let url = unique(&base);
    let store = RemoteSnapshotStore::open(&url, scratch.path()).unwrap();

    // Publishing refuses a staging directory with no checkpoint, so an
    // incomplete snapshot cannot be published by accident in the first place.
    let staging = store.staging_dir("snap-2").unwrap();
    std::fs::write(staging.join("data.bin"), b"half a snapshot").unwrap();
    assert!(
        store.publish("snap-2", &staging).is_err(),
        "a snapshot with no checkpoint must not publish"
    );
    assert!(
        store.list().unwrap().is_empty(),
        "and must not be listed afterwards"
    );
}

#[test]
fn two_snapshots_come_back_oldest_first() {
    let Some(base) = target() else {
        eprintln!("KAUS_S3_TEST_URL not set; skipping");
        return;
    };
    let scratch = tempfile::tempdir().unwrap();
    let url = unique(&base);
    let store = RemoteSnapshotStore::open(&url, scratch.path()).unwrap();

    for id in ["snap-a", "snap-b"] {
        let staging = store.staging_dir(id).unwrap();
        std::fs::write(staging.join(CHECKPOINT_FILE), b"{}").unwrap();
        store.publish(id, &staging).unwrap();
    }
    // Boot restores from the last entry, so the order is not cosmetic.
    assert_eq!(store.list().unwrap(), vec!["snap-a", "snap-b"]);
}
