use super::*;

fn template(patterns: &[&str], priority: i64) -> Value {
    json!({"index_patterns": patterns, "priority": priority})
}

#[test]
fn a_literal_pattern_matches_only_itself() {
    assert!(glob_matches("logs", "logs"));
    assert!(!glob_matches("logs", "logs-1"));
    assert!(!glob_matches("logs", "log"));
}

#[test]
fn a_star_matches_any_run_of_characters() {
    assert!(glob_matches("logs-*", "logs-2024"));
    assert!(glob_matches("logs-*", "logs-"));
    assert!(!glob_matches("logs-*", "logs"));
    assert!(!glob_matches("logs-*", "applogs-2024"));
    assert!(glob_matches("*", "anything"));
    assert!(glob_matches("*-2024", "logs-2024"));
    assert!(!glob_matches("*-2024", "logs-2025"));
    assert!(glob_matches("logs-*-eu", "logs-2024-eu"));
    assert!(!glob_matches("logs-*-eu", "logs-2024-us"));
}

/// The leading and trailing literals must not be allowed to claim the same
/// characters, or `a*a` would match `a`.
#[test]
fn the_two_ends_of_a_pattern_do_not_overlap() {
    assert!(!glob_matches("a*a", "a"));
    assert!(glob_matches("a*a", "aa"));
    assert!(glob_matches("a*a", "aba"));
}

#[test]
fn a_question_mark_is_not_a_wildcard() {
    // Elasticsearch's index patterns have no `?`, so neither has this. A
    // pattern that quietly matched more than it said would create indices
    // nobody asked for.
    assert!(!glob_matches("logs-?", "logs-1"));
    assert!(glob_matches("logs-?", "logs-?"));
}

#[test]
fn the_highest_priority_template_wins() {
    let t = Templates::load(None);
    t.put("broad", template(&["logs-*"], 10)).unwrap();
    t.put("narrow", template(&["logs-2024-*"], 200)).unwrap();

    assert_eq!(t.matching("logs-2024-01").unwrap().0, "narrow");
    assert_eq!(t.matching("logs-2023-01").unwrap().0, "broad");
    assert!(t.matching("metrics-2024").is_none());
}

#[test]
fn a_template_with_no_priority_is_priority_zero() {
    let t = Templates::load(None);
    t.put("unset", json!({"index_patterns": ["logs-*"]}))
        .unwrap();
    t.put("set", template(&["logs-*"], 1)).unwrap();
    assert_eq!(t.matching("logs-1").unwrap().0, "set");
}

#[test]
fn a_tie_on_priority_goes_to_the_first_name_in_order() {
    let t = Templates::load(None);
    t.put("zeta", template(&["logs-*"], 5)).unwrap();
    t.put("alpha", template(&["logs-*"], 5)).unwrap();
    // Documented, not accidental: with no priority to separate them the
    // answer still has to be the same on every node and after every restart.
    assert_eq!(t.matching("logs-1").unwrap().0, "alpha");
    t.delete("alpha").unwrap();
    assert_eq!(t.matching("logs-1").unwrap().0, "zeta");
}

#[test]
fn templates_survive_a_restart() {
    let dir = tempfile::tempdir().unwrap();
    {
        let t = Templates::load(Some(dir.path()));
        t.put("logs", template(&["logs-*"], 100)).unwrap();
    }
    let reopened = Templates::load(Some(dir.path()));
    assert_eq!(reopened.matching("logs-1").unwrap().0, "logs");
    assert_eq!(reopened.all().len(), 1);
}

#[test]
fn deleting_a_template_stops_it_matching() {
    let t = Templates::load(None);
    t.put("logs", template(&["logs-*"], 1)).unwrap();
    assert!(t.delete("logs").unwrap());
    assert!(!t.delete("logs").unwrap());
    assert!(t.matching("logs-1").is_none());
}

#[test]
fn a_template_without_patterns_is_refused() {
    let t = Templates::load(None);
    let err = t
        .put("logs", json!({"priority": 1}))
        .unwrap_err()
        .to_string();
    assert!(err.contains("index_patterns"), "{err}");

    let err = t
        .put("logs", json!({"index_patterns": []}))
        .unwrap_err()
        .to_string();
    assert!(err.contains("govern nothing"), "{err}");
}

#[test]
fn a_negative_priority_is_refused() {
    let t = Templates::load(None);
    let err = t
        .put(
            "logs",
            json!({"index_patterns": ["logs-*"], "priority": -1}),
        )
        .unwrap_err()
        .to_string();
    assert!(err.contains("priority"), "{err}");
}

#[test]
fn a_template_supplies_shards_mappings_and_the_routing_field() {
    let body = json!({
        "index_patterns": ["logs-*"],
        "priority": 100,
        "template": {
            "settings": {"index": {"number_of_shards": 4}},
            "mappings": {"properties": {
                "msg": {"type": "text"},
                "tenant": {"type": "keyword"}
            }},
            "wagon": {"routing_field": "tenant"}
        }
    });
    let applied = apply("logs-2024", &body).unwrap();
    assert_eq!(applied.schema.name, "logs-2024");
    assert_eq!(applied.schema.shards, 4);
    assert_eq!(applied.schema.routing_field.as_deref(), Some("tenant"));
    assert!(applied.schema.fields.iter().any(|f| f.name == "msg"));
    // The id field is added whether the mapping names it or not, because
    // Wagon has nowhere else to keep a document id.
    assert!(applied.schema.fields.iter().any(|f| f.name == "id"));
}

#[test]
fn a_routing_field_the_mappings_do_not_declare_is_refused() {
    let body = json!({
        "index_patterns": ["logs-*"],
        "template": {
            "mappings": {"properties": {"msg": {"type": "text"}}},
            "wagon": {"routing_field": "tenant"}
        }
    });
    let err = apply("logs-1", &body).unwrap_err().to_string();
    assert!(err.contains("tenant"), "{err}");
}

#[test]
fn a_template_with_only_settings_still_makes_an_index() {
    // The common shape: nobody declares the fields of a log index, they just
    // want four shards and dynamic mapping to do the rest.
    let body = json!({
        "index_patterns": ["logs-*"],
        "template": {"settings": {"index": {"number_of_shards": 2}}}
    });
    let applied = apply("logs-1", &body).unwrap();
    assert_eq!(applied.schema.shards, 2);
    assert_eq!(
        applied.schema.fields.len(),
        1,
        "the id field and nothing else"
    );
}

#[test]
fn template_aliases_come_through_with_their_write_mark() {
    let body = json!({
        "index_patterns": ["logs-*"],
        "template": {"aliases": {"logs": {"is_write_index": true}, "all": {}}}
    });
    let mut aliases = apply("logs-000001", &body).unwrap().aliases;
    aliases.sort();
    assert_eq!(
        aliases,
        vec![("all".to_string(), false), ("logs".to_string(), true)]
    );
}

#[test]
fn a_template_can_place_shards_on_named_nodes() {
    let body = json!({
        "index_patterns": ["logs-*"],
        "template": {
            "settings": {"index": {"number_of_shards": 4}},
            "wagon": {"shard_nodes": ["a", "a", "b", "b"]}
        }
    });
    let applied = apply("logs-000001", &body).unwrap();
    // Without this an index born from a template on a cluster would land on
    // whichever node took the write, and the series would quietly stop being
    // distributed at the first rollover.
    assert_eq!(
        applied.schema.nodes(),
        vec!["a", "b"],
        "the template's placement did not reach the schema"
    );
}

#[test]
fn a_placement_that_is_not_one_is_refused() {
    let body = json!({
        "index_patterns": ["logs-*"],
        "template": {"wagon": {"shard_nodes": 4}}
    });
    let err = apply("logs-1", &body).unwrap_err().to_string();
    assert!(err.contains("shard_nodes"), "{err}");
}

/// `index_templates.json` outlives an upgrade, and one written up to 1.7 has
/// Wagon's own settings under the project's former name.
#[test]
fn a_template_stored_under_the_former_name_still_places_its_indices() {
    let dir = tempfile::tempdir().expect("tempdir");
    std::fs::write(
        dir.path().join("index_templates.json"),
        json!({
            "templates": {"logs": {
                "index_patterns": ["logs-*"],
                "composed_of": ["routing"],
                "template": {"wagon": {"id_field": "key"}}
            }},
            "components": {"routing": {"template": {
                "mappings": {"properties": {"tenant": {"type": "keyword"}}},
                "kaus": {"routing_field": "tenant"}
            }}}
        })
        .to_string(),
    )
    .expect("write");

    let templates = Templates::load(Some(dir.path()));
    let (_, body) = templates.matching("logs-1").expect("matches");
    let schema = apply("logs-1", &body).expect("applies").schema;
    assert_eq!(schema.routing_field.as_deref(), Some("tenant"));
    assert_eq!(schema.id_field, "key");
}
