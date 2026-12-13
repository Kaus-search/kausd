use super::*;
use tempfile::tempdir;

fn fs_repo(name: &str, location: &Path) -> Repository {
    Repository {
        name: name.into(),
        kind: RepositoryKind::Fs {
            location: location.to_path_buf(),
        },
        retain: None,
    }
}

#[test]
fn a_repository_inside_the_data_directory_is_refused() {
    // It would be lost with whatever loses the data directory, and snapshotted
    // into itself. Registering it is the moment to say so.
    let data = tempdir().unwrap();
    let inside = data.path().join("backups");
    let err = fs_repo("b", &inside).check(data.path()).unwrap_err();
    assert!(
        err.to_string().contains("inside the data directory"),
        "{err}"
    );
}

#[test]
fn a_relative_location_is_refused() {
    let data = tempdir().unwrap();
    let err = fs_repo("b", Path::new("backups"))
        .check(data.path())
        .unwrap_err();
    assert!(err.to_string().contains("must be absolute"), "{err}");
}

#[test]
fn a_usable_location_is_accepted_and_created() {
    let data = tempdir().unwrap();
    let elsewhere = tempdir().unwrap();
    let loc = elsewhere.path().join("backups");
    fs_repo("b", &loc).check(data.path()).unwrap();
    assert!(loc.is_dir(), "check must create the directory it validated");
}

#[test]
fn names_are_restricted_so_they_are_safe_as_path_segments() {
    let data = tempdir().unwrap();
    let elsewhere = tempdir().unwrap();
    for bad in ["", "../escape", "has/slash", "has space"] {
        let r = fs_repo(bad, elsewhere.path());
        assert!(r.check(data.path()).is_err(), "{bad:?} should be refused");
    }
    assert!(fs_repo("good-name_1", elsewhere.path())
        .check(data.path())
        .is_ok());
}

#[test]
fn the_registry_round_trips_through_disk() {
    let data = tempdir().unwrap();
    let elsewhere = tempdir().unwrap();
    let mut regs = Repositories::default();
    regs.repositories
        .insert("b".into(), fs_repo("b", elsewhere.path()));
    regs.save(data.path()).unwrap();

    let read = Repositories::load(data.path()).unwrap();
    assert_eq!(read.repositories.len(), 1);
    assert_eq!(read.get("b").unwrap().name, "b");
    assert!(read.get("missing").is_err());
}

#[test]
fn an_absent_registry_loads_as_empty_not_as_an_error() {
    // A server that has never had a repository registered must still boot.
    let data = tempdir().unwrap();
    assert!(Repositories::load(data.path())
        .unwrap()
        .repositories
        .is_empty());
}

#[test]
fn each_index_gets_its_own_root_inside_the_repository() {
    let elsewhere = tempdir().unwrap();
    let r = fs_repo("b", elsewhere.path());
    assert_eq!(r.index_root("posts"), Some(elsewhere.path().join("posts")));
    assert_ne!(r.index_root("posts"), r.index_root("users"));
}

#[test]
fn the_serialised_shape_is_the_one_opensearch_operators_expect() {
    let r = fs_repo("backups", Path::new("/mnt/backups"));
    let v: serde_json::Value = serde_json::to_value(&r).unwrap();
    assert_eq!(v["type"], "fs");
    assert_eq!(v["settings"]["location"], "/mnt/backups");
}

fn s3_repo(bucket: &str, base_path: Option<&str>) -> Repository {
    Repository {
        name: "backups".into(),
        kind: RepositoryKind::S3 {
            bucket: bucket.into(),
            base_path: base_path.map(str::to_string),
        },
        retain: None,
    }
}

#[test]
fn an_s3_repository_serialises_the_way_the_api_documents_it() {
    let v: serde_json::Value = serde_json::to_value(s3_repo("my-bucket", Some("kaus"))).unwrap();
    assert_eq!(v["type"], "s3");
    assert_eq!(v["settings"]["bucket"], "my-bucket");
    assert_eq!(v["settings"]["base_path"], "kaus");

    // Absent rather than null, so a round trip through the registry file does
    // not turn "no prefix" into something that looks set.
    let v2: serde_json::Value = serde_json::to_value(s3_repo("my-bucket", None)).unwrap();
    assert!(v2["settings"].get("base_path").is_none());
}

#[test]
fn an_s3_repository_round_trips_through_json() {
    let before = s3_repo("my-bucket", Some("kaus/backups"));
    let json = serde_json::to_string(&before).unwrap();
    let after: Repository = serde_json::from_str(&json).unwrap();
    assert_eq!(before.kind, after.kind);
}

#[test]
fn an_s3_repository_has_no_local_path() {
    // Callers must go through `store_for`; anything still reaching for a path
    // should get `None` rather than something plausible and wrong.
    assert_eq!(s3_repo("b", None).index_root("posts"), None);
}

#[test]
fn a_bucket_is_a_name_not_a_url_or_a_path() {
    let data = Path::new("/var/lib/kaus");

    // Each of these would otherwise fail much later, at the first backup,
    // with an error about a URL nobody wrote.
    for bad in [
        "s3://my-bucket",
        "my-bucket/kaus",
        "https://x.s3.amazonaws.com",
    ] {
        let err = s3_repo(bad, None).check(data).unwrap_err();
        assert!(
            format!("{err}").contains("the name alone"),
            "{bad:?} gave {err}"
        );
    }

    assert!(s3_repo("", None).check(data).is_err());
    assert!(s3_repo("   ", None).check(data).is_err());
    assert!(s3_repo("my-bucket", None).check(data).is_ok());
}

#[test]
fn a_base_path_is_a_prefix_not_an_absolute_path() {
    let data = Path::new("/var/lib/kaus");
    let err = s3_repo("b", Some("/kaus")).check(data).unwrap_err();
    assert!(
        format!("{err}").contains("prefix inside the bucket"),
        "{err}"
    );

    assert!(s3_repo("b", Some("kaus/backups")).check(data).is_ok());
    assert!(s3_repo("b", Some("")).check(data).is_ok());
}

#[test]
fn an_s3_repository_is_not_refused_for_being_outside_the_data_directory() {
    // The `fs` kind rejects a location inside the data directory. A bucket has
    // no relationship to it at all, and must not inherit that check.
    assert!(s3_repo("b", Some("kaus"))
        .check(Path::new("/var/lib/kaus"))
        .is_ok());
}

#[test]
fn the_name_rules_apply_whatever_the_kind_is() {
    let data = Path::new("/var/lib/kaus");
    let mut r = s3_repo("b", None);
    r.name = "not a name".into();
    assert!(r.check(data).is_err());
}

#[test]
fn a_filesystem_repository_reports_the_indices_it_holds() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("repo");
    for index in ["posts", "users"] {
        std::fs::create_dir_all(root.join(index).join("snap-1")).unwrap();
    }
    // Staging is not an index, and neither is a stray file.
    std::fs::create_dir_all(root.join(".staging-x")).unwrap();
    std::fs::write(root.join("README"), b"hi").unwrap();

    let r = fs_repo("backups", &root);
    let scratch = dir.path().join("scratch");
    assert_eq!(r.indices(&scratch).unwrap(), vec!["posts", "users"]);
}

#[test]
fn a_repository_with_nothing_in_it_lists_no_indices() {
    let dir = tempfile::tempdir().unwrap();
    let r = fs_repo("backups", &dir.path().join("never-created"));
    assert_eq!(
        r.indices(&dir.path().join("scratch")).unwrap(),
        Vec::<String>::new()
    );
}

#[test]
fn a_filesystem_store_reads_and_writes_through_the_repository() {
    // The refactor's real claim: routes no longer touch the filesystem, they
    // go through whatever store the repository hands back. This proves the
    // `fs` side of that still behaves.
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("repo");
    let scratch = dir.path().join("scratch");
    let r = fs_repo("backups", &root);

    let store = r.store_for("posts", &scratch).unwrap();
    assert!(store.list().unwrap().is_empty());

    let staging = store.staging_dir("snap-1").unwrap();
    std::fs::write(staging.join("CHECKPOINT.json"), b"{}").unwrap();
    store.publish("snap-1", &staging).unwrap();

    assert_eq!(store.list().unwrap(), vec!["snap-1"]);
    assert_eq!(r.indices(&scratch).unwrap(), vec!["posts"]);

    store.delete("snap-1").unwrap();
    assert!(store.list().unwrap().is_empty());
}
