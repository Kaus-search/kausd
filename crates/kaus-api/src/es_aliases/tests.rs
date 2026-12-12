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
    a.apply(&[AliasAction::Add {
        index: "things_1".into(),
        alias: "things".into(),
    }])
    .unwrap();
    assert_eq!(a.resolve("things"), vec!["things_1".to_string()]);
    assert_eq!(a.resolve_one("things").unwrap(), "things_1");
    assert!(a.is_alias("things"));
}

/// The reindex swap, which is the reason aliases exist here at all.
#[test]
fn a_swap_is_atomic() {
    let a = Aliases::load(None);
    a.apply(&[AliasAction::Add {
        index: "things_1".into(),
        alias: "things".into(),
    }])
    .unwrap();
    a.apply(&[
        AliasAction::Remove {
            index: "things_1".into(),
            alias: "things".into(),
        },
        AliasAction::Add {
            index: "things_2".into(),
            alias: "things".into(),
        },
    ])
    .unwrap();
    assert_eq!(a.resolve("things"), vec!["things_2".to_string()]);
}

#[test]
fn an_alias_over_two_indices_cannot_be_written_through() {
    let a = Aliases::load(None);
    a.apply(&[
        AliasAction::Add {
            index: "a".into(),
            alias: "both".into(),
        },
        AliasAction::Add {
            index: "b".into(),
            alias: "both".into(),
        },
    ])
    .unwrap();
    assert_eq!(a.resolve("both").len(), 2);
    let err = a.resolve_one("both").unwrap_err().to_string();
    assert!(err.contains("2 indices"), "{err}");
}

#[test]
fn an_alias_may_not_shadow_its_own_index() {
    let a = Aliases::load(None);
    let err = a
        .apply(&[AliasAction::Add {
            index: "things".into(),
            alias: "things".into(),
        }])
        .unwrap_err()
        .to_string();
    assert!(err.contains("same name"), "{err}");
}

#[test]
fn removing_the_last_target_removes_the_alias() {
    let a = Aliases::load(None);
    a.apply(&[AliasAction::Add {
        index: "x".into(),
        alias: "al".into(),
    }])
    .unwrap();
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
    a.apply(&[
        AliasAction::Add {
            index: "x".into(),
            alias: "one".into(),
        },
        AliasAction::Add {
            index: "x".into(),
            alias: "two".into(),
        },
    ])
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
        a.apply(&[AliasAction::Add {
            index: "x_1".into(),
            alias: "x".into(),
        }])
        .unwrap();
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
    assert_eq!(
        one,
        vec![AliasAction::Add {
            index: "a".into(),
            alias: "al".into()
        }]
    );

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
