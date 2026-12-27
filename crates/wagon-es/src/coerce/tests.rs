use super::value_for;
use serde_json::json;
use wagon_core::schema::{FieldDef, FieldType, IndexSchema};
use wagon_core::Value as KValue;

fn schema() -> IndexSchema {
    let f = |name: &str, ftype: FieldType| FieldDef {
        name: name.to_string(),
        ftype,
        stored: true,
        indexed: true,
        fast: true,
        multi: true,
    };
    IndexSchema {
        streaming: None,
        analyzers: Vec::new(),
        name: "t".into(),
        id_field: "id".into(),
        fields: vec![
            f("id", FieldType::Keyword { lowercase: false }),
            f("tag", FieldType::Keyword { lowercase: false }),
            f(
                "body",
                FieldType::Text {
                    analyzer: "standard".into(),
                    search_as_you_type: false,
                    positions: true,
                },
            ),
            f("n", FieldType::I64),
            f("u", FieldType::U64),
            f("x", FieldType::F64),
            f("ok", FieldType::Bool),
            f("at", FieldType::Date),
            f("blob", FieldType::Json),
        ],
        counters: Vec::new(),
        commit_interval_ms: 1000,
        shards: 1,
        routing_field: None,
        shard_nodes: None,
        placement_version: 0,
    }
}

fn c(field: &str, v: serde_json::Value) -> KValue {
    value_for(&schema(), field, &v).unwrap_or_else(|e| panic!("{field} {v}: {e}"))
}

fn refused(field: &str, v: serde_json::Value) -> String {
    match value_for(&schema(), field, &v) {
        Ok(got) => panic!("{field} {v} should have been refused, gave {got:?}"),
        Err(e) => e.to_string(),
    }
}

/// The case that stopped a real client indexing anything at all.
#[test]
fn a_boolean_in_a_keyword_field_is_indexed_as_text() {
    assert_eq!(c("tag", json!(true)), KValue::Str("true".into()));
    assert_eq!(c("tag", json!(false)), KValue::Str("false".into()));
}

#[test]
fn a_number_in_a_text_field_is_indexed_as_text() {
    assert_eq!(c("body", json!(42)), KValue::Str("42".into()));
    assert_eq!(c("tag", json!(7)), KValue::Str("7".into()));
}

#[test]
fn a_numeric_string_is_read_as_the_number() {
    assert_eq!(c("n", json!("42")), KValue::I64(42));
    assert_eq!(c("x", json!("1.5")), KValue::F64(1.5));
    // Whitespace around it is not a reason to fail.
    assert_eq!(c("n", json!(" 42 ")), KValue::I64(42));
}

/// JSON writes `7.0` for a whole number, and it is still a whole number.
#[test]
fn a_whole_number_written_as_a_float_fits_an_integer_field() {
    assert_eq!(c("n", json!(7.0)), KValue::I64(7));
}

#[test]
fn a_genuinely_fractional_value_does_not_fit_an_integer_field() {
    let msg = refused("n", json!(7.5));
    assert!(msg.contains("fractional"), "{msg}");
    assert!(msg.contains("`n`"), "the field should be named: {msg}");
}

#[test]
fn a_word_is_not_a_number() {
    let msg = refused("n", json!("forty-two"));
    assert!(msg.contains("forty-two"), "{msg}");
    assert!(msg.contains("`n`"), "{msg}");
}

#[test]
fn booleans_read_from_their_string_spellings() {
    assert_eq!(c("ok", json!(true)), KValue::Bool(true));
    assert_eq!(c("ok", json!("true")), KValue::Bool(true));
    assert_eq!(c("ok", json!("false")), KValue::Bool(false));
    // Elasticsearch treats the empty string as false.
    assert_eq!(c("ok", json!("")), KValue::Bool(false));
    assert!(!refused("ok", json!("maybe")).is_empty());
}

#[test]
fn a_negative_number_does_not_fit_an_unsigned_field() {
    let msg = refused("u", json!(-1));
    assert!(msg.contains("negative"), "{msg}");
}

/// The conversion that makes an ordinary Elasticsearch document loadable.
#[test]
fn an_iso_date_becomes_epoch_milliseconds() {
    assert_eq!(c("at", json!("1970-01-01T00:00:00Z")), KValue::Date(0));
    assert_eq!(c("at", json!("1970-01-02")), KValue::Date(86_400_000));
    // Epoch milliseconds pass through, as a number or as a string.
    assert_eq!(c("at", json!(86_400_000)), KValue::Date(86_400_000));
    assert_eq!(c("at", json!("86400000")), KValue::Date(86_400_000));
}

#[test]
fn an_unreadable_date_names_the_field_rather_than_defaulting() {
    // Quietly storing the epoch would be a date nobody sent.
    let msg = refused("at", json!("last tuesday"));
    assert!(msg.contains("`at`"), "{msg}");
    assert!(msg.contains("last tuesday"), "{msg}");
}

#[test]
fn an_array_is_coerced_element_by_element() {
    assert_eq!(
        c("n", json!(["1", 2, 3.0])),
        KValue::Arr(vec![KValue::I64(1), KValue::I64(2), KValue::I64(3)])
    );
}

#[test]
fn null_is_absent_whatever_the_type() {
    assert_eq!(c("n", json!(null)), KValue::Null);
    assert_eq!(c("at", json!(null)), KValue::Null);
}

#[test]
fn a_json_field_keeps_its_shape() {
    let v = json!({"a": [1, 2], "b": "c"});
    assert_eq!(c("blob", v.clone()), KValue::from(v));
}

/// A field the schema does not declare is the engine's business, not this
/// module's: it has no declared type to convert to.
#[test]
fn an_undeclared_field_passes_through() {
    assert_eq!(c("nowhere", json!("x")), KValue::Str("x".into()));
    assert_eq!(c("nowhere", json!(5)), KValue::I64(5));
}
