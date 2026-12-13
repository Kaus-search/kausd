use super::*;
use serde_json::json;

#[test]
fn an_unknown_name_resolves_to_itself() {
    let a = Aliases::load(None);
    assert_eq!(a.resolve("things"), vec!["things".to_string()]);
    assert!(!a.is_alias("things"));
}

#[test]
fn an_alias_resolves_to_its_target() {
    let a = Aliases::load(None);
    a.apply(&[AliasAction::add("things_1", "things")]).unwrap();
    assert_eq!(a.resolve("things"), vec!["things_1".to_string()]);
    assert_eq!(a.resolve_one("things").unwrap(), "things_1");
    assert!(a.is_alias("things"));
}

/// The reindex swap, which is the reason aliases exist here at all.
#[test]
fn a_swap_is_atomic() {
    let a = Aliases::load(None);
    a.apply(&[AliasAction::add("things_1", "things")]).unwrap();
    a.apply(&[
        AliasAction::Remove {
            index: "things_1".into(),
            alias: "things".into(),
        },
        AliasAction::add("things_2", "things"),
    ])
    .unwrap();
    assert_eq!(a.resolve("things"), vec!["things_2".to_string()]);
}

#[test]
fn an_alias_over_two_indices_cannot_be_written_through() {
    let a = Aliases::load(None);
    a.apply(&[AliasAction::add("a", "both"), AliasAction::add("b", "both")])
        .unwrap();
    assert_eq!(a.resolve("both").len(), 2);
    let err = a.resolve_one("both").unwrap_err().to_string();
    assert!(err.contains("2 indices"), "{err}");
}

#[test]
fn an_alias_may_not_shadow_its_own_index() {
    let a = Aliases::load(None);
    let err = a
        .apply(&[AliasAction::add("things", "things")])
        .unwrap_err()
        .to_string();
    assert!(err.contains("same name"), "{err}");
}

#[test]
fn removing_the_last_target_removes_the_alias() {
    let a = Aliases::load(None);
    a.apply(&[AliasAction::add("x", "al")]).unwrap();
    a.apply(&[AliasAction::Remove {
        index: "x".into(),
        alias: "al".into(),
    }])
    .unwrap();
    assert!(!a.is_alias("al"));
    assert!(a.all().is_empty());
}

#[test]
fn dropping_an_index_forgets_its_aliases() {
    let a = Aliases::load(None);
    a.apply(&[AliasAction::add("x", "one"), AliasAction::add("x", "two")])
        .unwrap();
    assert_eq!(a.for_index("x").len(), 2);
    a.drop_index("x").unwrap();
    assert!(a.all().is_empty());
}

#[test]
fn aliases_survive_a_restart() {
    let dir = tempfile::tempdir().unwrap();
    {
        let a = Aliases::load(Some(dir.path()));
        a.apply(&[AliasAction::add("x_1", "x")]).unwrap();
    }
    let reopened = Aliases::load(Some(dir.path()));
    assert_eq!(reopened.resolve("x"), vec!["x_1".to_string()]);
}

#[test]
fn actions_parse_in_both_spellings() {
    let one = parse_actions(&json!({"actions": [
        {"add": {"index": "a", "alias": "al"}}
    ]}))
    .unwrap();
    assert_eq!(one, vec![AliasAction::add("a", "al")]);

    let many = parse_actions(&json!({"actions": [
        {"remove": {"indices": ["a", "b"], "aliases": ["al"]}}
    ]}))
    .unwrap();
    assert_eq!(many.len(), 2);
}

#[test]
fn remove_index_is_recognised() {
    let actions = parse_actions(&json!({"actions": [{"remove_index": {"index": "a"}}]})).unwrap();
    assert_eq!(
        actions,
        vec![AliasAction::RemoveIndex { index: "a".into() }]
    );
}

#[test]
fn an_unknown_action_is_refused_by_name() {
    let err = parse_actions(&json!({"actions": [{"rotate": {"index": "a"}}]}))
        .unwrap_err()
        .to_string();
    assert!(err.contains("rotate"), "{err}");
}

// ------------------------------------------------------------ write index ---

#[test]
fn a_marked_write_index_is_where_a_write_to_the_alias_goes() {
    let a = Aliases::load(None);
    a.apply(&[
        AliasAction::add("logs-000001", "logs"),
        AliasAction::add_write("logs-000002", "logs"),
    ])
    .unwrap();
    // Reads still see both; only the write has one answer.
    assert_eq!(a.resolve("logs").len(), 2);
    assert_eq!(a.resolve_one("logs").unwrap(), "logs-000002");
    assert_eq!(a.write_index("logs").as_deref(), Some("logs-000002"));
}

#[test]
fn marking_a_write_index_unmarks_the_one_that_held_it() {
    let a = Aliases::load(None);
    a.apply(&[AliasAction::add_write("logs-000001", "logs")])
        .unwrap();
    a.apply(&[AliasAction::add_write("logs-000002", "logs")])
        .unwrap();
    assert_eq!(a.write_index("logs").as_deref(), Some("logs-000002"));
    assert_eq!(a.resolve("logs").len(), 2);
}

#[test]
fn an_ordinary_add_does_not_move_the_writes() {
    let a = Aliases::load(None);
    a.apply(&[AliasAction::add_write("logs-000001", "logs")])
        .unwrap();
    a.apply(&[AliasAction::add("logs-000002", "logs")]).unwrap();
    assert_eq!(a.resolve_one("logs").unwrap(), "logs-000001");
}

#[test]
fn removing_the_write_index_leaves_no_mark_behind() {
    let a = Aliases::load(None);
    a.apply(&[
        AliasAction::add("logs-000001", "logs"),
        AliasAction::add_write("logs-000002", "logs"),
    ])
    .unwrap();
    a.apply(&[AliasAction::Remove {
        index: "logs-000002".into(),
        alias: "logs".into(),
    }])
    .unwrap();
    assert_eq!(a.write_index("logs"), None);
    // One index left, so the alias is writable again without a mark.
    assert_eq!(a.resolve_one("logs").unwrap(), "logs-000001");
}

#[test]
fn dropping_the_write_index_forgets_the_mark() {
    let a = Aliases::load(None);
    a.apply(&[
        AliasAction::add("logs-000001", "logs"),
        AliasAction::add_write("logs-000002", "logs"),
    ])
    .unwrap();
    a.drop_index("logs-000002").unwrap();
    assert_eq!(a.write_index("logs"), None);
    assert_eq!(a.resolve("logs"), vec!["logs-000001".to_string()]);
}

#[test]
fn a_write_index_can_be_given_up_without_leaving_the_alias() {
    let a = Aliases::load(None);
    a.apply(&[
        AliasAction::add("logs-000001", "logs"),
        AliasAction::add_write("logs-000002", "logs"),
    ])
    .unwrap();
    a.apply(&[AliasAction::Add {
        index: "logs-000002".into(),
        alias: "logs".into(),
        is_write_index: Some(false),
    }])
    .unwrap();
    assert_eq!(a.write_index("logs"), None);
    assert_eq!(a.resolve("logs").len(), 2);
}

#[test]
fn the_write_index_survives_a_restart() {
    let dir = tempfile::tempdir().unwrap();
    {
        let a = Aliases::load(Some(dir.path()));
        a.apply(&[
            AliasAction::add("logs-000001", "logs"),
            AliasAction::add_write("logs-000002", "logs"),
        ])
        .unwrap();
    }
    let reopened = Aliases::load(Some(dir.path()));
    assert_eq!(reopened.resolve_one("logs").unwrap(), "logs-000002");
}

/// A file written before rollover existed has no `write_indices` key, and
/// must keep meaning exactly what it meant.
#[test]
fn an_alias_file_without_write_indices_still_loads() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("aliases.json"),
        r#"{"aliases":{"logs":["logs-000001"]}}"#,
    )
    .unwrap();
    let a = Aliases::load(Some(dir.path()));
    assert_eq!(a.resolve("logs"), vec!["logs-000001".to_string()]);
    assert_eq!(a.resolve_one("logs").unwrap(), "logs-000001");
    assert_eq!(a.write_index("logs"), None);
}

#[test]
fn is_write_index_is_read_off_an_aliases_action() {
    let actions = parse_actions(&json!({"actions": [
        {"add": {"index": "logs-000002", "alias": "logs", "is_write_index": true}}
    ]}))
    .unwrap();
    assert_eq!(actions, vec![AliasAction::add_write("logs-000002", "logs")]);

    let err = parse_actions(&json!({"actions": [
        {"add": {"indices": ["a", "b"], "alias": "logs", "is_write_index": true}}
    ]}))
    .unwrap_err()
    .to_string();
    assert!(err.contains("one index"), "{err}");
}
