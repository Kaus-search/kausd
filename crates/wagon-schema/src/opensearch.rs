//! Translating an OpenSearch or Elasticsearch mapping into a Wagon schema.
//!
//! This exists so that adopting Wagon does not begin with transcribing a mapping by
//! hand. It takes what `GET /<index>/_mapping` returns and produces a schema Wagon
//! will accept, together with a list of everything it could not carry across.
//!
//! The list is the important half. A mapping translator that silently approximates
//! is worse than none: the index builds, the queries run, and the difference turns
//! up as wrong results months later. So every field this cannot represent is
//! reported by name and reason, and nothing is guessed. A caller that wants the
//! schema anyway can take it and accept the named gaps; a caller that does not can
//! stop. What this never does is quietly drop a field or substitute a type.
//!
//! What it cannot do, and no amount of work here would change: read an OpenSearch
//! *snapshot*. Those hold Lucene codec files -- BlockTree term dictionaries, BKD
//! trees, compressed stored fields -- and Tantivy shares none of those formats.
//! Moving the documents means reading them from a running cluster and writing them
//! through `_bulk`, which is what the migration path does with this schema in hand.

use serde::{Deserialize, Serialize};
use serde_json::Value;
use wagon_core::schema::{CounterDef, FieldDef, FieldType, IndexSchema};

use self::analysis::Analysis;

mod analysis;

/// Something in the source mapping that the Wagon schema does not carry.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Unsupported {
    /// The field's path in the source mapping, dotted for nested objects.
    pub field: String,
    /// The OpenSearch type, where there was one.
    pub source_type: String,
    /// Why it could not be translated, in words an operator can act on.
    pub reason: String,
}

/// The result of translating a mapping: a schema, and what it leaves behind.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Translation {
    pub schema: IndexSchema,
    /// Fields that could not be represented at all. These will not be searchable.
    pub unsupported: Vec<Unsupported>,
    /// Fields that were translated, but not exactly. Each says what differs.
    pub approximations: Vec<Unsupported>,
}

impl Translation {
    /// Whether everything in the source mapping came across exactly.
    pub fn is_exact(&self) -> bool {
        self.unsupported.is_empty() && self.approximations.is_empty()
    }
}

/// Translate a mapping body into a Wagon schema.
///
/// `body` is what `GET /<index>/_mapping` returns, either the whole response
/// (`{"my-index": {"mappings": {...}}}`) or the `mappings` object alone. `name` is
/// the Wagon index to create; `id_field` names the field holding the document id,
/// since OpenSearch keeps `_id` outside the mapping and Wagon does not.
pub fn translate(name: &str, id_field: &str, body: &Value) -> Result<Translation, String> {
    let mappings = locate_mappings(body)?;
    let properties = mappings
        .get("properties")
        .and_then(Value::as_object)
        .ok_or_else(|| "mapping has no `properties` object".to_string())?;

    let analysis = analysis::from_settings(body);
    let mut fields = Vec::new();
    let mut unsupported = Vec::new();
    let mut approximations = Vec::new();

    let settings = body.get("settings").map(index_settings);
    if let Some(similarity) = settings.as_ref().and_then(|s| {
        s.get("similarity")
            .or_else(|| s.get("index")?.get("similarity"))
    }) {
        approximations.push(Unsupported {
            field: "settings.index.similarity".into(),
            source_type: similarity.to_string(),
            reason: SIMILARITY_IS_FIXED.into(),
        });
    }

    for (key, spec) in properties {
        walk(
            key,
            spec,
            &analysis,
            &mut fields,
            &mut unsupported,
            &mut approximations,
        );
    }

    // Every other field is allowed to hold an array, because an OpenSearch mapping
    // never says it does not. The id field is the exception: Wagon requires it to be
    // single-valued, and a document with two ids has no meaning anyway.
    if let Some(f) = fields.iter_mut().find(|f| f.name == id_field) {
        f.multi = false;
        f.indexed = true;
        f.fast = true;
    }

    // Wagon needs an id field and OpenSearch does not carry `_id` in the mapping, so
    // if the named one was not in the properties it is added as a plain keyword.
    if !fields.iter().any(|f| f.name == id_field) {
        fields.push(FieldDef {
            name: id_field.to_string(),
            ftype: FieldType::Keyword { lowercase: false },
            stored: true,
            indexed: true,
            fast: true,
            multi: false,
        });
    }

    fields.sort_by(|a, b| a.name.cmp(&b.name));

    let (shards, routing_field) = routing_from_settings(body);

    Ok(Translation {
        schema: IndexSchema {
            streaming: None,
            analyzers: analysis.analyzers,
            name: name.to_string(),
            id_field: id_field.to_string(),
            commit_interval_ms: 1000,
            fields,
            counters: Vec::<CounterDef>::new(),
            shards,
            routing_field,
            // An OpenSearch mapping says how many shards, never which machine
            // holds them -- that is its cluster's business, not the mapping's.
            // So a translated index is local, and spreading it across nodes is
            // a separate, deliberate decision.
            shard_nodes: None,
            placement_version: 0,
        },
        unsupported,
        approximations,
    })
}

/// Index settings as one tree, whichever way they were spelled.
///
/// OpenSearch takes `number_of_shards`, `index.number_of_shards` and
/// `index: { number_of_shards }` for the same setting, and a dotted key at any
/// depth. Reading one spelling and not another is silent: the index is created,
/// with the default.
#[must_use]
pub fn index_settings(settings: &Value) -> Value {
    let mut root = Value::Object(serde_json::Map::new());
    spread(settings, &mut root);
    let Value::Object(mut tree) = root else {
        unreachable!("spread keeps the root an object")
    };
    if let Some(index) = tree.remove("index") {
        let mut merged = Value::Object(tree);
        merge(&mut merged, index);
        return merged;
    }
    Value::Object(tree)
}

/// Copy `from` into `into`, giving each part of a dotted key its own level.
fn spread(from: &Value, into: &mut Value) {
    let Some(entries) = from.as_object() else {
        return;
    };
    for (key, value) in entries {
        let mut nested = if value.is_object() {
            let mut inner = Value::Object(serde_json::Map::new());
            spread(value, &mut inner);
            inner
        } else {
            value.clone()
        };
        for part in key.rsplit('.') {
            let mut level = serde_json::Map::new();
            level.insert(part.to_string(), nested);
            nested = Value::Object(level);
        }
        merge(into, nested);
    }
}

/// Lay `over` on `base`: objects are merged key by key, and anything else in
/// `over` replaces what was there.
pub fn merge(base: &mut Value, over: Value) {
    match (base, over) {
        (Value::Object(base), Value::Object(over)) => {
            for (key, value) in over {
                match base.get_mut(&key) {
                    Some(existing) => merge(existing, value),
                    None => {
                        base.insert(key, value);
                    }
                }
            }
        }
        (base, over) => *base = over,
    }
}

/// `number_of_shards` out of an OpenSearch create-index body, and the field a
/// `_routing` path names if one is set.
///
/// A mapping arrives with the settings that were used to create the index, and
/// the shard count there is a real decision someone made about their data, not
/// a detail to drop on the floor. [`index_settings`] reads whichever spelling it
/// came in.
///
/// `number_of_replicas` is deliberately not read: a Wagon replica is a whole
/// copy of the index, configured by how many nodes follow the log, so the
/// number in an OpenSearch mapping would not mean the same thing.
fn routing_from_settings(body: &Value) -> (usize, Option<String>) {
    let settings = body.get("settings").map(index_settings);
    let shards = settings
        .as_ref()
        .and_then(|s| s.get("number_of_shards"))
        // OpenSearch writes this as a string at least as often as a number.
        .and_then(|v| {
            v.as_u64()
                .or_else(|| v.as_str().and_then(|t| t.parse::<u64>().ok()))
        })
        .and_then(|n| usize::try_from(n).ok())
        .filter(|n| *n >= 1)
        .unwrap_or(1);

    // `_routing: { required: true }` says every document must carry a routing
    // value, but not which field holds it -- in OpenSearch the value travels in
    // the query string, not the document. Wagon reads it from a field, so there
    // is nothing here to map and routing falls back to the id.
    (shards, None)
}

fn locate_mappings(body: &Value) -> Result<&serde_json::Map<String, Value>, String> {
    if let Some(m) = body.get("mappings").and_then(Value::as_object) {
        return Ok(m);
    }
    // The whole `_mapping` response: one key per index.
    if let Some(obj) = body.as_object() {
        if obj.len() == 1 {
            if let Some(m) = obj
                .values()
                .next()
                .and_then(|v| v.get("mappings"))
                .and_then(Value::as_object)
            {
                return Ok(m);
            }
        }
        if obj.contains_key("properties") {
            return Ok(obj);
        }
    }
    Err("could not find a `mappings` object in the body".to_string())
}

const SIMILARITY_IS_FIXED: &str =
    "text is scored with BM25 at k1 = 1.2 and b = 0.75, and nothing changes that per index or \
     per field. The same documents match; their order may differ";

/// What a field's mapping says that is not carried over, and what follows.
///
/// Everything a mapping may hold is either read by [`walk`], listed as making
/// no difference to an answer, or reported. A setting dropped in silence shows
/// up later, as documents that a query should have found.
fn unread_settings(path: &str, spec: &Value, approximations: &mut Vec<Unsupported>) {
    const READ: &[&str] = &[
        "type",
        "properties",
        "fields",
        "index",
        "doc_values",
        "analyzer",
        "search_analyzer",
        "format",
        "dims",
        "dimension",
        "index_options",
    ];
    // How something is held or how long building it takes, or a limit that
    // Wagon does not have.
    const NO_DIFFERENCE: &[&str] = &[
        "store",
        "norms",
        "fielddata",
        "fielddata_frequency_filter",
        "eager_global_ordinals",
        "term_vector",
        "index_prefixes",
        "index_phrases",
        "position_increment_gap",
        "max_shingle_size",
        "meta",
        "ignore_above",
        "scaling_factor",
        "split_queries_on_whitespace",
        "enabled",
        "dynamic",
        "locale",
    ];
    let Some(obj) = spec.as_object() else {
        return;
    };
    let is_vector = matches!(
        spec.get("type").and_then(Value::as_str),
        Some("dense_vector" | "knn_vector")
    );
    for (key, value) in obj {
        if READ.contains(&key.as_str()) || NO_DIFFERENCE.contains(&key.as_str()) {
            continue;
        }
        let reason = match key.as_str() {
            "similarity" if is_vector => continue,
            "similarity" => SIMILARITY_IS_FIXED.to_string(),
            // The defaults, spelled out.
            "coerce" if value.as_bool() == Some(true) => continue,
            "ignore_malformed" if value.as_bool() == Some(false) => continue,
            "null_value" if value.is_null() => continue,
            "copy_to" => format!(
                "nothing is copied, so a query on the target does not find what is in `{path}`. \
                 Search the fields together with a `multi_match` of type `cross_fields`, or send \
                 the target's value in the document"
            ),
            "normalizer" => "values are indexed as they are sent, so a query has to match their \
                             case. Change them before sending, or use a `text` field"
                .to_string(),
            "null_value" => format!(
                "a null is not indexed as {value}, so a query for {value} does not find the \
                 documents that have none"
            ),
            _ => format!("`{key}` is not read, and has no effect here"),
        };
        approximations.push(Unsupported {
            field: path.to_string(),
            source_type: format!("`{key}`: {value}"),
            reason,
        });
    }
}

fn walk(
    path: &str,
    spec: &Value,
    analysis: &Analysis,
    fields: &mut Vec<FieldDef>,
    unsupported: &mut Vec<Unsupported>,
    approximations: &mut Vec<Unsupported>,
) {
    // An `object` has properties and no type of its own. Wagon's schema is flat, so
    // its leaves become dotted names -- which is also how OpenSearch addresses them
    // in queries, so existing query field names keep working.
    if let Some(props) = spec.get("properties").and_then(Value::as_object) {
        if spec.get("type").and_then(Value::as_str) == Some("nested") {
            unsupported.push(Unsupported {
                field: path.to_string(),
                source_type: "nested".into(),
                reason: "nested documents are queried independently of their parent; \
                         Wagon has no equivalent, and flattening would silently change \
                         which documents match"
                    .into(),
            });
            return;
        }
        for (key, child) in props {
            walk(
                &format!("{path}.{key}"),
                child,
                analysis,
                fields,
                unsupported,
                approximations,
            );
        }
        return;
    }

    // Multi-fields: one value indexed several ways, which is how an analysed
    // view and a sortable view of the same text live side by side. Wagon's schema
    // is flat, so each becomes a field named `parent.sub` -- which is also how
    // OpenSearch addresses them in queries, so a query naming `title.analyzed`
    // keeps working untouched.
    //
    // Each is walked as a field in its own right, so a subfield gets exactly the
    // same type translation, and the same reporting, as a top-level field.
    // OpenSearch fills them from the parent's value automatically; so does the
    // Elasticsearch layer on the way in, which is what makes them more than
    // empty columns.
    if let Some(subs) = spec.get("fields").and_then(Value::as_object) {
        for (sub, sub_spec) in subs {
            let name = format!("{path}.{sub}");
            let before = fields.len();
            walk(
                &name,
                sub_spec,
                analysis,
                fields,
                unsupported,
                approximations,
            );
            // Only report one that actually became a field; a subfield of a type
            // Wagon cannot represent has already been reported as unsupported.
            if fields.len() > before {
                approximations.push(Unsupported {
                    field: name.clone(),
                    source_type: format!("multi-field of `{path}`"),
                    reason: format!(
                        "Wagon has no multi-fields, so this is a separate field. \
                         Documents written through the Elasticsearch API get it \
                         filled from `{path}` automatically; a document written \
                         through Wagon's own API must carry `{name}` itself, and \
                         if it does not, sorting or aggregating on it returns \
                         nothing rather than failing"
                    ),
                });
            }
        }
    }

    let Some(ty) = spec.get("type").and_then(Value::as_str) else {
        unsupported.push(Unsupported {
            field: path.to_string(),
            source_type: "(none)".into(),
            reason: "no `type` and no `properties`: nothing to translate".into(),
        });
        return;
    };

    unread_settings(path, spec, approximations);

    let indexed = spec.get("index").and_then(Value::as_bool).unwrap_or(true);
    // `doc_values` is what makes a field sortable and aggregatable in OpenSearch;
    // `fast` is the same idea in Wagon.
    let fast = spec
        .get("doc_values")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    let stored = true;

    let field_type = match ty {
        "keyword" | "constant_keyword" => {
            if ty == "constant_keyword" {
                approximations.push(Unsupported {
                    field: path.to_string(),
                    source_type: ty.into(),
                    reason: "translated as a plain keyword; Wagon stores the value per \
                             document instead of once for the index"
                        .into(),
                });
            }
            Some(FieldType::Keyword { lowercase: false })
        }
        "text" | "match_only_text" | "search_as_you_type" => {
            // An analyzer defined under the name `default` is what every field
            // naming none gets.
            let fallback =
                if analysis.defines("default") || analysis.refused.contains_key("default") {
                    "default"
                } else {
                    "standard"
                };
            let named = spec
                .get("analyzer")
                .and_then(Value::as_str)
                .unwrap_or(fallback);
            // A language analyzer -- `english`, `french` -- is registered here
            // under the same name Elasticsearch uses, so the mapping carries
            // over instead of being flattened to `standard`.
            let own = analysis.defines(named);
            let known = own
                || named == "standard"
                || wagon_analysis::STEMMING_ANALYZERS
                    .iter()
                    .any(|(n, _)| *n == named);
            let analyzer = if known { named } else { "standard" };
            if let Some(why) = analysis.refused.get(named) {
                approximations.push(Unsupported {
                    field: path.to_string(),
                    source_type: format!("text, analyzer `{named}`"),
                    reason: format!(
                        "the `{named}` analyzer in `settings.analysis` was not carried \
                         over: {why}. `{analyzer}` is used, so tokenisation will differ"
                    ),
                });
            } else if !known {
                approximations.push(Unsupported {
                    field: path.to_string(),
                    source_type: format!("text, analyzer `{named}`"),
                    reason: format!(
                        "the `{named}` analyzer has no Wagon equivalent registered; \
                         `standard` is used, so tokenisation will differ. Register a \
                         matching analyzer before loading documents if this matters"
                    ),
                });
            } else if !own && named != "standard" {
                approximations.push(Unsupported {
                    field: path.to_string(),
                    source_type: format!("text, analyzer `{named}`"),
                    reason: format!(
                        "`{named}` stems with the same Snowball algorithm Elasticsearch \
                         uses, but Wagon does not remove stop words and Elasticsearch's \
                         `{named}` analyzer does. Matching is the same; scores differ, \
                         because a stop word is a term here and is not there. To \
                         drop them, define an analyzer in `settings.analysis` with \
                         `\"type\": \"{named}\"` and `\"stopwords\": \"_{named}_\"`"
                    ),
                });
            }
            if let Some(searching) = spec
                .get("search_analyzer")
                .and_then(Value::as_str)
                .filter(|s| *s != named)
            {
                approximations.push(Unsupported {
                    field: path.to_string(),
                    source_type: format!("text, search_analyzer `{searching}`"),
                    reason: format!(
                        "a field here has one analyzer, so queries are analysed with \
                         `{analyzer}` as well. Synonyms do not need a second one: they \
                         are applied to queries and never written to the index"
                    ),
                });
            }
            Some(FieldType::Text {
                analyzer: analyzer.into(),
                // OpenSearch's `search_as_you_type` indexes shingles and an
                // edge-ngram field beside the text. Wagon has the same thing
                // behind a flag, so the mapping carries straight over rather
                // than the field being dropped.
                search_as_you_type: ty == "search_as_you_type",
                positions: true,
            })
        }
        // Elasticsearch calls it `dense_vector`; OpenSearch calls the same
        // thing `knn_vector` and puts the length in `dimension`. Both are
        // taken, because a mapping exported from either should load here.
        "dense_vector" | "knn_vector" => {
            let dims = spec
                .get("dims")
                .or_else(|| spec.get("dimension"))
                .and_then(Value::as_u64);
            if dims.is_none() {
                unsupported.push(Unsupported {
                    field: path.to_string(),
                    source_type: ty.into(),
                    reason: "a vector field must say how many dimensions it holds \
                             (`dims`), and this one does not"
                        .into(),
                });
            }
            let similarity = spec
                .get("similarity")
                .and_then(Value::as_str)
                .unwrap_or("cosine");
            let similarity = match similarity {
                "cosine" => wagon_core::schema::Similarity::Cosine,
                "dot_product" => wagon_core::schema::Similarity::DotProduct,
                "l2_norm" | "euclidean" => wagon_core::schema::Similarity::L2,
                other => {
                    approximations.push(Unsupported {
                        field: path.to_string(),
                        source_type: format!("{ty}, similarity `{other}`"),
                        reason: format!(
                            "`{other}` has no Wagon equivalent; cosine is used, so \
                             scores will differ"
                        ),
                    });
                    wagon_core::schema::Similarity::Cosine
                }
            };
            if spec.get("index_options").is_some() {
                approximations.push(Unsupported {
                    field: path.to_string(),
                    source_type: ty.into(),
                    reason: "`index_options` tunes an approximate index (HNSW). Wagon \
                             searches exhaustively, so every neighbour is the true \
                             nearest and there is nothing to tune"
                        .into(),
                });
            }
            dims.map(|d| FieldType::DenseVector {
                dims: d as usize,
                similarity,
            })
        }
        "long" | "integer" | "short" | "byte" | "integer_range" => {
            if ty == "integer_range" {
                unsupported.push(Unsupported {
                    field: path.to_string(),
                    source_type: ty.into(),
                    reason: "range fields hold an interval per document; Wagon holds a \
                             single value"
                        .into(),
                });
                None
            } else {
                Some(FieldType::I64)
            }
        }
        "unsigned_long" => Some(FieldType::U64),
        "double" | "float" | "half_float" | "scaled_float" => Some(FieldType::F64),
        "boolean" => Some(FieldType::Bool),
        "date" | "date_nanos" => {
            if ty == "date_nanos" {
                approximations.push(Unsupported {
                    field: path.to_string(),
                    source_type: ty.into(),
                    reason: "Wagon dates are epoch milliseconds; sub-millisecond \
                             precision is lost"
                        .into(),
                });
            }
            // Always reported, whatever the mapping's format: Wagon takes epoch
            // milliseconds and nothing else, while OpenSearch returns dates in
            // whatever form they were indexed -- ISO 8601 by default. Every date
            // field therefore needs converting on the way across, and finding that
            // out from a rejected bulk load halfway through a migration is worse
            // than reading it here.
            let fmt = spec
                .get("format")
                .and_then(Value::as_str)
                .unwrap_or("strict_date_optional_time||epoch_millis");
            approximations.push(Unsupported {
                field: path.to_string(),
                source_type: format!("date, format `{fmt}`"),
                reason: "stored as epoch milliseconds. An ISO 8601 string is \
                         accepted on the way in and converted, so documents do \
                         not have to be rewritten, but it is what comes back out: \
                         a client that compares the returned value to the string \
                         it sent will not match"
                    .into(),
            });
            Some(FieldType::Date)
        }
        "object" | "flattened" => Some(FieldType::Json),
        // A rank feature is a number used to rank, which is a fast float field
        // and nothing more exotic. OpenSearch hides the number behind a field
        // type so it can store it compactly and apply a saturation curve at
        // query time; Wagon applies the same curve in an expression, where it is
        // visible and adjustable. The value crosses unchanged.
        "rank_feature" => {
            approximations.push(Unsupported {
                field: path.to_string(),
                source_type: "rank_feature".into(),
                reason: format!(
                    "stored as a fast number. A `rank_feature` query on `{path}` is \
                     translated to the matching saturation, log or sigmoid \
                     expression, but it must name which -- OpenSearch's default \
                     pivot is derived from the indexed data and cannot be \
                     reproduced"
                ),
            });
            Some(FieldType::F64)
        }
        // `rank_features` is a map of name to number, which has no Wagon shape:
        // the names are data, and Wagon fields are declared. Saying so beats
        // flattening it into fields that the query side would not find.
        "rank_features" => {
            unsupported.push(Unsupported {
                field: path.to_string(),
                source_type: "rank_features".into(),
                reason: "a `rank_features` map holds its feature names as data, and \
                         Wagon fields are declared in the schema. Give each feature \
                         its own numeric field"
                    .into(),
            });
            None
        }
        other => {
            unsupported.push(Unsupported {
                field: path.to_string(),
                source_type: other.into(),
                reason: format!("Wagon has no `{other}` field type"),
            });
            None
        }
    };

    if let Some(ftype) = field_type {
        let is_json = matches!(ftype, FieldType::Json);
        // Analysed text is never a fast field. Wagon refuses it outright, because
        // sorting or aggregating on it would rank by an arbitrary token, and
        // OpenSearch agrees by not giving `text` doc values either -- which is why
        // a `.keyword` subfield is the usual way to sort on an analysed field.
        let is_text = matches!(ftype, FieldType::Text { .. });
        fields.push(FieldDef {
            name: path.to_string(),
            ftype,
            stored,
            indexed: indexed && !is_json,
            fast: fast && !is_json && !is_text,
            // OpenSearch lets any field hold an array, and never says so in the
            // mapping. Allowing many values is the safe reading: a single-valued
            // field loaded into a multi-valued one behaves the same, where the
            // reverse would reject documents the source cluster accepted.
            multi: !is_json,
        });
    }
}

#[cfg(test)]
mod date_note_tests {
    use super::*;
    use serde_json::json;

    /// The note on a date field used to say an ISO 8601 string "will be
    /// rejected". It is not: `wagon-es`'s coercion turns one into epoch
    /// milliseconds, and `an_iso_date_becomes_epoch_milliseconds` has
    /// asserted so for as long as that code has existed. A migrator reading
    /// the old note would have converted every date in their corpus for
    /// nothing. This pins the wording to the behaviour.
    #[test]
    fn the_date_note_does_not_claim_iso_is_rejected() {
        let t = translate(
            "i",
            "id",
            &json!({"mappings": {"properties": {"at": {"type": "date"}}}}),
        )
        .expect("translates");
        let note = t
            .approximations
            .iter()
            .find(|u| u.field == "at")
            .expect("a date field is noted");
        assert!(
            !note.reason.contains("rejected"),
            "the note still says an ISO string is rejected: {}",
            note.reason
        );
        assert!(
            note.reason.contains("accepted"),
            "the note should say an ISO string is accepted: {}",
            note.reason
        );
    }
}

#[cfg(test)]
mod tests;
