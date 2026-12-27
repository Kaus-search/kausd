//! Schema validation.
//!
//! Wagon has no dynamic mapping, so the schema is the only description of an index
//! that ever exists. Everything downstream - field construction in wagon-index,
//! sort keys in wagon-collect, `field()` lookups in wagon-expr - trusts it. That makes
//! this function the one place where a bad index definition can still be rejected
//! cheaply, before any document is written against it.
//!
//! # The rules
//!
//! 1. **Index name** is non-empty, at most 255 characters, starts with a letter or
//!    digit, and otherwise contains only letters, digits, `_` and `-`. It is used as
//!    a file name by [`crate::SchemaRegistry`], so `..` and `/` must never reach it.
//! 2. **`id_field` exists and is `Keyword`.** Upsert is `delete_term(id)` +
//!    `add_document`; an analysed id would delete the wrong documents, or none.
//! 3. The id field is **indexed and single-valued**, for the same reason.
//! 4. **Field names are unique, non-empty**, contain only letters, digits, `_`, `-`
//!    and `.`, and are not one of the reserved sort sentinels (`_score`, `_expr`).
//! 5. **Counter names are unique and never collide with a field name.** Bare
//!    identifiers in an expression resolve as field, then counter, then param
//!    (SPEC.md), so a name that is both is a silently shadowed value.
//! 6. **A field used for sorting, aggregating, or read by a ranking expression must
//!    have `fast = true`.** Those three paths read a columnar value per candidate
//!    document; without a fast field there is nothing to read, and the only
//!    alternatives are a stored-field fetch per hit or a wrong answer. The schema
//!    alone cannot know which fields a future query will sort on, so this rule is
//!    enforced in two halves: [`validate`] rejects `fast = true` where the engine
//!    cannot honour it, and [`require_fast`] / [`validate_sort_key`] are called by
//!    the query layer with the field a request actually asked for.
//! 7. **`Text` and `Json` fields cannot be `fast`.** Sorting on analysed text sorts
//!    by an arbitrary token, which is the classic silent-wrong-answer bug; declare a
//!    `Keyword` sibling and sort on that. `Json` is stored, not indexed.
//! 8. **`Text { search_as_you_type: true }` requires `positions: true`** (and
//!    `indexed: true`). Search-as-you-type is a phrase-prefix query underneath, and
//!    phrase queries need positions.
//! 9. **Search-as-you-type subfield names must be free.** wagon-index derives
//!    `{f}._2gram`, `{f}._3gram` and `{f}._prefix` from the field, so a declared
//!    field or counter of that name would be overwritten.
//! 10. **Every field is at least one of stored, indexed or fast.** A field that is
//!     none of the three cannot be returned, searched or ranked on.
//! 11. **`commit_interval_ms >= 10`.** Readers see writes after a commit; committing
//!     more often than every 10ms buries the writer in segment merges.
//! 12. **A search-as-you-type field keeps its stop words.** Its subfields hold runs
//!     of words as written, which a query missing some of them cannot name.

use wagon_core::schema::{CounterDef, FieldDef, FieldType};
use wagon_core::{IndexSchema, Result, SortKey, WagonError};

use crate::sayt::sayt_subfields;

/// Smallest commit cadence an index may ask for, in milliseconds.
pub const MIN_COMMIT_INTERVAL_MS: u64 = 10;

/// The most shards an index may have, which is where OpenSearch stops too.
pub const MAX_SHARDS: usize = 1024;

/// Longest index name, in characters.
pub const MAX_INDEX_NAME_LEN: usize = 255;

/// Sort keys that name no field. See `wagon_core::search::SortKey`.
pub const SORT_SCORE: &str = "_score";
/// Sort key naming an expression rather than a field.
pub const SORT_EXPR: &str = "_expr";

fn schema_err(msg: impl Into<String>) -> WagonError {
    WagonError::Schema(msg.into())
}

/// Refuse an index of more than [`MAX_SHARDS`].
///
/// Every shard is an index of its own, with a writer and its threads: a number
/// out of a typing mistake would take the node down with it. Asked only of a
/// new index, so that one made before there was a limit still opens.
pub fn validate_shard_count(schema: &IndexSchema) -> Result<()> {
    if schema.shards > MAX_SHARDS {
        return Err(schema_err(format!(
            "an index can have at most {MAX_SHARDS} shards, got {}",
            schema.shards
        )));
    }
    Ok(())
}

/// Check a schema against every rule in this module's documentation.
///
/// Returns the first failure as `WagonError::Schema`, which the API layer renders as
/// HTTP 400.
pub fn validate(schema: &IndexSchema) -> Result<()> {
    validate_index_name(&schema.name)?;

    if schema.commit_interval_ms < MIN_COMMIT_INTERVAL_MS {
        return Err(schema_err(format!(
            "commit_interval_ms must be at least {MIN_COMMIT_INTERVAL_MS}, got {}",
            schema.commit_interval_ms
        )));
    }

    if schema.fields.is_empty() {
        return Err(schema_err("schema declares no fields"));
    }

    if let Some(key) = schema.streaming_key() {
        // A streaming index keeps one posting list, and this names it. Get
        // this wrong and there is no way to find a slice at all, so it is
        // checked here rather than discovered on the first query.
        let Some(def) = schema.fields.iter().find(|f| f.name == key) else {
            return Err(schema_err(format!(
                "`streaming` names field `{key}`, which the schema does not declare"
            )));
        };
        if !matches!(def.ftype, wagon_core::schema::FieldType::Keyword { .. }) {
            return Err(schema_err(format!(
                "`streaming` field `{key}` must be a keyword: it is the one field \
                 that keeps a posting list, and a slice is looked up by exact value"
            )));
        }
        if !def.indexed {
            return Err(schema_err(format!(
                "`streaming` field `{key}` must be indexed: it is the only way \
                 to find a slice without reading every document"
            )));
        }
        if key == schema.id_field {
            return Err(schema_err(
                "`streaming` cannot name the id field: every slice would hold \
                 one document, which is a lookup and not a search"
                    .to_string(),
            ));
        }
    }

    // Field names: shape, uniqueness, reserved words.
    let mut seen: Vec<&str> = Vec::with_capacity(schema.fields.len());
    for field in &schema.fields {
        validate_field_name(&field.name)?;
        if seen.contains(&field.name.as_str()) {
            return Err(schema_err(format!("duplicate field name {:?}", field.name)));
        }
        seen.push(&field.name);
    }

    for field in &schema.fields {
        validate_field(field)?;
        validate_stopwords(schema, field)?;
    }

    // Derived search-as-you-type subfields must not shadow anything declared.
    for field in &schema.fields {
        if !is_search_as_you_type(field) {
            continue;
        }
        for sub in sayt_subfields(&field.name) {
            if schema.field(&sub).is_some() {
                return Err(schema_err(format!(
                    "field {:?} collides with the subfield {sub:?} derived from the \
                     search-as-you-type field {:?}",
                    sub, field.name
                )));
            }
            if schema.counter(&sub).is_some() {
                return Err(schema_err(format!(
                    "counter {sub:?} collides with a subfield derived from the \
                     search-as-you-type field {:?}",
                    field.name
                )));
            }
        }
    }

    validate_id_field(schema)?;
    validate_counters(schema)?;
    validate_placement(schema)?;
    Ok(())
}

/// Where each shard lives, when the index names nodes at all.
///
/// Placement decides which machine holds which document, so a placement that
/// does not say something definite for every shard is refused here rather
/// than resolved by a default at open time on each node separately -- two
/// nodes guessing differently is how documents go missing.
fn validate_placement(schema: &IndexSchema) -> Result<()> {
    let Some(nodes) = &schema.shard_nodes else {
        return Ok(());
    };
    if nodes.len() != schema.shards {
        return Err(schema_err(format!(
            "shard_nodes describes {} shard(s) and the index has {}: it must name \
             every shard, in shard order",
            nodes.len(),
            schema.shards
        )));
    }
    for (i, copies) in nodes.shards() {
        if copies.is_empty() {
            return Err(schema_err(format!(
                "shard_nodes[{i}] names no node: every shard must name at least the \
                 node that holds it"
            )));
        }
        for node in copies {
            if node.trim().is_empty() {
                return Err(schema_err(format!(
                    "shard_nodes[{i}] has an empty node id: every shard must name the \
                     node that holds it"
                )));
            }
            if node != node.trim() {
                return Err(schema_err(format!(
                    "shard_nodes[{i}] names {node:?}, which has surrounding whitespace: \
                     node ids are compared exactly, so this would never match a \
                     node's --node-id"
                )));
            }
        }
        // Two copies on one node is not a second copy. It would look like
        // replication in the schema, cost twice the disk, and be lost in one
        // piece when that machine goes -- which is the one thing a replica
        // exists to prevent.
        let mut seen: Vec<&str> = Vec::new();
        for node in copies {
            if seen.contains(&node.as_str()) {
                return Err(schema_err(format!(
                    "shard_nodes[{i}] names {node:?} twice. Two copies of a shard on \
                     one node are lost together, so this is the cost of replication \
                     without the protection."
                )));
            }
            seen.push(node);
        }
    }

    // A replicated index whose shards have different numbers of copies is
    // almost always a typo, and the shard with fewer is the one that will be
    // lost. Saying so beats discovering it during the outage.
    let counts: Vec<usize> = nodes.shards().map(|(_, c)| c.len()).collect();
    if let (Some(fewest), Some(most)) = (counts.iter().min(), counts.iter().max()) {
        if fewest != most {
            let thin: Vec<usize> = counts
                .iter()
                .enumerate()
                .filter(|(_, c)| *c == fewest)
                .map(|(i, _)| i)
                .collect();
            return Err(schema_err(format!(
                "shard_nodes gives some shards {most} copies and shard(s) {thin:?} only \
                 {fewest}. The index would survive a lost node everywhere except there, \
                 which is not a property worth having by accident."
            )));
        }
    }
    Ok(())
}

fn validate_index_name(name: &str) -> Result<()> {
    if name.is_empty() {
        return Err(schema_err("index name is empty"));
    }
    if name.chars().count() > MAX_INDEX_NAME_LEN {
        return Err(schema_err(format!(
            "index name is longer than {MAX_INDEX_NAME_LEN} characters"
        )));
    }
    let first = name.chars().next().unwrap_or_default();
    if !first.is_ascii_alphanumeric() {
        return Err(schema_err(format!(
            "index name {name:?} must start with an ASCII letter or digit"
        )));
    }
    if let Some(bad) = name
        .chars()
        .find(|c| !(c.is_ascii_alphanumeric() || *c == '_' || *c == '-'))
    {
        return Err(schema_err(format!(
            "index name {name:?} contains {bad:?}; only ASCII letters, digits, '_' and '-' \
             are allowed, because the name is also a file name"
        )));
    }
    Ok(())
}

fn validate_field_name(name: &str) -> Result<()> {
    if name.is_empty() {
        return Err(schema_err("field name is empty"));
    }
    if name == SORT_SCORE || name == SORT_EXPR {
        return Err(schema_err(format!(
            "field name {name:?} is reserved: it names a sort key, not a field"
        )));
    }
    if let Some(bad) = name
        .chars()
        .find(|c| !(c.is_ascii_alphanumeric() || *c == '_' || *c == '-' || *c == '.'))
    {
        return Err(schema_err(format!(
            "field name {name:?} contains {bad:?}; only ASCII letters, digits, '_', '-' \
             and '.' are allowed"
        )));
    }
    Ok(())
}

fn validate_field(field: &FieldDef) -> Result<()> {
    if !field.stored && !field.indexed && !field.fast {
        return Err(schema_err(format!(
            "field {:?} is neither stored, indexed nor fast, so nothing can read it",
            field.name
        )));
    }

    match &field.ftype {
        FieldType::DenseVector { dims, .. } => {
            if *dims == 0 {
                return Err(schema_err(format!(
                    "field {:?} is a dense_vector of zero dimensions, which can hold \
                     nothing and match nothing",
                    field.name
                )));
            }
            // A ceiling, so that a typo in a mapping is caught when the index
            // is created rather than when the first document is 4 GB. The
            // largest embeddings in common use are a few thousand wide.
            const MAX_DIMS: usize = 8192;
            if *dims > MAX_DIMS {
                return Err(schema_err(format!(
                    "field {:?} asks for {dims} dimensions, over the limit of \
                     {MAX_DIMS}",
                    field.name
                )));
            }
            if !field.fast {
                return Err(schema_err(format!(
                    "field {:?} is a dense_vector and must be `fast`: the values are \
                     read per candidate document while scoring, which is what a fast \
                     field is",
                    field.name
                )));
            }
        }
        FieldType::Text {
            analyzer,
            search_as_you_type,
            positions,
        } => {
            if analyzer.trim().is_empty() {
                return Err(schema_err(format!(
                    "field {:?} names an empty analyzer",
                    field.name
                )));
            }
            if field.fast {
                return Err(schema_err(format!(
                    "text field {:?} cannot be fast: sorting or aggregating on analysed \
                     text ranks by an arbitrary token. Declare a keyword field and make \
                     that one fast",
                    field.name
                )));
            }
            if *search_as_you_type {
                if !*positions {
                    return Err(schema_err(format!(
                        "field {:?} has search_as_you_type but positions = false; \
                         search-as-you-type is a phrase-prefix query and needs positions",
                        field.name
                    )));
                }
                if !field.indexed {
                    return Err(schema_err(format!(
                        "field {:?} has search_as_you_type but indexed = false",
                        field.name
                    )));
                }
            }
        }
        FieldType::Json => {
            if field.fast {
                return Err(schema_err(format!(
                    "json field {:?} cannot be fast: json is stored, not indexed",
                    field.name
                )));
            }
        }
        FieldType::Keyword { .. }
        | FieldType::I64
        | FieldType::U64
        | FieldType::F64
        | FieldType::Bool
        | FieldType::Date => {}
    }
    Ok(())
}

fn validate_id_field(schema: &IndexSchema) -> Result<()> {
    let Some(id) = schema.field(&schema.id_field) else {
        return Err(schema_err(format!(
            "id_field {:?} is not declared in fields",
            schema.id_field
        )));
    };
    if !matches!(id.ftype, FieldType::Keyword { .. }) {
        return Err(schema_err(format!(
            "id_field {:?} must be a keyword field, got {}",
            schema.id_field,
            type_name(&id.ftype)
        )));
    }
    if !id.indexed {
        return Err(schema_err(format!(
            "id_field {:?} must be indexed: upsert deletes by this term",
            schema.id_field
        )));
    }
    if id.multi {
        return Err(schema_err(format!(
            "id_field {:?} must be single-valued",
            schema.id_field
        )));
    }
    Ok(())
}

fn validate_counters(schema: &IndexSchema) -> Result<()> {
    let mut seen: Vec<&str> = Vec::with_capacity(schema.counters.len());
    for counter in &schema.counters {
        validate_counter_name(&counter.name)?;
        if seen.contains(&counter.name.as_str()) {
            return Err(schema_err(format!(
                "duplicate counter name {:?}",
                counter.name
            )));
        }
        seen.push(&counter.name);
        if schema.field(&counter.name).is_some() {
            return Err(schema_err(format!(
                "counter {:?} collides with a field of the same name: a bare identifier in \
                 an expression resolves as field, then counter, so the counter would be \
                 unreachable",
                counter.name
            )));
        }
        validate_counter_default(counter)?;
    }
    Ok(())
}

fn validate_counter_name(name: &str) -> Result<()> {
    if name.is_empty() {
        return Err(schema_err("counter name is empty"));
    }
    if name == SORT_SCORE || name == SORT_EXPR {
        return Err(schema_err(format!("counter name {name:?} is reserved")));
    }
    if let Some(bad) = name
        .chars()
        .find(|c| !(c.is_ascii_alphanumeric() || *c == '_' || *c == '-' || *c == '.'))
    {
        return Err(schema_err(format!(
            "counter name {name:?} contains {bad:?}; only ASCII letters, digits, '_', '-' \
             and '.' are allowed"
        )));
    }
    Ok(())
}

fn validate_counter_default(counter: &CounterDef) -> Result<()> {
    if let Some(default) = counter.default {
        if !default.is_finite() {
            return Err(schema_err(format!(
                "counter {:?} has a non-finite default",
                counter.name
            )));
        }
    }
    Ok(())
}

/// Rule 6, second half: the field a query wants to sort on, aggregate over, or read
/// from a ranking expression must exist and be `fast`.
///
/// Call this from the query layer, where the field a request actually named is
/// known. Returns `WagonError::Schema`, which the API renders as HTTP 400, so the
/// caller learns to add `"fast": true` instead of getting empty buckets.
pub fn require_fast(schema: &IndexSchema, field: &str) -> Result<()> {
    // `_id` is how a client spells the id field, and a sort or an aggregation
    // may name it just as a query may. Resolved here and not in
    // `IndexSchema::field`, because this is the query layer: a *document* that
    // arrives carrying a field called `_id` is still an undeclared field, and
    // should still be refused as one.
    let field = if field == "_id" {
        schema.id_field.as_str()
    } else {
        field
    };
    let Some(def) = schema.field(field) else {
        return Err(schema_err(format!(
            "field {field:?} is not declared in index {:?}",
            schema.name
        )));
    };
    if !def.fast {
        return Err(schema_err(format!(
            "field {field:?} must be declared with \"fast\": true to be used for sorting, \
             aggregation or expression ranking"
        )));
    }
    Ok(())
}

/// Whether a field can be sorted on, aggregated over or read by an expression.
pub fn is_fast(schema: &IndexSchema, field: &str) -> bool {
    schema.field(field).map(|f| f.fast).unwrap_or(false)
}

/// Every fast field in the schema.
pub fn fast_fields(schema: &IndexSchema) -> Vec<&FieldDef> {
    schema.fields.iter().filter(|f| f.fast).collect()
}

/// Check one sort key against the schema.
///
/// `_score` always sorts; `_expr` sorts when the key carries an expression (whose
/// own field references are checked by wagon-expr against [`require_fast`]); anything
/// else must be a declared fast field.
pub fn validate_sort_key(schema: &IndexSchema, sort: &SortKey) -> Result<()> {
    match sort.field.as_str() {
        SORT_SCORE => Ok(()),
        SORT_EXPR => {
            if sort.expr.as_deref().map(str::trim).unwrap_or("").is_empty() {
                Err(schema_err("sort on \"_expr\" needs an \"expr\" source"))
            } else {
                Ok(())
            }
        }
        field => require_fast(schema, field),
    }
}

/// Rule 12.
fn validate_stopwords(schema: &IndexSchema, field: &FieldDef) -> Result<()> {
    let FieldType::Text {
        analyzer,
        search_as_you_type: true,
        ..
    } = &field.ftype
    else {
        return Ok(());
    };
    let drops_words = schema
        .analyzers
        .iter()
        .any(|a| a.name == *analyzer && !a.stopwords.is_empty());
    if drops_words {
        // The pairs and triples beside the field are cut from the text as it
        // was written, so a query with its stop words gone asks for pairs that
        // were never adjacent and finds nothing.
        return Err(schema_err(format!(
            "field {:?} is search_as_you_type and its analyzer {analyzer:?} removes stop \
             words. Completion matches the words as they were typed, one after another, \
             so use an analyzer that keeps them, and index the text a second time under \
             {analyzer:?} if full-text search should drop them",
            field.name
        )));
    }
    Ok(())
}

/// Whether this field asks for the search-as-you-type subfields.
pub fn is_search_as_you_type(field: &FieldDef) -> bool {
    matches!(
        field.ftype,
        FieldType::Text {
            search_as_you_type: true,
            ..
        }
    )
}

fn type_name(ftype: &FieldType) -> &'static str {
    match ftype {
        FieldType::Text { .. } => "text",
        FieldType::Keyword { .. } => "keyword",
        FieldType::I64 => "i64",
        FieldType::U64 => "u64",
        FieldType::F64 => "f64",
        FieldType::Bool => "bool",
        FieldType::Date => "date",
        FieldType::Json => "json",
        FieldType::DenseVector { .. } => "dense_vector",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::{counter, field, keyword, schema, text};
    use wagon_core::schema::CounterType;

    fn err(schema: &IndexSchema) -> String {
        validate(schema).unwrap_err().to_string()
    }

    #[test]
    fn a_minimal_schema_is_valid() {
        assert!(validate(&schema("posts", vec![keyword("id")])).is_ok());
    }

    #[test]
    fn errors_are_schema_errors_with_a_400() {
        let mut s = schema("posts", vec![keyword("id")]);
        s.id_field = "missing".into();
        let e = validate(&s).unwrap_err();
        assert!(matches!(e, WagonError::Schema(_)));
        assert_eq!(e.status_code(), 400);
    }

    // --- rule 1: index name -----------------------------------------------------

    #[test]
    fn index_name_must_be_present_and_safe() {
        for name in ["", "../etc", "a/b", "has space", "_leading", "ünïcode"] {
            let s = schema(name, vec![keyword("id")]);
            assert!(validate(&s).is_err(), "accepted index name {name:?}");
        }
        for name in ["posts", "posts-v2", "posts_v2", "a1"] {
            let s = schema(name, vec![keyword("id")]);
            assert!(validate(&s).is_ok(), "rejected index name {name:?}");
        }
    }

    #[test]
    fn index_name_length_is_bounded() {
        let s = schema("a".repeat(MAX_INDEX_NAME_LEN + 1), vec![keyword("id")]);
        assert!(err(&s).contains("longer than"));
        let s = schema("a".repeat(MAX_INDEX_NAME_LEN), vec![keyword("id")]);
        assert!(validate(&s).is_ok());
    }

    // --- rules 2 and 3: the id field --------------------------------------------

    #[test]
    fn id_field_must_exist() {
        let mut s = schema("posts", vec![keyword("id")]);
        s.id_field = "doc_id".into();
        assert!(err(&s).contains("id_field"));
    }

    #[test]
    fn id_field_must_be_keyword() {
        let mut s = schema("posts", vec![field("id", FieldType::I64)]);
        assert!(err(&s).contains("must be a keyword"));

        s = schema("posts", vec![text("id")]);
        assert!(err(&s).contains("must be a keyword"));
    }

    #[test]
    fn a_renamed_keyword_id_field_is_fine() {
        let mut s = schema("posts", vec![keyword("doc_id")]);
        s.id_field = "doc_id".into();
        assert!(validate(&s).is_ok());
    }

    #[test]
    fn id_field_must_be_indexed_and_single_valued() {
        let mut s = schema("posts", vec![keyword("id")]);
        s.fields[0].indexed = false;
        assert!(err(&s).contains("must be indexed"));

        let mut s = schema("posts", vec![keyword("id")]);
        s.fields[0].multi = true;
        assert!(err(&s).contains("single-valued"));
    }

    // --- rule 4: field names ----------------------------------------------------

    #[test]
    fn duplicate_field_names_are_rejected() {
        let s = schema("posts", vec![keyword("id"), text("title"), text("title")]);
        assert!(err(&s).contains("duplicate field name"));
    }

    #[test]
    fn distinct_field_names_are_accepted() {
        let s = schema("posts", vec![keyword("id"), text("title"), text("body")]);
        assert!(validate(&s).is_ok());
    }

    #[test]
    fn empty_and_reserved_field_names_are_rejected() {
        for name in ["", "_score", "_expr", "bad name", "bad/name"] {
            let s = schema("posts", vec![keyword("id"), text(name)]);
            assert!(validate(&s).is_err(), "accepted field name {name:?}");
        }
    }

    #[test]
    fn a_schema_with_no_fields_is_rejected() {
        let s = schema("posts", vec![]);
        assert!(err(&s).contains("no fields"));
    }

    // --- rule 5: counter names --------------------------------------------------

    #[test]
    fn duplicate_counter_names_are_rejected() {
        let mut s = schema("posts", vec![keyword("id")]);
        s.counters = vec![
            counter("likes", CounterType::I64),
            counter("likes", CounterType::F64),
        ];
        assert!(err(&s).contains("duplicate counter name"));
    }

    #[test]
    fn counters_may_not_collide_with_fields() {
        let mut s = schema("posts", vec![keyword("id"), field("likes", FieldType::I64)]);
        s.counters = vec![counter("likes", CounterType::I64)];
        assert!(err(&s).contains("collides with a field"));
    }

    #[test]
    fn distinct_counters_are_accepted() {
        let mut s = schema("posts", vec![keyword("id")]);
        s.counters = vec![
            counter("likes", CounterType::I64),
            counter("views", CounterType::F64),
            counter("viewers", CounterType::I64Set),
        ];
        assert!(validate(&s).is_ok());
    }

    #[test]
    fn empty_or_reserved_counter_names_are_rejected() {
        for name in ["", "_score", "likes!"] {
            let mut s = schema("posts", vec![keyword("id")]);
            s.counters = vec![counter(name, CounterType::I64)];
            assert!(validate(&s).is_err(), "accepted counter name {name:?}");
        }
    }

    #[test]
    fn a_non_finite_counter_default_is_rejected() {
        let mut s = schema("posts", vec![keyword("id")]);
        let mut c = counter("likes", CounterType::F64);
        c.default = Some(f64::NAN);
        s.counters = vec![c];
        assert!(err(&s).contains("non-finite"));
    }

    // --- rules 6 and 7: fast fields ---------------------------------------------

    #[test]
    fn numeric_and_keyword_fields_may_be_fast() {
        let mut s = schema("posts", vec![keyword("id"), field("score", FieldType::F64)]);
        s.fields[1].fast = true;
        assert!(validate(&s).is_ok());
        assert!(require_fast(&s, "score").is_ok());
        assert!(is_fast(&s, "score"));
        assert_eq!(fast_fields(&s).len(), 1);
    }

    #[test]
    fn sorting_on_a_non_fast_field_is_rejected_at_query_time() {
        let s = schema("posts", vec![keyword("id"), field("score", FieldType::F64)]);
        let e = require_fast(&s, "score").unwrap_err();
        assert!(e.to_string().contains("fast"), "{e}");
        assert_eq!(e.status_code(), 400);
        assert!(!is_fast(&s, "score"));
    }

    #[test]
    fn sorting_on_an_unknown_field_is_rejected() {
        let s = schema("posts", vec![keyword("id")]);
        assert!(require_fast(&s, "nope")
            .unwrap_err()
            .to_string()
            .contains("not declared"));
    }

    #[test]
    fn sort_key_sentinels() {
        let mut s = schema("posts", vec![keyword("id"), field("score", FieldType::F64)]);
        s.fields[1].fast = true;

        let key = |field: &str, expr: Option<&str>| SortKey {
            field: field.into(),
            desc: true,
            expr: expr.map(Into::into),
            missing_last: false,
        };
        assert!(validate_sort_key(&s, &key(SORT_SCORE, None)).is_ok());
        assert!(validate_sort_key(&s, &key(SORT_EXPR, Some("field(\"score\")"))).is_ok());
        assert!(validate_sort_key(&s, &key(SORT_EXPR, None)).is_err());
        assert!(validate_sort_key(&s, &key("score", None)).is_ok());
        assert!(validate_sort_key(&s, &key("id", None)).is_err());
    }

    #[test]
    fn text_and_json_fields_may_not_be_fast() {
        let mut s = schema("posts", vec![keyword("id"), text("title")]);
        s.fields[1].fast = true;
        assert!(err(&s).contains("cannot be fast"));

        let mut s = schema(
            "posts",
            vec![keyword("id"), field("payload", FieldType::Json)],
        );
        s.fields[1].fast = true;
        assert!(err(&s).contains("cannot be fast"));
    }

    // --- rule 8: search-as-you-type ---------------------------------------------

    #[test]
    fn search_as_you_type_requires_positions() {
        let mut s = schema("posts", vec![keyword("id")]);
        s.fields.push(FieldDef {
            name: "title".into(),
            ftype: FieldType::Text {
                analyzer: "standard".into(),
                search_as_you_type: true,
                positions: false,
            },
            stored: true,
            indexed: true,
            fast: false,
            multi: false,
        });
        assert!(err(&s).contains("positions"));

        s.fields[1].ftype = FieldType::Text {
            analyzer: "standard".into(),
            search_as_you_type: true,
            positions: true,
        };
        assert!(validate(&s).is_ok());
    }

    #[test]
    fn search_as_you_type_requires_an_indexed_field() {
        let mut s = schema("posts", vec![keyword("id")]);
        s.fields.push(FieldDef {
            name: "title".into(),
            ftype: FieldType::Text {
                analyzer: "standard".into(),
                search_as_you_type: true,
                positions: true,
            },
            stored: true,
            indexed: false,
            fast: false,
            multi: false,
        });
        assert!(err(&s).contains("indexed"));
    }

    #[test]
    fn a_plain_text_field_may_drop_positions() {
        let mut s = schema("posts", vec![keyword("id"), text("body")]);
        s.fields[1].ftype = FieldType::Text {
            analyzer: "standard".into(),
            search_as_you_type: false,
            positions: false,
        };
        assert!(validate(&s).is_ok());
    }

    #[test]
    fn an_empty_analyzer_name_is_rejected() {
        let mut s = schema("posts", vec![keyword("id"), text("body")]);
        s.fields[1].ftype = FieldType::Text {
            analyzer: "  ".into(),
            search_as_you_type: false,
            positions: true,
        };
        assert!(err(&s).contains("analyzer"));
    }

    // --- rule 9: derived subfields ----------------------------------------------

    #[test]
    fn a_declared_field_may_not_shadow_a_derived_subfield() {
        let mut s = schema("posts", vec![keyword("id")]);
        s.fields.push(FieldDef {
            name: "title".into(),
            ftype: FieldType::Text {
                analyzer: "standard".into(),
                search_as_you_type: true,
                positions: true,
            },
            stored: true,
            indexed: true,
            fast: false,
            multi: false,
        });
        s.fields.push(text("title._2gram"));
        assert!(err(&s).contains("collides"));
    }

    #[test]
    fn a_counter_may_not_shadow_a_derived_subfield() {
        let mut s = schema("posts", vec![keyword("id")]);
        s.fields.push(FieldDef {
            name: "title".into(),
            ftype: FieldType::Text {
                analyzer: "standard".into(),
                search_as_you_type: true,
                positions: true,
            },
            stored: true,
            indexed: true,
            fast: false,
            multi: false,
        });
        s.counters = vec![counter("title._prefix", CounterType::I64)];
        assert!(err(&s).contains("collides"));
    }

    #[test]
    fn subfield_names_are_free_when_the_field_is_not_sayt() {
        // Without search_as_you_type nothing is derived, so the name is ordinary.
        let s = schema(
            "posts",
            vec![keyword("id"), text("title"), text("title._2gram")],
        );
        assert!(validate(&s).is_ok());
    }

    // --- rule 10: reachability --------------------------------------------------

    #[test]
    fn a_field_that_is_neither_stored_indexed_nor_fast_is_rejected() {
        let mut s = schema("posts", vec![keyword("id"), text("body")]);
        s.fields[1].stored = false;
        s.fields[1].indexed = false;
        s.fields[1].fast = false;
        assert!(err(&s).contains("neither stored"));
    }

    // --- rule 11: commit interval -----------------------------------------------

    #[test]
    fn commit_interval_has_a_floor() {
        let mut s = schema("posts", vec![keyword("id")]);
        for bad in [0, 1, MIN_COMMIT_INTERVAL_MS - 1] {
            s.commit_interval_ms = bad;
            assert!(err(&s).contains("commit_interval_ms"));
        }
        for ok in [MIN_COMMIT_INTERVAL_MS, 1000, 60_000] {
            s.commit_interval_ms = ok;
            assert!(validate(&s).is_ok(), "rejected commit_interval_ms {ok}");
        }
    }

    #[test]
    fn a_realistic_schema_passes() {
        let mut s = schema(
            "posts",
            vec![
                keyword("id"),
                FieldDef {
                    name: "title".into(),
                    ftype: FieldType::Text {
                        analyzer: "standard".into(),
                        search_as_you_type: true,
                        positions: true,
                    },
                    stored: true,
                    indexed: true,
                    fast: false,
                    multi: false,
                },
                text("body"),
                FieldDef {
                    fast: true,
                    ..field("created_at", FieldType::Date)
                },
                FieldDef {
                    fast: true,
                    multi: true,
                    ..keyword("tags")
                },
                field("payload", FieldType::Json),
            ],
        );
        s.counters = vec![
            counter("likes", CounterType::I64),
            counter("viewers", CounterType::I64Set),
        ];
        s.commit_interval_ms = 500;
        validate(&s).expect("schema should be valid");
        assert_eq!(
            fast_fields(&s)
                .iter()
                .map(|f| f.name.as_str())
                .collect::<Vec<_>>(),
            ["created_at", "tags"]
        );
    }
}
