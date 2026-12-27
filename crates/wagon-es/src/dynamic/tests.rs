use super::{infer, missing_fields};
use serde_json::json;
use wagon_core::schema::{FieldDef, FieldType, IndexSchema};

fn t(v: serde_json::Value) -> FieldType {
    infer("f", &v)
        .unwrap_or_else(|e| panic!("{v}: {e}"))
        .unwrap_or_else(|| panic!("{v} should infer a field"))
        .ftype
}

fn is_text(ft: &FieldType) -> bool {
    matches!(ft, FieldType::Text { .. })
}

#[test]
fn types_come_from_the_value() {
    assert_eq!(t(json!(true)), FieldType::Bool);
    assert_eq!(t(json!(42)), FieldType::I64);
    assert_eq!(t(json!(-7)), FieldType::I64);
    assert_eq!(t(json!(1.5)), FieldType::F64);
    assert!(is_text(&t(json!("hello"))));
}

/// How the number is written decides, which is Elasticsearch's rule as well.
/// Reading `7.0` as a whole number would mean the next document's `7.5` no
/// longer fit a field that should have held it.
#[test]
fn a_number_written_with_a_decimal_point_is_not_a_whole_number() {
    assert_eq!(t(json!(7.0)), FieldType::F64);
    assert_eq!(t(json!(7)), FieldType::I64);
}

#[test]
fn an_array_takes_its_elements_type_and_is_multi_valued() {
    let def = infer("f", &json!(["a", "b"])).unwrap().unwrap();
    assert!(is_text(&def.ftype));
    assert!(def.multi, "an array means the field holds several values");

    let def = infer("f", &json!([1, 2, 3])).unwrap().unwrap();
    assert_eq!(def.ftype, FieldType::I64);
    assert!(def.multi);
}

/// Nulls are skipped when looking for the element that says what the type is.
#[test]
fn an_array_with_nulls_in_it_still_infers() {
    let def = infer("f", &json!([null, 5])).unwrap().unwrap();
    assert_eq!(def.ftype, FieldType::I64);
}

/// No evidence, no field. A later document with a real value declares it.
#[test]
fn a_value_that_says_nothing_infers_nothing() {
    assert!(infer("f", &json!(null)).unwrap().is_none());
    assert!(infer("f", &json!([])).unwrap().is_none());
    assert!(infer("f", &json!([null, null])).unwrap().is_none());
}

/// Flattening would quietly change what a query for the field means.
#[test]
fn an_object_is_refused_with_a_reason() {
    let err = infer("meta", &json!({"a": 1})).unwrap_err().to_string();
    assert!(err.contains("meta"), "{err}");
    assert!(err.contains("nested"), "{err}");
}

#[test]
fn an_array_of_arrays_is_refused() {
    assert!(infer("f", &json!([[1], [2]])).is_err());
}

/// A field that arrived undeclared may be sorted or aggregated on, and there is
/// no second chance to decide.
#[test]
fn inferred_fields_are_stored_indexed_and_fast() {
    for v in [json!(1), json!(1.5), json!(true)] {
        let def = infer("f", &v).unwrap().unwrap();
        assert!(def.stored && def.indexed && def.fast, "{v}: {def:?}");
    }
}

/// Analysed text is the exception: sorting on it sorts by whichever token comes
/// first, so Wagon refuses a fast text field and this must not ask for one.
#[test]
fn inferred_text_is_not_fast() {
    let def = infer("f", &json!("x")).unwrap().unwrap();
    assert!(def.stored && def.indexed, "{def:?}");
    assert!(!def.fast, "analysed text cannot be sorted on: {def:?}");
}

fn schema() -> IndexSchema {
    IndexSchema {
        streaming: None,
        analyzers: Vec::new(),
        name: "t".into(),
        id_field: "id".into(),
        fields: vec![FieldDef {
            name: "id".into(),
            ftype: FieldType::Keyword { lowercase: false },
            stored: true,
            indexed: true,
            fast: true,
            multi: false,
        }],
        counters: Vec::new(),
        commit_interval_ms: 1000,
        shards: 1,
        routing_field: None,
        shard_nodes: None,
        placement_version: 0,
    }
}

#[test]
fn only_undeclared_fields_come_back() {
    let doc = json!({"id": "1", "title": "x", "n": 5});
    let got = missing_fields(&schema(), doc.as_object().unwrap()).unwrap();
    let mut names: Vec<&str> = got.iter().map(|f| f.name.as_str()).collect();
    names.sort_unstable();
    assert_eq!(names, vec!["n", "title"], "`id` is already declared");
}

#[test]
fn a_document_that_fits_the_schema_needs_nothing() {
    let doc = json!({"id": "1"});
    assert!(missing_fields(&schema(), doc.as_object().unwrap())
        .unwrap()
        .is_empty());
}

/// Elasticsearch's own metadata is not document content.
#[test]
fn underscore_prefixed_keys_are_not_fields() {
    let doc = json!({"id": "1", "_index": "t", "_score": 1.0});
    assert!(missing_fields(&schema(), doc.as_object().unwrap())
        .unwrap()
        .is_empty());
}
