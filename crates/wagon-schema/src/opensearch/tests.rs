use super::*;
use serde_json::json;

fn translate_props(props: Value) -> Translation {
    translate("t", "id", &json!({ "mappings": { "properties": props } })).unwrap()
}

fn field<'a>(t: &'a Translation, name: &str) -> &'a FieldDef {
    t.schema
        .fields
        .iter()
        .find(|f| f.name == name)
        .unwrap_or_else(|| panic!("no field {name}"))
}

#[test]
fn translates_the_ordinary_types() {
    let t = translate_props(json!({
        "sku":     { "type": "keyword" },
        "title":   { "type": "text" },
        "count":   { "type": "long" },
        "price":   { "type": "double" },
        "active":  { "type": "boolean" },
        "created": { "type": "date" },
    }));
    assert!(t.unsupported.is_empty(), "{:?}", t.unsupported);
    // The only thing not exact is the date, which always needs converting.
    assert_eq!(
        t.approximations
            .iter()
            .map(|a| a.field.as_str())
            .collect::<Vec<_>>(),
        ["created"]
    );
    assert_eq!(
        field(&t, "sku").ftype,
        FieldType::Keyword { lowercase: false }
    );
    assert_eq!(field(&t, "count").ftype, FieldType::I64);
    assert_eq!(field(&t, "price").ftype, FieldType::F64);
    assert_eq!(field(&t, "active").ftype, FieldType::Bool);
    assert_eq!(field(&t, "created").ftype, FieldType::Date);
    assert!(matches!(field(&t, "title").ftype, FieldType::Text { .. }));
}

#[test]
fn an_id_field_is_added_because_opensearch_keeps_it_out_of_the_mapping() {
    let t = translate_props(json!({ "title": { "type": "text" } }));
    assert_eq!(t.schema.id_field, "id");
    assert_eq!(
        field(&t, "id").ftype,
        FieldType::Keyword { lowercase: false }
    );
    assert!(field(&t, "id").fast);
}

#[test]
fn objects_are_flattened_to_the_dotted_names_queries_already_use() {
    let t = translate_props(json!({
        "author": { "properties": {
            "name": { "type": "text" },
            "id":   { "type": "keyword" },
        }},
    }));
    assert!(matches!(
        field(&t, "author.name").ftype,
        FieldType::Text { .. }
    ));
    assert_eq!(
        field(&t, "author.id").ftype,
        FieldType::Keyword { lowercase: false }
    );
}

#[test]
fn a_keyword_subfield_of_a_text_field_becomes_its_own_field() {
    let t = translate_props(json!({
        "title": { "type": "text", "fields": { "keyword": { "type": "keyword" } } },
    }));
    assert!(matches!(field(&t, "title").ftype, FieldType::Text { .. }));
    assert!(field(&t, "title.keyword").fast);
    // And the caller is told it is a field of its own now. Found by migrating a
    // real document and watching the aggregation come back with no buckets.
    let a = t
        .approximations
        .iter()
        .find(|a| a.field == "title.keyword")
        .expect("a multi-field must be reported, it is not a multi-field any more");
    assert!(a.reason.contains("no multi-fields"), "{}", a.reason);
}

/// The other way round, which is how a search library usually writes it: the
/// stored value is a keyword and the analysed view hangs off it.
#[test]
fn a_text_subfield_of_a_keyword_field_becomes_its_own_field() {
    let t = translate_props(json!({
        "name": {
            "type": "keyword",
            "fields": {
                "analyzed": { "type": "text", "analyzer": "standard" },
                "word_start": { "type": "text", "analyzer": "standard" },
            },
        },
    }));
    assert_eq!(
        field(&t, "name").ftype,
        FieldType::Keyword { lowercase: false }
    );
    assert!(matches!(
        field(&t, "name.analyzed").ftype,
        FieldType::Text { .. }
    ));
    assert!(matches!(
        field(&t, "name.word_start").ftype,
        FieldType::Text { .. }
    ));
    // Analysed text is never fast, subfield or not.
    assert!(!field(&t, "name.analyzed").fast);
}

/// A subfield of a type Wagon cannot represent is reported once, as unsupported,
/// rather than twice.
#[test]
fn an_unrepresentable_subfield_is_reported_as_unsupported() {
    let t = translate_props(json!({
        "name": { "type": "keyword", "fields": { "odd": { "type": "histogram" } } },
    }));
    assert!(t.unsupported.iter().any(|u| u.field == "name.odd"));
    assert!(!t.approximations.iter().any(|a| a.field == "name.odd"));
}

#[test]
fn index_false_and_doc_values_false_carry_across() {
    let t = translate_props(json!({
        "blob": { "type": "keyword", "index": false },
        "note": { "type": "keyword", "doc_values": false },
    }));
    assert!(!field(&t, "blob").indexed);
    assert!(!field(&t, "note").fast);
}

#[test]
fn nested_is_refused_rather_than_flattened() {
    // Flattening would change which documents match, silently.
    let t = translate_props(json!({
        "items": { "type": "nested", "properties": { "sku": { "type": "keyword" } } },
    }));
    assert!(!t.is_exact());
    let u = t.unsupported.iter().find(|u| u.field == "items").unwrap();
    assert_eq!(u.source_type, "nested");
    assert!(t.schema.fields.iter().all(|f| !f.name.starts_with("items")));
}

#[test]
fn types_with_no_equivalent_are_named_not_dropped() {
    let t = translate_props(json!({
        "where": { "type": "geo_point" },
        "addr":  { "type": "ip" },
        "vec":   { "type": "dense_vector" },
    }));
    let named: Vec<&str> = t.unsupported.iter().map(|u| u.field.as_str()).collect();
    for f in ["where", "addr", "vec"] {
        assert!(named.contains(&f), "{f} was dropped without being reported");
    }
}

#[test]
fn an_analyzer_wagon_does_not_have_is_reported_and_falls_back() {
    let t = translate_props(json!({
        "body": { "type": "text", "analyzer": "my_custom_chain" },
    }));
    assert!(t.unsupported.is_empty());
    let a = t.approximations.iter().find(|a| a.field == "body").unwrap();
    assert!(a.reason.contains("tokenisation will differ"));
    match &field(&t, "body").ftype {
        FieldType::Text { analyzer, .. } => assert_eq!(analyzer, "standard"),
        other => panic!("expected text, got {other:?}"),
    }
}

#[test]
fn a_language_analyzer_carries_over_instead_of_being_flattened() {
    // `english` is registered here under the name Elasticsearch uses, so the
    // mapping keeps it. Flattening it to `standard` would silently stop the
    // index stemming, and a search for `run` would stop finding `running`.
    let t = translate_props(json!({
        "body": { "type": "text", "analyzer": "english" },
    }));
    assert!(t.unsupported.is_empty());
    match &field(&t, "body").ftype {
        FieldType::Text { analyzer, .. } => assert_eq!(analyzer, "english"),
        other => panic!("expected text, got {other:?}"),
    }
    // Still an approximation, for a different reason: Elasticsearch's language
    // analyzers remove stop words and these do not.
    let a = t.approximations.iter().find(|a| a.field == "body").unwrap();
    assert!(
        a.reason.contains("stop words"),
        "the stop-word difference must be stated, not discovered in scores: {}",
        a.reason
    );
}

#[test]
fn every_date_field_is_reported_because_wagon_takes_epoch_millis_only() {
    // OpenSearch hands back ISO 8601 by default and Wagon rejects it. Learning that
    // from a failed bulk load halfway through a migration is the bad outcome this
    // report exists to prevent.
    let t = translate_props(json!({ "created": { "type": "date" } }));
    let a = t
        .approximations
        .iter()
        .find(|a| a.field == "created")
        .expect("a plain date field must still be reported");
    assert!(a.reason.contains("epoch milliseconds"));
}

#[test]
fn fields_allow_many_values_because_a_mapping_never_says_otherwise() {
    let t = translate_props(json!({ "tags": { "type": "keyword" } }));
    assert!(field(&t, "tags").multi);
}

#[test]
fn reads_a_whole_mapping_response_as_well_as_a_bare_mappings_object() {
    let whole = json!({
        "my-index": { "mappings": { "properties": { "a": { "type": "keyword" } } } },
    });
    let t = translate("t", "id", &whole).unwrap();
    assert_eq!(
        field(&t, "a").ftype,
        FieldType::Keyword { lowercase: false }
    );
}

#[test]
fn the_id_field_is_single_valued_even_when_the_mapping_declares_it_a_keyword() {
    // Wagon requires it, and a document with two ids has no meaning. Caught by
    // feeding a translated schema to a running server, not by reading the code.
    let t = translate(
        "t",
        "sku",
        &json!({ "mappings": { "properties": { "sku": { "type": "keyword" } } } }),
    )
    .unwrap();
    assert!(!field(&t, "sku").multi);
    crate::validate::validate(&t.schema).expect("must validate");
}

#[test]
fn the_translated_schema_is_one_wagon_accepts() {
    // The translator is useless if what it emits has to be hand-corrected before
    // `PUT /v1/indices/<name>` will take it.
    let t = translate_props(json!({
        "sku":     { "type": "keyword" },
        "title":   { "type": "text", "fields": { "keyword": { "type": "keyword" } } },
        "price":   { "type": "double" },
        "created": { "type": "date" },
        "author":  { "properties": { "name": { "type": "text" } } },
    }));
    crate::validate::validate(&t.schema).expect("translated schema must validate");
}

#[test]
fn a_mapping_without_properties_is_an_error_not_an_empty_schema() {
    assert!(translate("t", "id", &json!({ "mappings": {} })).is_err());
    assert!(translate("t", "id", &json!({ "nonsense": 1 })).is_err());
}

/// A `search_as_you_type` field used to be dropped, because the translator did
/// not recognise the type even though the engine has the feature. Dropping it
/// is the worst of the options: the index is created, the writes succeed, and
/// the field is simply not there to search.
#[test]
fn a_search_as_you_type_field_survives_translation() {
    let t = translate_props(json!({
        "name": { "type": "search_as_you_type" },
    }));
    assert!(t.unsupported.is_empty(), "{:?}", t.unsupported);
    assert_eq!(
        field(&t, "name").ftype,
        FieldType::Text {
            analyzer: "standard".into(),
            search_as_you_type: true,
            positions: true,
        }
    );
}

/// The flag belongs only to the type that asked for it; a plain text field is
/// not quietly given the extra shingle and edge-ngram indexing, which costs
/// space on every document.
#[test]
fn a_plain_text_field_does_not_get_search_as_you_type() {
    let t = translate_props(json!({ "body": { "type": "text" } }));
    assert_eq!(
        field(&t, "body").ftype,
        FieldType::Text {
            analyzer: "standard".into(),
            search_as_you_type: false,
            positions: true,
        }
    );
}

#[test]
fn an_analyzer_the_index_defines_comes_across_with_its_stop_words_and_synonyms() {
    let body = json!({
        "settings": {"index": {"analysis": {
            "filter": {
                "our_stop": {"type": "stop", "stopwords": ["the", "of"]},
                "our_stem": {"type": "stemmer", "language": "english"},
                "our_words": {"type": "synonym", "synonyms": ["laptop, notebook"]}
            },
            "analyzer": {
                "plain": {"type": "standard", "stopwords": "_english_"},
                "full": {
                    "tokenizer": "standard",
                    "filter": ["lowercase", "our_stop", "our_stem", "our_words"]
                }
            }
        }}},
        "mappings": {"properties": {
            "title": {"type": "text", "analyzer": "full"},
            "body": {"type": "text", "analyzer": "plain"}
        }}
    });
    let t = translate("x", "id", &body).expect("translate");
    assert!(t.is_exact(), "{:?}", t.approximations);
    let def = |n: &str| {
        t.schema
            .analyzers
            .iter()
            .find(|a| a.name == n)
            .unwrap_or_else(|| panic!("{n} was dropped"))
    };
    assert_eq!(def("plain").base, "standard");
    assert_eq!(def("plain").stopwords, ["_english_"]);
    assert_eq!(def("full").base, "english");
    assert_eq!(def("full").stopwords, ["the", "of"]);
    assert_eq!(def("full").synonyms, [["laptop", "notebook"]]);
}

#[test]
fn an_analyzer_that_cannot_be_built_says_why_on_the_field_that_names_it() {
    for (spec, why) in [
        (json!({"type": "pattern"}), "no `pattern` analyzer"),
        (json!({"tokenizer": "whitespace"}), "`whitespace` tokenizer"),
        (
            json!({"tokenizer": "standard", "filter": ["lowercase", "asciifolding"]}),
            "`asciifolding`",
        ),
        (
            json!({"tokenizer": "standard", "filter": ["stop", "lowercase"]}),
            "after lowercasing",
        ),
        (json!({"tokenizer": "standard"}), "does not lowercase"),
        (
            json!({"type": "standard", "max_token_length": 5}),
            "`max_token_length`",
        ),
    ] {
        let body = json!({
            "settings": {"analysis": {"analyzer": {"mine": spec}}},
            "mappings": {"properties": {"title": {"type": "text", "analyzer": "mine"}}}
        });
        let t = translate("x", "id", &body).expect("translate");
        assert!(t.schema.analyzers.is_empty());
        let note = &t.approximations[0];
        assert_eq!(note.field, "title");
        assert!(note.reason.contains(why), "{spec}: {}", note.reason);
    }
}

#[test]
fn a_field_naming_no_analyzer_gets_the_one_called_default() {
    let body = json!({
        "settings": {"analysis": {"analyzer": {
            "default": {"type": "english", "stopwords": "_english_"}
        }}},
        "mappings": {"properties": {"title": {"type": "text"}}}
    });
    let t = translate("x", "id", &body).expect("translate");
    let title = t.schema.fields.iter().find(|f| f.name == "title").unwrap();
    assert!(matches!(&title.ftype, FieldType::Text { analyzer, .. } if analyzer == "default"));
}

#[test]
fn the_shard_count_is_read_however_it_is_spelled() {
    for settings in [
        json!({"number_of_shards": 3}),
        json!({"index.number_of_shards": "3"}),
        json!({"index": {"number_of_shards": 3}}),
    ] {
        let t = translate(
            "x",
            "id",
            &json!({"settings": settings, "mappings": {"properties": {}}}),
        )
        .expect("translate");
        assert_eq!(t.schema.shards, 3, "{settings}");
    }
}
