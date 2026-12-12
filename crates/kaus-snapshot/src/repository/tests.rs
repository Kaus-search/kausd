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
    assert_eq!(r.index_root("posts"), elsewhere.path().join("posts"));
    assert_ne!(r.index_root("posts"), r.index_root("users"));
}

#[test]
fn the_serialised_shape_is_the_one_opensearch_operators_expect() {
    let r = fs_repo("backups", Path::new("/mnt/backups"));
    let v: serde_json::Value = serde_json::to_value(&r).unwrap();
    assert_eq!(v["type"], "fs");
    assert_eq!(v["settings"]["location"], "/mnt/backups");
}
