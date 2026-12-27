use super::*;
use serde_json::json;

fn conditions(v: serde_json::Value) -> Conditions {
    Conditions::parse(&v).unwrap()
}

#[test]
fn no_conditions_means_roll_now() {
    let c = conditions(json!({}));
    assert!(c.is_empty());
    assert!(c.met(&Measured::default()));
    assert!(c.evaluate(&Measured::default()).is_empty());
}

#[test]
fn max_docs_fires_at_the_limit_and_not_before() {
    let c = conditions(json!({"conditions": {"max_docs": 1000}}));
    let below = Measured {
        docs: 999,
        ..Default::default()
    };
    let at = Measured {
        docs: 1000,
        ..Default::default()
    };
    assert!(!c.met(&below));
    assert!(c.met(&at));
    assert_eq!(c.evaluate(&below), vec![("[max_docs: 1000]".into(), false)]);
    assert_eq!(c.evaluate(&at), vec![("[max_docs: 1000]".into(), true)]);
}

#[test]
fn any_condition_being_met_is_enough() {
    let c = conditions(json!({"conditions": {"max_docs": 1000, "max_age": "7d"}}));
    let m = Measured {
        docs: 5,
        age_ms: Some(8 * 86_400_000),
        size_bytes: None,
    };
    assert!(c.met(&m));
    let results = c.evaluate(&m);
    assert_eq!(results.len(), 2);
    assert!(results.contains(&("[max_docs: 1000]".to_string(), false)));
    assert!(results.contains(&("[max_age: 7d]".to_string(), true)));
}

/// A number nobody has must never read as a number that is big enough.
#[test]
fn an_unmeasurable_condition_is_false_rather_than_true() {
    let c = conditions(json!({"conditions": {"max_age": "1d", "max_size": "1gb"}}));
    let unknown = Measured {
        docs: 10,
        age_ms: None,
        size_bytes: None,
    };
    assert!(!c.met(&unknown));
    for (label, met) in c.evaluate(&unknown) {
        assert!(!met, "{label} fired on a measurement that does not exist");
    }
}

#[test]
fn sizes_are_read_in_powers_of_1024() {
    assert_eq!(parse_bytes("1024").unwrap(), 1024);
    assert_eq!(parse_bytes("1b").unwrap(), 1);
    assert_eq!(parse_bytes("1kb").unwrap(), 1024);
    assert_eq!(parse_bytes("5gb").unwrap(), 5 * 1024 * 1024 * 1024);
    assert_eq!(parse_bytes("2MB").unwrap(), 2 * 1024 * 1024);
    assert!(parse_bytes("big").is_err());
}

#[test]
fn max_size_compares_against_the_bytes_on_disk() {
    let c = conditions(json!({"conditions": {"max_size": "1kb"}}));
    assert!(!c.met(&Measured {
        size_bytes: Some(1023),
        ..Default::default()
    }));
    assert!(c.met(&Measured {
        size_bytes: Some(1024),
        ..Default::default()
    }));
}

#[test]
fn a_condition_wagon_does_not_evaluate_is_refused_by_name() {
    let err = Conditions::parse(&json!({"conditions": {"max_primary_shard_size": "50gb"}}))
        .unwrap_err()
        .to_string();
    assert!(err.contains("max_primary_shard_size"), "{err}");
}

#[test]
fn the_next_name_keeps_the_width_of_the_counter() {
    assert_eq!(next_index_name("logs-000001").unwrap(), "logs-000002");
    assert_eq!(next_index_name("logs-000009").unwrap(), "logs-000010");
    assert_eq!(next_index_name("logs-999999").unwrap(), "logs-1000000");
    assert_eq!(next_index_name("a-b-000001").unwrap(), "a-b-000002");
    assert_eq!(next_index_name("logs-1").unwrap(), "logs-2");
}

#[test]
fn a_name_with_no_counter_has_no_successor() {
    for name in ["logs", "logs-2024.01.01", "logs2"] {
        let err = next_index_name(name).unwrap_err().to_string();
        assert!(
            err.contains("no next name"),
            "{name} should have no derived successor: {err}"
        );
    }
}

#[test]
fn an_index_that_is_not_on_disk_measures_as_unknown() {
    let dir = tempfile::tempdir().unwrap();
    assert_eq!(index_bytes(Some(dir.path()), "absent"), None);
    assert_eq!(index_age_ms(Some(dir.path()), "absent"), None);
    assert_eq!(index_bytes(None, "anything"), None);
}

#[test]
fn bytes_on_disk_are_summed_through_subdirectories() {
    let dir = tempfile::tempdir().unwrap();
    let shard = dir
        .path()
        .join("indices")
        .join("logs-000001")
        .join("shard-0");
    std::fs::create_dir_all(&shard).unwrap();
    std::fs::write(shard.join("a.idx"), vec![0u8; 100]).unwrap();
    std::fs::write(
        dir.path().join("indices").join("logs-000001").join("meta"),
        vec![0u8; 23],
    )
    .unwrap();
    assert_eq!(index_bytes(Some(dir.path()), "logs-000001"), Some(123));
}
