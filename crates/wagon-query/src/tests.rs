//! In-crate tests over a small fixture corpus, built through the real
//! `wagon-index` so the physical layout under test is the one production writes.

use std::collections::BTreeMap;
use std::sync::Arc;

use tantivy::collector::TopDocs;
use tantivy::query::Query as TQuery;
use wagon_core::event::CounterOp;
use wagon_core::query::{FieldBoost, Fuzziness, Query, ScoreMode};
use wagon_core::schema::{CounterDef, CounterType, FieldDef, FieldType, IndexSchema};
use wagon_core::store::CounterStore;
use wagon_core::{Document, Value, WagonError};
use wagon_counters::MemCounterStore;
use wagon_index::{IndexOptions, IndexReader, WagonIndex};

use crate::ctx::{Counters, QueryCtx};

// ---------------------------------------------------------------- fixture ----

fn field(name: &str, ftype: FieldType, fast: bool) -> FieldDef {
    FieldDef {
        name: name.to_string(),
        ftype,
        stored: true,
        indexed: true,
        fast,
        multi: false,
    }
}

fn text(analyzer: &str, sayt: bool) -> FieldType {
    FieldType::Text {
        analyzer: analyzer.to_string(),
        search_as_you_type: sayt,
        positions: true,
    }
}

fn wagon_schema() -> IndexSchema {
    IndexSchema {
        streaming: None,
        analyzers: Vec::new(),
        name: "fixture".into(),
        id_field: "id".into(),
        fields: vec![
            field("id", FieldType::Keyword { lowercase: false }, true),
            field("title", text(wagon_analysis::STANDARD, false), false),
            FieldDef {
                name: "nopos".into(),
                ftype: FieldType::Text {
                    analyzer: wagon_analysis::STANDARD.into(),
                    search_as_you_type: false,
                    positions: false,
                },
                stored: true,
                indexed: true,
                fast: false,
                multi: false,
            },
            field("sayt", text(wagon_analysis::STANDARD, true), false),
            field("tag", FieldType::Keyword { lowercase: true }, true),
            field("sku", FieldType::Keyword { lowercase: false }, false),
            field("num", FieldType::I64, true),
            // Two dimensions, so the right answer can be worked out by hand.
            field(
                "vec",
                FieldType::DenseVector {
                    dims: 2,
                    similarity: wagon_core::schema::Similarity::Cosine,
                },
                true,
            ),
            // Declared multi-valued, but every document puts one number in it.
            // This is the shape a translated Elasticsearch mapping always takes,
            // because a mapping never says a field holds only one value.
            FieldDef {
                name: "scores".to_string(),
                ftype: FieldType::I64,
                stored: true,
                indexed: true,
                fast: true,
                multi: true,
            },
            FieldDef {
                name: "many".to_string(),
                ftype: FieldType::I64,
                stored: true,
                indexed: true,
                fast: true,
                multi: true,
            },
            field("price", FieldType::F64, true),
            field("when", FieldType::Date, true),
            field("flag", FieldType::Bool, true),
            field("opt", FieldType::I64, true),
        ],
        counters: vec![
            CounterDef {
                name: "likes".into(),
                ctype: CounterType::I64,
                default: Some(0.0),
            },
            CounterDef {
                name: "rate".into(),
                ctype: CounterType::F64,
                default: None,
            },
        ],
        commit_interval_ms: 1000,
        shards: 1,
        routing_field: None,
        shard_nodes: None,
        placement_version: 0,
    }
}

struct Row {
    id: &'static str,
    title: &'static str,
    sayt: &'static str,
    tag: &'static str,
    sku: &'static str,
    num: i64,
    price: f64,
    when: i64,
    flag: bool,
    opt: Option<i64>,
    likes: f64,
}

const ROWS: &[Row] = &[
    Row {
        id: "1",
        title: "the quick brown fox",
        sayt: "the quick brown fox jumps",
        tag: "Alpha",
        sku: "123",
        num: 10,
        price: 1.5,
        when: 1_000,
        flag: true,
        opt: Some(5),
        likes: 3.0,
    },
    Row {
        id: "2",
        title: "quick brown dogs",
        sayt: "quick brown dogs",
        tag: "Beta",
        sku: "456",
        num: 20,
        price: 2.5,
        when: 2_000,
        flag: false,
        opt: None,
        likes: 12.0,
    },
    Row {
        id: "3",
        title: "lazy dog sleeping",
        sayt: "lazy dog sleeping now",
        tag: "Gamma",
        sku: "789",
        num: 30,
        price: 3.5,
        when: 3_000,
        flag: true,
        opt: Some(7),
        likes: 0.0,
    },
    Row {
        id: "4",
        title: "booking a quick flight",
        sayt: "booking a quick flight",
        tag: "alpha",
        sku: "123",
        num: 40,
        price: 4.5,
        when: 4_000,
        flag: false,
        opt: Some(9),
        likes: 7.0,
    },
    Row {
        id: "5",
        title: "book",
        sayt: "book",
        tag: "Delta",
        sku: "999",
        num: 50,
        price: 5.5,
        when: 5_000,
        flag: true,
        opt: None,
        likes: 25.0,
    },
    Row {
        id: "6",
        title: "bookkeepings ledger",
        sayt: "bookkeepings ledger supercalifragilisticexpialidocious",
        tag: "Epsilon",
        sku: "1000",
        num: 60,
        price: 6.5,
        when: 6_000,
        flag: false,
        opt: Some(11),
        likes: 1.0,
    },
];

struct Fixture {
    _dir: tempfile::TempDir,
    _index: WagonIndex,
    reader: IndexReader,
    ctx: QueryCtx,
}

fn fixture() -> Fixture {
    fixture_with(|ctx| ctx)
}

fn fixture_with(tune: impl FnOnce(QueryCtx) -> QueryCtx) -> Fixture {
    let dir = tempfile::tempdir().expect("tempdir");
    let schema = wagon_schema();
    let index = WagonIndex::open_with(
        dir.path(),
        schema.clone(),
        IndexOptions {
            background_commit: false,
            ..Default::default()
        },
    )
    .expect("open index");

    let counters = MemCounterStore::from_schema(&schema).expect("counter store");
    for row in ROWS {
        let mut doc = Document::new(row.id)
            .with("title", Value::Str(row.title.into()))
            .with("nopos", Value::Str(row.title.into()))
            .with("sayt", Value::Str(row.sayt.into()))
            .with("tag", Value::Str(row.tag.into()))
            .with("sku", Value::Str(row.sku.into()))
            .with("num", Value::I64(row.num))
            // Rotating away from [1, 0] as `num` grows, so the nearest
            // neighbours of [1, 0] are the lowest `num`s, in order.
            //
            // The multiplier keeps every angle inside a quarter turn. An
            // earlier version used 0.12, which took `num: 60` past pi and
            // made the cosine rise again -- the ranking was right and the
            // fixture's premise was wrong, which cost three failing tests to
            // notice.
            .with(
                "vec",
                Value::Arr(vec![
                    Value::F64((row.num as f64 * 0.01).cos()),
                    Value::F64((row.num as f64 * 0.01).sin()),
                ]),
            )
            .with("scores", Value::I64(row.num))
            .with(
                "many",
                Value::Arr(vec![Value::I64(row.num), Value::I64(row.num * 2)]),
            )
            .with("price", Value::F64(row.price))
            .with("when", Value::Date(row.when))
            .with("flag", Value::Bool(row.flag));
        if let Some(v) = row.opt {
            doc = doc.with("opt", Value::I64(v));
        }
        index.index_doc(&doc).expect("index doc");
        counters
            .apply(
                &row.id.to_string(),
                &[CounterOp::Set {
                    name: "likes".into(),
                    value: row.likes,
                }],
            )
            .expect("counters");
    }
    index.commit().expect("commit");

    let reader = index.reader();
    let mut params = BTreeMap::new();
    params.insert("w".to_string(), Value::F64(10.0));
    let ctx = QueryCtx::new(
        Arc::new(schema),
        reader.fields().clone(),
        wagon_index::default_tokenizers(),
    )
    .with_params(Arc::new(params))
    .with_counters(Counters::Snapshot(counters.snapshot()))
    .with_now_ms(1_700_000_000_000);

    Fixture {
        _dir: dir,
        _index: index,
        reader,
        ctx: tune(ctx),
    }
}

impl Fixture {
    fn compile(&self, query: &Query) -> wagon_core::Result<Box<dyn TQuery>> {
        crate::compile(query, &self.ctx)
    }

    /// Matching ids, sorted, so assertions do not depend on score order.
    fn ids(&self, query: &Query) -> Vec<String> {
        let compiled = self
            .compile(query)
            .unwrap_or_else(|e| panic!("{query:?}: {e}"));
        let mut ids: Vec<String> = self.hits(&compiled).into_iter().map(|(id, _)| id).collect();
        ids.sort();
        ids
    }

    /// Matching `(id, score)` pairs, in score order.
    fn hits(&self, compiled: &dyn TQuery) -> Vec<(String, f32)> {
        let searcher = self.reader.searcher();
        let top = searcher
            .search(
                compiled,
                &TopDocs::with_limit(ROWS.len() + 1).order_by_score(),
            )
            .expect("search");
        top.into_iter()
            .map(|(score, address)| {
                let doc = self.reader.document_at(address).expect("stored doc");
                (doc.id, score)
            })
            .collect()
    }

    /// As `scored`, but hands back a compile error instead of panicking on
    /// one: a query that must be refused is a result, not a broken test.
    fn try_scored(&self, query: &Query) -> wagon_core::Result<Vec<(String, f32)>> {
        Ok(self.hits(&self.compile(query)?))
    }

    fn scored(&self, query: &Query) -> Vec<(String, f32)> {
        let compiled = self
            .compile(query)
            .unwrap_or_else(|e| panic!("{query:?}: {e}"));
        self.hits(&compiled)
    }

    fn score_of(&self, query: &Query, id: &str) -> f32 {
        self.scored(query)
            .into_iter()
            .find(|(hit, _)| hit == id)
            .unwrap_or_else(|| panic!("{id} did not match"))
            .1
    }
}

fn ids(list: &[&str]) -> Vec<String> {
    list.iter().map(|s| s.to_string()).collect()
}

fn term(field: &str, value: Value) -> Query {
    Query::Term {
        field: field.into(),
        value,
        case_insensitive: false,
    }
}

fn bool_query(
    must: Vec<Query>,
    should: Vec<Query>,
    filter: Vec<Query>,
    must_not: Vec<Query>,
    msm: Option<i32>,
) -> Query {
    Query::Bool {
        must,
        should,
        filter,
        must_not,
        minimum_should_match: msm,
    }
}

fn matching(field: &str, text: &str) -> Query {
    Query::Match {
        field: field.into(),
        text: text.into(),
        operator: None,
        fuzziness: None,
        boost: None,
        minimum_should_match: None,
        options: Default::default(),
    }
}

// ------------------------------------------------------------ basic shapes ----

#[test]
fn match_all_and_match_none() {
    let f = fixture();
    assert_eq!(f.ids(&Query::MatchAll).len(), ROWS.len());
    assert!(f.ids(&Query::MatchNone).is_empty());
}

#[test]
fn term_on_every_scalar_type() {
    let f = fixture();
    assert_eq!(f.ids(&term("id", Value::Str("3".into()))), ids(&["3"]));
    assert_eq!(f.ids(&term("tag", Value::Str("Beta".into()))), ids(&["2"]));
    assert_eq!(f.ids(&term("num", Value::I64(30))), ids(&["3"]));
    assert_eq!(f.ids(&term("price", Value::F64(4.5))), ids(&["4"]));
    assert_eq!(
        f.ids(&term("flag", Value::Bool(true))),
        ids(&["1", "3", "5"])
    );
    assert_eq!(f.ids(&term("when", Value::Date(3_000))), ids(&["3"]));
}

#[test]
fn integer_coerces_to_keyword() {
    let f = fixture();
    // `sku` is a keyword field holding "123". A caller that sends the JSON
    // number 123 must still match it.
    assert_eq!(f.ids(&term("sku", Value::I64(123))), ids(&["1", "4"]));
    assert_eq!(f.ids(&term("sku", Value::U64(999))), ids(&["5"]));
    // ...and the reverse: a string offered to an i64 field is parsed.
    assert_eq!(f.ids(&term("num", Value::Str("30".into()))), ids(&["3"]));
    assert_eq!(
        f.ids(&Query::Terms {
            field: "sku".into(),
            values: vec![Value::I64(123), Value::I64(1000)],
        }),
        ids(&["1", "4", "6"])
    );
}

#[test]
fn uncoercible_values_are_query_errors() {
    let f = fixture();
    for query in [
        term("num", Value::Str("not a number".into())),
        term("sku", Value::Null),
        term("nope", Value::I64(1)),
        term("sku", Value::Arr(vec![Value::I64(1)])),
    ] {
        assert!(
            matches!(f.compile(&query), Err(WagonError::Query(_))),
            "{query:?} should be a query error"
        );
    }
}

#[test]
fn empty_terms_matches_nothing() {
    let f = fixture();
    assert!(f
        .ids(&Query::Terms {
            field: "sku".into(),
            values: vec![]
        })
        .is_empty());
    // And it is the *empty list* that does it, not the field.
    assert_eq!(
        f.ids(&Query::Terms {
            field: "sku".into(),
            values: vec![Value::Str("789".into())]
        }),
        ids(&["3"])
    );
}

#[test]
fn large_terms_list_uses_the_roaring_bitmap_path() {
    let f = fixture();
    let mut values: Vec<Value> = (0..crate::TERMS_BITMAP_THRESHOLD as i64 + 10)
        .map(|i| Value::Str(format!("filler-{i}")))
        .collect();
    values.push(Value::Str("123".into()));
    values.push(Value::I64(999));
    assert!(values.len() > crate::TERMS_BITMAP_THRESHOLD);

    let query = Query::Terms {
        field: "sku".into(),
        values,
    };
    let compiled = f.compile(&query).expect("compiles");
    assert!(
        compiled.as_ref().is::<crate::TermsBitmapQuery>(),
        "a list past the threshold should compile to a bitmap filter"
    );
    let mut matched: Vec<String> = f.hits(&compiled).into_iter().map(|(id, _)| id).collect();
    matched.sort();
    assert_eq!(matched, ids(&["1", "4", "5"]));
    assert_eq!(compiled.count(f.reader.searcher()).expect("count"), 3);

    // Just under the threshold takes the boolean path and still agrees.
    let small = Query::Terms {
        field: "sku".into(),
        values: vec![Value::Str("123".into()), Value::I64(999)],
    };
    assert!(!f
        .compile(&small)
        .unwrap()
        .as_ref()
        .is::<crate::TermsBitmapQuery>());
    assert_eq!(f.ids(&small), ids(&["1", "4", "5"]));
}

#[test]
fn range_on_numbers_and_dates() {
    let f = fixture();
    assert_eq!(
        f.ids(&Query::Range {
            field: "num".into(),
            gte: Some(Value::I64(30)),
            gt: None,
            lte: None,
            lt: Some(Value::I64(60)),
        }),
        ids(&["3", "4", "5"])
    );
    assert_eq!(
        f.ids(&Query::Range {
            field: "price".into(),
            gte: None,
            gt: Some(Value::F64(4.5)),
            lte: None,
            lt: None,
        }),
        ids(&["5", "6"])
    );
    // Date bounds on whole seconds are exact; sub-second bounds are floored,
    // which is why the fixture uses whole seconds.
    assert_eq!(
        f.ids(&Query::Range {
            field: "when".into(),
            gte: Some(Value::Date(4_000)),
            gt: None,
            lte: Some(Value::Date(5_000)),
            lt: None,
        }),
        ids(&["4", "5"])
    );
}

#[test]
fn keyword_range_is_lexicographic() {
    let f = fixture();
    // "123" sorts after "1000" even though 123 < 1000 numerically, and "456"
    // sorts after "2". That is the documented behaviour, not a bug.
    assert_eq!(
        f.ids(&Query::Range {
            field: "sku".into(),
            gte: Some(Value::Str("1000".into())),
            gt: None,
            lte: None,
            lt: Some(Value::Str("2".into())),
        }),
        ids(&["1", "4", "6"])
    );
}

#[test]
fn range_needs_exactly_one_bound_per_side() {
    let f = fixture();
    for query in [
        Query::Range {
            field: "num".into(),
            gte: None,
            gt: None,
            lte: None,
            lt: None,
        },
        Query::Range {
            field: "num".into(),
            gte: Some(Value::I64(1)),
            gt: Some(Value::I64(2)),
            lte: None,
            lt: None,
        },
        Query::Range {
            field: "num".into(),
            gte: None,
            gt: None,
            lte: Some(Value::I64(1)),
            lt: Some(Value::I64(2)),
        },
    ] {
        assert!(
            matches!(f.compile(&query), Err(WagonError::Query(_))),
            "{query:?}"
        );
    }
}

#[test]
fn exists_reads_the_columnar_store() {
    let f = fixture();
    assert_eq!(
        f.ids(&Query::Exists {
            field: "opt".into()
        }),
        ids(&["1", "3", "4", "6"])
    );
    assert_eq!(
        f.ids(&Query::Exists {
            field: "num".into()
        })
        .len(),
        ROWS.len()
    );
    // `sku` is indexed but not fast: the term-dictionary fallback still answers.
    assert_eq!(
        f.ids(&Query::Exists {
            field: "sku".into()
        })
        .len(),
        ROWS.len()
    );
}

// ------------------------------------------------------------- text queries ----

#[test]
fn match_operator_and_versus_or() {
    let f = fixture();
    assert_eq!(
        f.ids(&matching("title", "quick lazy")),
        ids(&["1", "2", "3", "4"])
    );

    let and = Query::Match {
        field: "title".into(),
        text: "quick lazy".into(),
        operator: Some("and".into()),
        fuzziness: None,
        boost: None,
        minimum_should_match: None,
        options: Default::default(),
    };
    assert!(f.ids(&and).is_empty());

    let and_both = Query::Match {
        field: "title".into(),
        text: "quick brown".into(),
        operator: Some("AND".into()),
        fuzziness: None,
        boost: None,
        minimum_should_match: None,
        options: Default::default(),
    };
    assert_eq!(f.ids(&and_both), ids(&["1", "2"]));
}

#[test]
fn bad_operator_is_a_query_error() {
    let f = fixture();
    let err = f
        .compile(&Query::Match {
            field: "title".into(),
            text: "quick".into(),
            operator: Some("xor".into()),
            fuzziness: None,
            boost: None,
            minimum_should_match: None,
            options: Default::default(),
        })
        .unwrap_err();
    assert!(matches!(err, WagonError::Query(_)), "{err:?}");
}

#[test]
fn multi_match_combines_fields_with_and_without_a_tie_breaker() {
    let f = fixture();
    let fields = vec![
        FieldBoost {
            field: "title".into(),
            boost: 3.0,
        },
        FieldBoost {
            field: "tag".into(),
            boost: 1.0,
        },
    ];
    let should = Query::MultiMatch {
        fields: fields.clone(),
        text: "quick".into(),
        operator: None,
        fuzziness: None,
        tie_breaker: None,
        minimum_should_match: None,
        kind: Default::default(),
        slop: 0,
        options: Default::default(),
    };
    assert_eq!(f.ids(&should), ids(&["1", "2", "4"]));

    let dismax = Query::MultiMatch {
        fields,
        text: "quick".into(),
        operator: None,
        fuzziness: None,
        tie_breaker: Some(0.3),
        minimum_should_match: None,
        kind: Default::default(),
        slop: 0,
        options: Default::default(),
    };
    assert_eq!(f.ids(&dismax), ids(&["1", "2", "4"]));

    // A keyword field in the list matches its whole value, unanalysed.
    let keyword_side = Query::MultiMatch {
        fields: vec![
            FieldBoost {
                field: "title".into(),
                boost: 1.0,
            },
            FieldBoost {
                field: "tag".into(),
                boost: 1.0,
            },
        ],
        text: "alpha".into(),
        operator: None,
        fuzziness: None,
        tie_breaker: None,
        minimum_should_match: None,
        kind: Default::default(),
        slop: 0,
        options: Default::default(),
    };
    assert_eq!(f.ids(&keyword_side), ids(&["4"]));

    // The per-field boost is applied.
    let plain = Query::MultiMatch {
        fields: vec![FieldBoost {
            field: "title".into(),
            boost: 1.0,
        }],
        text: "quick".into(),
        operator: None,
        fuzziness: None,
        tie_breaker: None,
        minimum_should_match: None,
        kind: Default::default(),
        slop: 0,
        options: Default::default(),
    };
    let boosted = Query::MultiMatch {
        fields: vec![FieldBoost {
            field: "title".into(),
            boost: 4.0,
        }],
        text: "quick".into(),
        operator: None,
        fuzziness: None,
        tie_breaker: None,
        minimum_should_match: None,
        kind: Default::default(),
        slop: 0,
        options: Default::default(),
    };
    assert!((f.score_of(&boosted, "1") - f.score_of(&plain, "1") * 4.0).abs() < 1e-4);

    let bad = Query::MultiMatch {
        fields: vec![FieldBoost {
            field: "title".into(),
            boost: 1.0,
        }],
        text: "quick".into(),
        operator: None,
        fuzziness: None,
        tie_breaker: Some(5.0),
        minimum_should_match: None,
        kind: Default::default(),
        slop: 0,
        options: Default::default(),
    };
    // One field short-circuits before the tie-breaker check; two do not.
    let bad_two = match bad {
        Query::MultiMatch {
            text,
            operator,
            fuzziness,
            tie_breaker,
            ..
        } => Query::MultiMatch {
            fields: vec![
                FieldBoost {
                    field: "title".into(),
                    boost: 1.0,
                },
                FieldBoost {
                    field: "tag".into(),
                    boost: 1.0,
                },
            ],
            text,
            operator,
            fuzziness,
            tie_breaker,
            minimum_should_match: None,
            kind: Default::default(),
            slop: 0,
            options: Default::default(),
        },
        _ => unreachable!(),
    };
    assert!(matches!(f.compile(&bad_two), Err(WagonError::Query(_))));
}

#[test]
fn phrase_respects_order_and_slop() {
    let f = fixture();
    let exact = Query::Phrase {
        field: "title".into(),
        text: "quick brown".into(),
        slop: 0,
        boost: None,
        options: Default::default(),
    };
    assert_eq!(f.ids(&exact), ids(&["1", "2"]));

    let gapped = Query::Phrase {
        field: "title".into(),
        text: "quick fox".into(),
        slop: 0,
        boost: None,
        options: Default::default(),
    };
    assert!(f.ids(&gapped).is_empty());

    let slopped = Query::Phrase {
        field: "title".into(),
        text: "quick fox".into(),
        slop: 2,
        boost: None,
        options: Default::default(),
    };
    assert_eq!(f.ids(&slopped), ids(&["1"]));

    // A single token is a term, not a phrase.
    let single = Query::Phrase {
        field: "title".into(),
        text: "lazy".into(),
        slop: 0,
        boost: None,
        options: Default::default(),
    };
    assert_eq!(f.ids(&single), ids(&["3"]));

    // A keyword field is not analysed, so a phrase over one is an exact value
    // match rather than a phrase at all.
    let keyword = Query::Phrase {
        field: "tag".into(),
        text: "Alpha".into(),
        slop: 0,
        boost: None,
        options: Default::default(),
    };
    assert_eq!(f.ids(&keyword), ids(&["1"]));

    // A text field indexed without positions cannot answer a real phrase.
    let unpositioned = Query::Phrase {
        field: "nopos".into(),
        text: "quick brown".into(),
        slop: 0,
        boost: None,
        options: Default::default(),
    };
    assert!(matches!(
        f.compile(&unpositioned),
        Err(WagonError::Query(_))
    ));
    let unpositioned_prefix = Query::PhrasePrefix {
        field: "nopos".into(),
        text: "quick bro".into(),
        boost: None,
        options: Default::default(),
    };
    assert!(matches!(
        f.compile(&unpositioned_prefix),
        Err(WagonError::Query(_))
    ));
}

#[test]
fn phrase_prefix_on_a_plain_text_field() {
    let f = fixture();
    let typed = Query::PhrasePrefix {
        field: "title".into(),
        text: "quick bro".into(),
        boost: None,
        options: Default::default(),
    };
    assert_eq!(f.ids(&typed), ids(&["1", "2"]));

    // One token: a pure prefix over the term dictionary.
    let first_word = Query::PhrasePrefix {
        field: "title".into(),
        text: "boo".into(),
        boost: None,
        options: Default::default(),
    };
    assert_eq!(f.ids(&first_word), ids(&["4", "5", "6"]));

    // Every earlier token must match in full.
    let wrong = Query::PhrasePrefix {
        field: "title".into(),
        text: "quack bro".into(),
        boost: None,
        options: Default::default(),
    };
    assert!(f.ids(&wrong).is_empty());
}

#[test]
fn phrase_prefix_routes_through_the_search_as_you_type_subfields() {
    let f = fixture();
    let typed = |text: &str| Query::PhrasePrefix {
        field: "sayt".into(),
        text: text.into(),
        boost: None,
        options: Default::default(),
    };

    // One token: the whole query is a prefix, matched against `._prefix`.
    assert_eq!(f.ids(&typed("qui")), ids(&["1", "2", "4"]));

    // Two tokens: one complete token against the root field, the last as a
    // prefix. A 2-token query must NOT go to `._3gram`, which holds nothing for
    // short values.
    assert_eq!(f.ids(&typed("quick bro")), ids(&["1", "2"]));

    // Three tokens: the two complete ones become one `._2gram` shingle.
    assert_eq!(f.ids(&typed("quick brown fo")), ids(&["1"]));

    // Four tokens: the three complete ones become a `._3gram` shingle.
    assert_eq!(f.ids(&typed("the quick brown fo")), ids(&["1"]));
    // ...and the shingle really is checked: a wrong leading word matches nothing.
    assert!(f.ids(&typed("a quick brown fo")).is_empty());

    // A final token longer than PREFIX_MAX_GRAM cannot be in `._prefix`, so it
    // falls back to a prefix scan of the root field.
    assert!("supercalifragilistic".len() < wagon_analysis::PREFIX_MAX_GRAM + 10);
    assert_eq!(f.ids(&typed("ledger supercalifragilisticexp")), ids(&["6"]));

    // Empty text matches nothing rather than everything.
    assert!(f.ids(&typed("")).is_empty());
}

// ---------------------------------------------------------- pattern queries ----

#[test]
fn term_with_and_without_case_folding() {
    // `prefix`, `regexp` and `wildcard` have taken `case_insensitive` since
    // they were written. `term` declared no such field, so the key was read
    // off the request and dropped -- the server answered the case-sensitive
    // match and returned 200. For the lowercased needle anyone would send,
    // that is zero hits and no indication why.
    let f = fixture();

    // The fixture holds both spellings: id 1 is "Alpha", id 4 is "alpha".
    assert_eq!(
        f.ids(&term("tag", Value::Str("Alpha".into()))),
        ids(&["1"]),
        "a case-sensitive term must still be case-sensitive"
    );
    assert_eq!(f.ids(&term("tag", Value::Str("alpha".into()))), ids(&["4"]));

    let folded = |v: &str| Query::Term {
        field: "tag".into(),
        value: Value::Str(v.into()),
        case_insensitive: true,
    };
    assert_eq!(f.ids(&folded("alpha")), ids(&["1", "4"]));
    assert_eq!(f.ids(&folded("ALPHA")), ids(&["1", "4"]));
    assert_eq!(f.ids(&folded("AlPhA")), ids(&["1", "4"]));

    // Nothing is folded into existence.
    assert!(f.ids(&folded("zeta")).is_empty());
}

#[test]
fn term_case_folding_needs_the_folded_subfield() {
    // The same refusal `prefix` gives, and for the same reason: `sku` is a
    // keyword declared without `lowercase`, so there is no folded column to
    // look in. Answering case-sensitively instead would be the silent wrong
    // answer. The message names the flag that fixes it.
    let f = fixture();
    let q = Query::Term {
        field: "sku".into(),
        value: Value::Str("abc".into()),
        case_insensitive: true,
    };
    let err = f
        .compile(&q)
        .expect_err("case_insensitive on an unfolded keyword");
    let msg = err.to_string();
    assert!(
        msg.contains("lowercase"),
        "the error should name the flag that fixes it: {msg}"
    );
}

#[test]
fn term_case_folding_on_a_number_is_a_no_op() {
    // Folding a number is meaningless rather than contradictory, so it is
    // ignored rather than refused -- otherwise a caller setting the flag
    // once for a whole generated query would have to special-case every
    // numeric clause.
    let f = fixture();
    let q = Query::Term {
        field: "num".into(),
        value: Value::I64(10),
        case_insensitive: true,
    };
    assert_eq!(f.ids(&q), f.ids(&term("num", Value::I64(10))));
}

#[test]
fn prefix_with_and_without_case_folding() {
    let f = fixture();
    let sensitive = Query::Prefix {
        field: "tag".into(),
        value: "al".into(),
        case_insensitive: false,
    };
    assert_eq!(f.ids(&sensitive), ids(&["4"]));

    let insensitive = Query::Prefix {
        field: "tag".into(),
        value: "AL".into(),
        case_insensitive: true,
    };
    assert_eq!(f.ids(&insensitive), ids(&["1", "4"]));
}

#[test]
fn wildcard_and_regexp() {
    let f = fixture();
    let wildcard = Query::Wildcard {
        field: "tag".into(),
        pattern: "*a".into(),
        case_insensitive: true,
    };
    assert_eq!(f.ids(&wildcard), ids(&["1", "2", "3", "4", "5"]));

    let single_char = Query::Wildcard {
        field: "tag".into(),
        pattern: "?eta".into(),
        case_insensitive: true,
    };
    assert_eq!(f.ids(&single_char), ids(&["2"]));

    let regexp = Query::Regexp {
        field: "tag".into(),
        pattern: "a.*".into(),
        case_insensitive: true,
    };
    assert_eq!(f.ids(&regexp), ids(&["1", "4"]));

    // Case-sensitive infix wildcard on the raw keyword.
    let infix = Query::Wildcard {
        field: "tag".into(),
        pattern: "*lph*".into(),
        case_insensitive: false,
    };
    assert_eq!(f.ids(&infix), ids(&["1", "4"]));
}

#[test]
fn wildcard_metacharacters_are_literal() {
    let f = fixture();
    // `.` `(` `|` `+` are literals in a wildcard pattern. A naive translation
    // would hand these straight to the regex compiler and blow up.
    for pattern in ["(a|b)[+?", "a.b", "a{2,}", "[]", "^$#&-~", "\\\\"] {
        let query = Query::Wildcard {
            field: "tag".into(),
            pattern: pattern.to_string(),
            case_insensitive: false,
        };
        let compiled = f
            .compile(&query)
            .unwrap_or_else(|e| panic!("{pattern:?} failed: {e}"));
        // None of the tags contain these, so the result is simply empty.
        assert!(f.hits(&compiled).is_empty(), "{pattern:?}");
    }
}

#[test]
fn hostile_patterns_return_errors_rather_than_panicking() {
    let f = fixture();
    // Malformed regexp: syntax the automaton compiler rejects.
    for pattern in ["[", "(", "a(b", "*", "\\"] {
        let query = Query::Regexp {
            field: "tag".into(),
            pattern: pattern.to_string(),
            case_insensitive: false,
        };
        assert!(
            matches!(f.compile(&query), Err(WagonError::Query(_))),
            "regexp {pattern:?} should be rejected"
        );
    }

    // A wildcard that ends mid-escape.
    let trailing = Query::Wildcard {
        field: "tag".into(),
        pattern: "abc\\".into(),
        case_insensitive: false,
    };
    assert!(matches!(f.compile(&trailing), Err(WagonError::Query(_))));

    // Patterns longer than the cap never reach the automaton compiler.
    let huge = "a*".repeat(crate::MAX_PATTERN_LEN);
    for query in [
        Query::Regexp {
            field: "tag".into(),
            pattern: huge.clone(),
            case_insensitive: false,
        },
        Query::Wildcard {
            field: "tag".into(),
            pattern: huge.clone(),
            case_insensitive: false,
        },
        Query::Prefix {
            field: "tag".into(),
            value: huge,
            case_insensitive: false,
        },
    ] {
        assert!(matches!(f.compile(&query), Err(WagonError::Query(_))));
    }

    // Nested repetition: whatever the compiler decides, it must decide quickly
    // and it must not panic.
    let started = std::time::Instant::now();
    for pattern in ["((a*)*)*b", "(a|a|a|a|a|a|a|a)*x", ".*.*.*.*.*y"] {
        let nested = Query::Regexp {
            field: "tag".into(),
            pattern: pattern.to_string(),
            case_insensitive: false,
        };
        let _ = f.compile(&nested).map(|q| f.hits(&q));
    }
    assert!(started.elapsed() < std::time::Duration::from_secs(10));

    // A pattern query on a numeric field is a clean error, not a coercion.
    let wrong_type = Query::Prefix {
        field: "num".into(),
        value: "1".into(),
        case_insensitive: false,
    };
    assert!(matches!(f.compile(&wrong_type), Err(WagonError::Query(_))));

    // Case-insensitive against a keyword field with no folded subfield.
    let unfolded = Query::Prefix {
        field: "sku".into(),
        value: "1".into(),
        case_insensitive: true,
    };
    assert!(matches!(
        f.compile(&unfolded),
        Err(WagonError::BadRequest(_))
    ));
}

#[test]
fn fuzziness_tiers_by_term_length() {
    let f = fixture();
    let auto = Some(Fuzziness::default());
    let fuzzy = |value: &str| Query::Fuzzy {
        field: "title".into(),
        value: value.into(),
        fuzziness: auto,
        transpositions: None,
        prefix_length: 0,
    };

    // 4 characters: 0 edits, so a typo finds nothing even though "book" exists.
    assert_eq!("bo0k".chars().count(), 4);
    assert!(
        f.ids(&fuzzy("bo0k")).is_empty(),
        "a 4-char term gets 0 edits"
    );
    // Spelled correctly, the same length matches exactly.
    assert_eq!(f.ids(&fuzzy("book")), ids(&["5"]));

    // 7 characters: 1 edit.
    assert_eq!("bo0king".chars().count(), 7);
    assert_eq!(
        f.ids(&fuzzy("bo0king")),
        ids(&["4"]),
        "a 7-char term gets 1 edit"
    );

    // 12 characters: 2 edits.
    assert_eq!("b0okkeep1ngs".chars().count(), 12);
    assert_eq!(
        f.ids(&fuzzy("b0okkeep1ngs")),
        ids(&["6"]),
        "a 12-char term gets 2 edits"
    );

    // An explicit distance overrides the tiers.
    let forced = Query::Fuzzy {
        field: "title".into(),
        value: "bo0k".into(),
        fuzziness: Some(Fuzziness::Exact(1)),
        transpositions: None,
        prefix_length: 0,
    };
    assert_eq!(f.ids(&forced), ids(&["5"]));

    // Fuzzy on a numeric field is a clean error.
    let numeric = Query::Fuzzy {
        field: "num".into(),
        value: "10".into(),
        fuzziness: None,
        transpositions: None,
        prefix_length: 0,
    };
    assert!(matches!(f.compile(&numeric), Err(WagonError::Query(_))));
}

#[test]
fn match_applies_fuzziness_per_token() {
    let f = fixture();
    // "quick" is 5 characters, so 1 edit; "lazy" is 4, so 0.
    let query = Query::Match {
        field: "title".into(),
        text: "quack lazi".into(),
        operator: None,
        fuzziness: Some(Fuzziness::default()),
        boost: None,
        minimum_should_match: None,
        options: Default::default(),
    };
    assert_eq!(f.ids(&query), ids(&["1", "2", "4"]));
}

// -------------------------------------------------------------- bool queries ----

#[test]
fn bool_must_should_must_not() {
    let f = fixture();
    let query = bool_query(
        vec![matching("title", "quick")],
        vec![],
        vec![],
        vec![term("flag", Value::Bool(false))],
        None,
    );
    assert_eq!(f.ids(&query), ids(&["1"]));

    // must_not on its own still needs something to subtract from.
    let negation = bool_query(
        vec![],
        vec![],
        vec![],
        vec![term("flag", Value::Bool(true))],
        None,
    );
    assert_eq!(f.ids(&negation), ids(&["2", "4", "6"]));

    // An empty bool is match_all.
    assert_eq!(
        f.ids(&bool_query(vec![], vec![], vec![], vec![], None))
            .len(),
        ROWS.len()
    );
}

#[test]
fn minimum_should_match_positive_and_negative() {
    let f = fixture();
    let shoulds = || {
        vec![
            term("sku", Value::I64(123)),
            Query::Range {
                field: "num".into(),
                gte: Some(Value::I64(30)),
                gt: None,
                lte: None,
                lt: None,
            },
            term("flag", Value::Bool(true)),
        ]
    };

    // At least one: the plain union.
    assert_eq!(
        f.ids(&bool_query(vec![], shoulds(), vec![], vec![], Some(1))),
        ids(&["1", "3", "4", "5", "6"])
    );
    // At least two.
    assert_eq!(
        f.ids(&bool_query(vec![], shoulds(), vec![], vec![], Some(2))),
        ids(&["1", "3", "4", "5"])
    );
    // All but one == at least two, with three clauses.
    assert_eq!(
        f.ids(&bool_query(vec![], shoulds(), vec![], vec![], Some(-1))),
        ids(&["1", "3", "4", "5"])
    );
    // All three: nothing satisfies every clause.
    assert!(f
        .ids(&bool_query(vec![], shoulds(), vec![], vec![], Some(3)))
        .is_empty());
    // Out-of-range values clamp rather than misbehave.
    assert!(f
        .ids(&bool_query(vec![], shoulds(), vec![], vec![], Some(9)))
        .is_empty());
    assert_eq!(
        f.ids(&bool_query(vec![], shoulds(), vec![], vec![], Some(-9))),
        ids(&["1", "3", "4", "5", "6"]),
        "a requirement below zero clamps to zero, so the union stands"
    );
}

#[test]
fn filter_clauses_contribute_no_score_while_must_clauses_do() {
    let f = fixture();
    let clause = || term("flag", Value::Bool(true));

    let filtered = f.scored(&bool_query(vec![], vec![], vec![clause()], vec![], None));
    let required = f.scored(&bool_query(vec![clause()], vec![], vec![], vec![], None));

    let mut filtered_ids: Vec<&String> = filtered.iter().map(|(id, _)| id).collect();
    let mut required_ids: Vec<&String> = required.iter().map(|(id, _)| id).collect();
    filtered_ids.sort();
    required_ids.sort();
    assert_eq!(filtered_ids, required_ids);
    assert_eq!(filtered_ids.len(), 3);

    assert!(
        filtered.iter().all(|(_, score)| *score == 0.0),
        "{filtered:?}"
    );
    assert!(
        required.iter().all(|(_, score)| *score > 0.0),
        "{required:?}"
    );

    // A filter alongside a scoring must leaves the must's score untouched.
    let scoring = matching("title", "quick");
    let alone = f.score_of(&scoring, "1");
    let with_filter = f.score_of(
        &bool_query(vec![scoring], vec![], vec![clause()], vec![], None),
        "1",
    );
    assert!(
        (alone - with_filter).abs() < 1e-5,
        "{alone} vs {with_filter}"
    );
}

#[test]
fn const_score_and_boost() {
    let f = fixture();
    let inner = matching("title", "quick");

    let constant = Query::ConstScore {
        query: Box::new(inner.clone()),
        boost: Some(2.5),
    };
    let scored = f.scored(&constant);
    assert_eq!(scored.len(), 3);
    assert!(
        scored.iter().all(|(_, s)| (*s - 2.5).abs() < 1e-5),
        "{scored:?}"
    );

    let plain = f.score_of(&inner, "1");
    let boosted = Query::Boost {
        query: Box::new(inner),
        boost: 3.0,
    };
    assert!((f.score_of(&boosted, "1") - plain * 3.0).abs() < 1e-4);
}

// ------------------------------------------------------------------ scripts ----

#[test]
fn score_modes_combine_as_documented() {
    use crate::script::combine;
    assert_eq!(combine(ScoreMode::Replace, 2.0, 7.0), 7.0);
    assert_eq!(combine(ScoreMode::Multiply, 2.0, 7.0), 14.0);
    assert_eq!(combine(ScoreMode::Sum, 2.0, 7.0), 9.0);
    assert_eq!(combine(ScoreMode::Min, 2.0, 7.0), 2.0);
    assert_eq!(combine(ScoreMode::Max, 2.0, 7.0), 7.0);
}

fn script_score(inner: Query, expr: &str, mode: ScoreMode, min_score: Option<f32>) -> Query {
    Query::ScriptScore {
        query: Box::new(inner),
        expr: expr.into(),
        mode,
        min_score,
    }
}

#[test]
fn script_score_reads_fast_fields() {
    let f = fixture();
    let query = script_score(Query::MatchAll, "num", ScoreMode::Replace, None);
    let mut scored = f.scored(&query);
    scored.sort_by(|a, b| a.0.cmp(&b.0));
    assert_eq!(
        scored,
        vec![
            ("1".into(), 10.0),
            ("2".into(), 20.0),
            ("3".into(), 30.0),
            ("4".into(), 40.0),
            ("5".into(), 50.0),
            ("6".into(), 60.0),
        ]
    );

    // A sparse field reads as null, which `wagon-expr` absorbs into 0.0 rather
    // than erroring the query.
    let sparse = script_score(Query::MatchAll, "opt", ScoreMode::Replace, None);
    let scores = f.scored(&sparse);
    assert_eq!(scores.len(), ROWS.len());
    assert_eq!(scores.iter().filter(|(_, s)| *s == 0.0).count(), 2);
}

#[test]
fn a_wildcard_field_expands_against_the_schema() {
    let f = fixture();
    // `title`, `nopos` and `sayt` are the analysed fields in the fixture.
    let pattern = Query::MultiMatch {
        fields: vec![FieldBoost {
            field: "*".into(),
            boost: 1.0,
        }],
        text: "quick".into(),
        operator: None,
        fuzziness: None,
        tie_breaker: None,
        minimum_should_match: None,
        kind: Default::default(),
        slop: 0,
        options: Default::default(),
    };
    let spelled_out = Query::MultiMatch {
        fields: ["title", "nopos", "sayt"]
            .iter()
            .map(|n| FieldBoost {
                field: (*n).into(),
                boost: 1.0,
            })
            .collect(),
        text: "quick".into(),
        operator: None,
        fuzziness: None,
        tie_breaker: None,
        minimum_should_match: None,
        kind: Default::default(),
        slop: 0,
        options: Default::default(),
    };
    let mut a = f.ids(&pattern);
    let mut b = f.ids(&spelled_out);
    a.sort();
    b.sort();
    assert_eq!(a, b, "a wildcard should match what it stands for");
    assert!(!a.is_empty(), "the fixture should have matched something");
}

/// A pattern that matches nothing is an error. An empty field list searches
/// nothing and returns nothing, which looks exactly like a search that found
/// nothing -- so the caller would never learn their pattern was wrong.
#[test]
fn a_wildcard_matching_no_field_is_an_error() {
    let f = fixture();
    let query = Query::MultiMatch {
        fields: vec![FieldBoost {
            field: "*.analyzed".into(),
            boost: 1.0,
        }],
        text: "quick".into(),
        operator: None,
        fuzziness: None,
        tie_breaker: None,
        minimum_should_match: None,
        kind: Default::default(),
        slop: 0,
        options: Default::default(),
    };
    let err = f.compile(&query).expect_err("should not have compiled");
    let msg = err.to_string();
    assert!(msg.contains("*.analyzed"), "{msg}");
}

/// A numeric field declared multi-valued that holds one number must read as
/// that number.
///
/// It used to read as a one-element array, which is not a number, so arithmetic
/// on it failed and the scoring helpers turned the failure into 0.0. Every
/// document then scored the same and nothing in the response said the field was
/// the reason. Translated Elasticsearch mappings make every numeric field
/// multi-valued, so this was not an edge case there -- it was all of them.
#[test]
fn a_multi_valued_field_holding_one_number_reads_as_that_number() {
    let f = fixture();
    let query = script_score(
        Query::MatchAll,
        "field(\"scores\") * 2",
        ScoreMode::Replace,
        None,
    );
    let mut scored = f.scored(&query);
    scored.sort_by(|a, b| a.0.cmp(&b.0));
    assert_eq!(
        scored,
        vec![
            ("1".into(), 20.0),
            ("2".into(), 40.0),
            ("3".into(), 60.0),
            ("4".into(), 80.0),
            ("5".into(), 100.0),
            ("6".into(), 120.0),
        ]
    );
}

/// A field that really does hold several values still reads as all of them, so
/// `size` and the set functions keep working.
#[test]
fn a_field_holding_several_numbers_still_reads_as_all_of_them() {
    let f = fixture();
    let query = script_score(
        Query::MatchAll,
        "size(field(\"many\"))",
        ScoreMode::Replace,
        None,
    );
    let scored = f.scored(&query);
    assert_eq!(scored.len(), ROWS.len());
    assert!(scored.iter().all(|(_, s)| *s == 2.0), "{scored:?}");

    let summed = script_score(
        Query::MatchAll,
        "sum(field(\"many\"))",
        ScoreMode::Replace,
        None,
    );
    let mut scored = f.scored(&summed);
    scored.sort_by(|a, b| a.0.cmp(&b.0));
    // Each document holds n and 2n.
    assert_eq!(scored[0], ("1".into(), 30.0));
    assert_eq!(scored[5], ("6".into(), 180.0));
}

#[test]
fn script_score_reads_counters_params_and_now() {
    let f = fixture();
    // `likes` is a counter, resolved to a slot once per request.
    let by_likes = script_score(
        Query::MatchAll,
        "counter(\"likes\")",
        ScoreMode::Replace,
        None,
    );
    assert_eq!(f.score_of(&by_likes, "5"), 25.0);
    assert_eq!(f.score_of(&by_likes, "3"), 0.0);

    // A bare identifier binds to the counter at compile time.
    let bare = script_score(Query::MatchAll, "likes", ScoreMode::Replace, None);
    assert_eq!(f.score_of(&bare, "2"), 12.0);

    // Params and now() are fixed for the request.
    let with_param = script_score(
        Query::MatchAll,
        "num + param(\"w\")",
        ScoreMode::Replace,
        None,
    );
    assert_eq!(f.score_of(&with_param, "1"), 20.0);

    let with_now = script_score(
        Query::MatchAll,
        "now() > 0 ? 1 : 0",
        ScoreMode::Replace,
        None,
    );
    assert_eq!(f.score_of(&with_now, "1"), 1.0);
}

#[test]
fn script_score_modes_and_min_score() {
    let f = fixture();
    let inner = matching("title", "quick");
    let bm25 = f.score_of(&inner, "1");

    let multiplied = script_score(inner.clone(), "2", ScoreMode::Multiply, None);
    assert!((f.score_of(&multiplied, "1") - bm25 * 2.0).abs() < 1e-4);

    let summed = script_score(inner.clone(), "5", ScoreMode::Sum, None);
    assert!((f.score_of(&summed, "1") - (bm25 + 5.0)).abs() < 1e-4);

    let capped = script_score(inner.clone(), "0.001", ScoreMode::Min, None);
    assert!((f.score_of(&capped, "1") - 0.001).abs() < 1e-6);

    let floored = script_score(inner, "1000", ScoreMode::Max, None);
    assert!((f.score_of(&floored, "1") - 1000.0).abs() < 1e-3);

    // min_score drops documents, and does so without disturbing the rest.
    let gated = script_score(Query::MatchAll, "num", ScoreMode::Replace, Some(35.0));
    assert_eq!(f.ids(&gated), ids(&["4", "5", "6"]));
    let compiled = f.compile(&gated).expect("compiles");
    assert_eq!(compiled.count(f.reader.searcher()).expect("count"), 3);
}

#[test]
fn script_filter_decides_membership_and_scores_nothing() {
    let f = fixture();
    let filter = Query::ScriptFilter {
        query: Box::new(Query::MatchAll),
        expr: "num > 35 && flag == false".into(),
    };
    assert_eq!(f.ids(&filter), ids(&["4", "6"]));
    assert!(f.scored(&filter).iter().all(|(_, s)| *s == 0.0));

    // Counters work in a filter too.
    let by_counter = Query::ScriptFilter {
        query: Box::new(Query::MatchAll),
        expr: "likes >= 7".into(),
    };
    assert_eq!(f.ids(&by_counter), ids(&["2", "4", "5"]));

    // And a filter composes with the rest of the query tree.
    let nested = bool_query(
        vec![matching("title", "quick")],
        vec![],
        vec![Query::ScriptFilter {
            query: Box::new(Query::MatchAll),
            expr: "num >= 20".into(),
        }],
        vec![],
        None,
    );
    assert_eq!(f.ids(&nested), ids(&["2", "4"]));
}

#[test]
fn a_bad_expression_is_an_expression_error_and_the_inner_query_is_checked_first() {
    let f = fixture();
    let bad_inner = script_score(term("nope", Value::I64(1)), "1", ScoreMode::Replace, None);
    assert!(matches!(f.compile(&bad_inner), Err(WagonError::Query(_))));

    let bad_expr = script_score(Query::MatchAll, "num +", ScoreMode::Replace, None);
    assert!(matches!(f.compile(&bad_expr), Err(WagonError::Expr(_))));

    let bad_filter = Query::ScriptFilter {
        query: Box::new(Query::MatchAll),
        expr: "((".into(),
    };
    assert!(matches!(f.compile(&bad_filter), Err(WagonError::Expr(_))));
}

#[test]
fn a_query_with_no_counter_source_still_runs() {
    let f = fixture_with(|ctx| ctx.with_counters(Counters::None));
    let query = script_score(
        Query::MatchAll,
        "counter(\"likes\")",
        ScoreMode::Replace,
        None,
    );
    assert_eq!(f.scored(&query).len(), ROWS.len());
    assert!(f.scored(&query).iter().all(|(_, s)| *s == 0.0));
}

#[test]
fn every_variant_compiles_and_runs() {
    let f = fixture();
    let variants = vec![
        Query::MatchAll,
        Query::MatchNone,
        term("num", Value::I64(10)),
        Query::Terms {
            field: "num".into(),
            values: vec![Value::I64(10)],
        },
        Query::Range {
            field: "num".into(),
            gte: Some(Value::I64(0)),
            gt: None,
            lte: None,
            lt: None,
        },
        Query::Exists {
            field: "num".into(),
        },
        Query::Match {
            field: "title".into(),
            text: "quick".into(),
            operator: None,
            fuzziness: None,
            boost: Some(2.0),
            minimum_should_match: None,
            options: Default::default(),
        },
        Query::MultiMatch {
            fields: vec![FieldBoost {
                field: "title".into(),
                boost: 2.0,
            }],
            text: "quick".into(),
            operator: None,
            fuzziness: None,
            tie_breaker: Some(0.2),
            minimum_should_match: None,
            kind: Default::default(),
            slop: 0,
            options: Default::default(),
        },
        Query::Phrase {
            field: "title".into(),
            text: "quick brown".into(),
            slop: 1,
            boost: None,
            options: Default::default(),
        },
        Query::PhrasePrefix {
            field: "title".into(),
            text: "quick bro".into(),
            boost: None,
            options: Default::default(),
        },
        Query::PhrasePrefix {
            field: "sayt".into(),
            text: "quick bro".into(),
            boost: None,
            options: Default::default(),
        },
        Query::Prefix {
            field: "tag".into(),
            value: "a".into(),
            case_insensitive: true,
        },
        Query::Fuzzy {
            field: "title".into(),
            value: "booking".into(),
            fuzziness: None,
            transpositions: Some(false),
            prefix_length: 0,
        },
        Query::Regexp {
            field: "tag".into(),
            pattern: "a.*".into(),
            case_insensitive: true,
        },
        Query::Wildcard {
            field: "tag".into(),
            pattern: "a*".into(),
            case_insensitive: true,
        },
        bool_query(vec![Query::MatchAll], vec![], vec![], vec![], Some(0)),
        Query::ConstScore {
            query: Box::new(Query::MatchAll),
            boost: None,
        },
        Query::Boost {
            query: Box::new(Query::MatchAll),
            boost: 2.0,
        },
        script_score(Query::MatchAll, "num * 2", ScoreMode::Replace, None),
        Query::ScriptFilter {
            query: Box::new(Query::MatchAll),
            expr: "num > 0".into(),
        },
    ];
    for variant in variants {
        let compiled = f
            .compile(&variant)
            .unwrap_or_else(|e| panic!("{variant:?}: {e}"));
        // Every compiled query must actually run, and count consistently.
        let hits = f.hits(&compiled).len();
        let counted = compiled.count(f.reader.searcher()).expect("count");
        assert_eq!(hits, counted, "{variant:?}");
    }
}

/// `_id` is how every Elasticsearch client spells the id field: an `ids`
/// query is defined in terms of it, pinning one document is
/// `{"term": {"_id": ..}}`, and neither mentions whatever the schema happens
/// to call that field. Resolving it in one place means each of these paths
/// gets it, so they cannot drift apart.
mod underscore_id {
    use super::*;

    #[test]
    fn a_term_query_may_name_the_id_field_as_underscore_id() {
        let f = fixture();
        assert_eq!(
            f.ids(&term("_id", Value::Str("3".into()))),
            f.ids(&term("id", Value::Str("3".into()))),
        );
        assert_eq!(f.ids(&term("_id", Value::Str("3".into()))), ids(&["3"]));
    }

    #[test]
    fn a_terms_query_may_too_which_is_what_an_ids_query_becomes() {
        let f = fixture();
        let q = Query::Terms {
            field: "_id".into(),
            values: vec![Value::Str("2".into()), Value::Str("4".into())],
        };
        assert_eq!(f.ids(&q), ids(&["2", "4"]));
    }

    /// The field map resolves it, which is what the query compiler reads.
    /// The fast-slot lookup used for sorting and aggregation is a separate
    /// path, covered in `wagon-collect`, and was the one that still refused
    /// `_id` after the first fix.
    #[test]
    fn the_field_map_resolves_it_to_the_same_entry() {
        let f = fixture();
        let alias = f.ctx.mapped("_id").expect("_id resolves");
        let named = f.ctx.mapped("id").expect("id resolves");
        assert_eq!(alias.field, named.field);
    }

    /// The alias is the query layer's. A document that arrives carrying a
    /// field called `_id` is still naming a field the schema does not declare.
    #[test]
    fn a_field_the_schema_does_not_declare_is_still_refused() {
        let f = fixture();
        let err = f
            .compile(&term("_nope", Value::Str("x".into())))
            .unwrap_err();
        assert!(err.to_string().contains("_nope"), "{err}");
    }
}

mod highlighting {
    use super::*;
    use crate::highlight::{highlight, terms_for, DEFAULT_FRAGMENT_SIZE};
    use std::collections::BTreeSet;

    fn m(field: &str, text: &str) -> Query {
        Query::Match {
            field: field.to_string(),
            text: text.to_string(),
            operator: None,
            fuzziness: None,
            boost: None,
            minimum_should_match: None,
            options: Default::default(),
        }
    }

    /// Highlight `text` for `query` with the defaults, through the real ctx.
    fn mark(field: &str, query: &Query, text: &str) -> Option<String> {
        let f = fixture();
        let terms = terms_for(&f.ctx, field, query).expect("terms");
        highlight(
            &f.ctx,
            field,
            &terms,
            text,
            DEFAULT_FRAGMENT_SIZE,
            "<em>",
            "</em>",
        )
        .expect("highlight")
    }

    #[test]
    fn the_matching_word_is_wrapped_and_the_rest_is_not() {
        assert_eq!(
            mark("title", &m("title", "quick"), "the quick brown fox"),
            Some("the <em>quick</em> brown fox".to_string())
        );
    }

    #[test]
    fn every_term_of_a_multi_word_query_is_marked() {
        assert_eq!(
            mark("title", &m("title", "quick fox"), "the quick brown fox"),
            Some("the <em>quick</em> brown <em>fox</em>".to_string())
        );
    }

    #[test]
    fn matching_is_case_insensitive_because_the_analyzer_is() {
        assert_eq!(
            mark("title", &m("title", "QUICK"), "the Quick brown fox"),
            Some("the <em>Quick</em> brown fox".to_string()),
            "the mark must keep the document's own casing, not the query's"
        );
    }

    #[test]
    fn a_field_with_no_match_returns_nothing_rather_than_the_whole_text() {
        assert_eq!(
            mark("title", &m("title", "zebra"), "the quick brown fox"),
            None
        );
    }

    #[test]
    fn a_query_on_another_field_marks_nothing_here() {
        assert_eq!(
            mark("title", &m("body", "quick"), "the quick brown fox"),
            None
        );
    }

    #[test]
    fn a_keyword_field_matches_whole_or_not_at_all() {
        let f = fixture();
        let q = m("tag", "red");
        let terms = terms_for(&f.ctx, "tag", &q).expect("terms");
        assert_eq!(
            highlight(&f.ctx, "tag", &terms, "red", 150, "<em>", "</em>").unwrap(),
            Some("<em>red</em>".to_string())
        );
        assert_eq!(
            highlight(&f.ctx, "tag", &terms, "red shoes", 150, "<em>", "</em>").unwrap(),
            None,
            "a keyword is one token: a substring is not a match"
        );
    }

    #[test]
    fn a_long_field_is_cut_to_a_window_around_the_match() {
        let filler = "lorem ipsum dolor sit amet ".repeat(40);
        let text = format!("{filler}needle {filler}");
        let got = mark("title", &m("title", "needle"), &text).expect("a fragment");
        assert!(
            got.contains("<em>needle</em>"),
            "the match must be in the window"
        );
        assert!(
            got.len() < text.len() / 2,
            "a fragment should be a fragment: got {} of {}",
            got.len(),
            text.len()
        );
        assert!(
            got.starts_with('\u{2026}'),
            "a cut start is marked with an ellipsis"
        );
    }

    #[test]
    fn a_short_field_is_returned_whole_with_no_ellipsis() {
        let got = mark("title", &m("title", "quick"), "the quick brown fox").unwrap();
        assert!(!got.contains('\u{2026}'));
    }

    #[test]
    fn repeated_terms_are_each_marked() {
        assert_eq!(
            mark("title", &m("title", "fox"), "fox and fox"),
            Some("<em>fox</em> and <em>fox</em>".to_string())
        );
    }

    #[test]
    fn multibyte_text_is_not_split_through_a_character() {
        // A window boundary landing inside a multi-byte char panics on slice.
        let filler = "émile dübois naïve café ".repeat(30);
        let text = format!("{filler}needle {filler}");
        let got = mark("title", &m("title", "needle"), &text).expect("a fragment");
        assert!(got.contains("<em>needle</em>"));
    }

    #[test]
    fn a_filter_clause_is_not_highlighted() {
        let q = Query::Bool {
            must: vec![m("title", "quick")],
            should: vec![],
            filter: vec![m("title", "brown")],
            must_not: vec![],
            minimum_should_match: None,
        };
        assert_eq!(
            mark("title", &q, "the quick brown fox"),
            Some("the <em>quick</em> brown fox".to_string()),
            "`brown` narrowed the set; it is not what the reader is looking for"
        );
    }

    #[test]
    fn terms_are_empty_for_a_match_all_so_nothing_is_marked() {
        let f = fixture();
        let terms = terms_for(&f.ctx, "title", &Query::MatchAll).expect("terms");
        assert!(terms.is_empty());
        assert_eq!(
            highlight(
                &f.ctx,
                "title",
                &BTreeSet::new(),
                "anything",
                150,
                "<em>",
                "</em>"
            )
            .unwrap(),
            None
        );
    }

    #[test]
    fn a_numeric_field_yields_no_terms_rather_than_an_error() {
        let f = fixture();
        // Asking to highlight every field in one block includes non-text ones.
        let terms = terms_for(&f.ctx, "num", &m("title", "quick")).expect("no error");
        assert!(terms.is_empty());
    }

    #[test]
    fn custom_tags_are_used() {
        let f = fixture();
        let q = m("title", "quick");
        let terms = terms_for(&f.ctx, "title", &q).unwrap();
        assert_eq!(
            highlight(&f.ctx, "title", &terms, "the quick fox", 150, "[", "]").unwrap(),
            Some("the [quick] fox".to_string())
        );
    }

    #[test]
    fn an_unknown_field_is_an_error_not_a_silent_empty() {
        let f = fixture();
        assert!(terms_for(&f.ctx, "nope", &m("nope", "x")).is_err());
    }
}

mod knn {
    use super::*;

    /// `[1, 0]`, which every row's vector is rotated away from as `num` grows.
    const AT_ZERO: [f32; 2] = [1.0, 0.0];

    fn knn(k: usize) -> Query {
        Query::Knn {
            field: "vec".into(),
            vector: AT_ZERO.to_vec(),
            k,
            num_candidates: None,
        }
    }

    fn ids_in_score_order(f: &Fixture, q: &Query) -> Vec<String> {
        let mut scored = f.scored(q);
        scored.sort_by(|a, b| b.1.total_cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        scored.into_iter().map(|(id, _)| id).collect()
    }

    #[test]
    fn the_nearest_come_back_in_order() {
        // Row `num` rises 10, 20, 30... and the vector rotates with it, so the
        // nearest to [1, 0] is the smallest `num` and the order is the row
        // order. Worked out from the fixture, not read off the implementation.
        let f = fixture();
        assert_eq!(
            ids_in_score_order(&f, &knn(6)),
            ["1", "2", "3", "4", "5", "6"]
        );
    }

    #[test]
    fn k_is_per_segment_and_the_best_k_are_still_the_best_k() {
        // `k` bounds each *segment's* contribution, not the whole result, so
        // a two-segment index can hand back more than `k` rows and the
        // search's own top-k makes the final cut. Lucene's kNN behaves the
        // same way and for the same reason: a `Weight` is asked for a scorer
        // one segment at a time and cannot see the others.
        //
        // What must hold is the part that matters -- the union always
        // contains the true best `k`, because no segment withholds a document
        // better than one it kept.
        let f = fixture();
        let all = ids_in_score_order(&f, &knn(ROWS.len()));
        for k in 1..=ROWS.len() {
            let got = ids_in_score_order(&f, &knn(k));
            assert!(got.len() >= k.min(ROWS.len()), "k={k} returned {got:?}");
            assert_eq!(got[..k], all[..k], "k={k} does not start with the best {k}");
        }
        // More than there are is not an error; there are simply fewer.
        assert_eq!(f.scored(&knn(100)).len(), ROWS.len());
    }

    #[test]
    fn it_is_exhaustive_so_the_ranking_is_exact() {
        // The guarantee that makes this the baseline an approximate index
        // gets measured against: these are the true nearest, computed against
        // every document rather than a graph walk.
        let f = fixture();
        let mut by_hand: Vec<(&str, f32)> = ROWS
            .iter()
            .map(|r| {
                let a = r.num as f32 * 0.01;
                // cos of the angle between [1,0] and [cos a, sin a], shifted
                // into 0..1 exactly as `Similarity::Cosine` does.
                (r.id, (1.0 + a.cos()) / 2.0)
            })
            .collect();
        by_hand.sort_by(|x, y| y.1.total_cmp(&x.1));
        let want: Vec<String> = by_hand.iter().map(|(id, _)| id.to_string()).collect();
        assert_eq!(ids_in_score_order(&f, &knn(ROWS.len())), want);
    }

    #[test]
    fn a_filter_narrows_what_is_ranked() {
        // `bool.filter` beside a knn is how a filtered vector search is
        // spelled, and the ADR's reason for making knn a clause.
        let f = fixture();
        let q = Query::Bool {
            must: vec![knn(6)],
            should: vec![],
            must_not: vec![],
            filter: vec![Query::Term {
                field: "tag".into(),
                value: Value::Str("alpha".into()),
                case_insensitive: false,
            }],
            minimum_should_match: None,
        };
        let got = ids_in_score_order(&f, &q);
        assert!(!got.is_empty(), "the filter removed everything");
        for id in &got {
            let row = ROWS.iter().find(|r| r.id == id).expect("a fixture row");
            assert_eq!(row.tag.to_lowercase(), "alpha", "{id} is not in the filter");
        }
    }

    #[test]
    fn a_counter_can_reorder_a_vector_search() {
        // The claim ADR 0004 is built on: a vector score reaches an
        // expression through `score()`, so it can be combined with a value
        // that changes without reindexing. If this fails, the architecture
        // argument in that record is wrong.
        let f = fixture();
        let plain = ids_in_score_order(&f, &knn(6));

        // `num` stands in for the counter here -- the point is that a second
        // signal, read per document at query time, changes the order.
        let combined = Query::ScriptScore {
            query: Box::new(knn(6)),
            expr: "score() * num".into(),
            mode: ScoreMode::Replace,
            min_score: None,
        };
        let reordered = ids_in_score_order(&f, &combined);
        assert_ne!(
            plain, reordered,
            "the second signal changed nothing, so it was not read"
        );
        // `num` rises far faster than the similarity falls over this range,
        // so the largest `num` wins -- which is the whole point: a document
        // that is not the nearest can still rank first once a second signal
        // is read.
        assert_eq!(reordered.first().map(String::as_str), Some("6"));
    }

    #[test]
    fn a_vector_of_the_wrong_length_is_refused_not_padded() {
        let f = fixture();
        let err = f
            .try_scored(&Query::Knn {
                field: "vec".into(),
                vector: vec![1.0, 0.0, 0.0],
                k: 3,
                num_candidates: None,
            })
            .expect_err("three dimensions against a two-dimension field");
        let msg = err.to_string();
        assert!(msg.contains("different question"), "{msg}");
    }

    #[test]
    fn knn_on_a_field_that_is_not_a_vector_says_so() {
        let f = fixture();
        let err = f
            .try_scored(&Query::Knn {
                field: "num".into(),
                vector: vec![1.0, 0.0],
                k: 3,
                num_candidates: None,
            })
            .expect_err("num is an integer");
        assert!(err.to_string().contains("dense_vector"), "{err}");
    }

    #[test]
    fn zero_neighbours_is_refused_rather_than_silently_empty() {
        let f = fixture();
        let err = f.try_scored(&knn(0)).expect_err("k=0 matches nothing");
        assert!(err.to_string().contains("match_none"), "{err}");
    }
}
