//! Synonyms, end to end: ADR 0005's claims as tests.
//!
//! The point of query-time expansion is that the index does not know the
//! list. These check both halves — that a query finds what the list says it
//! should, and that the documents were written without it.

use tantivy::collector::TopDocs;
use wagon_core::doc::Document;
use wagon_core::query::Query;
use wagon_core::schema::{AnalyzerDef, FieldDef, FieldType, IndexSchema};
use wagon_core::Value;
use wagon_index::{IndexOptions, WagonIndex};
use wagon_query::QueryCtx;

fn keyword(name: &str) -> FieldDef {
    FieldDef {
        name: name.into(),
        ftype: FieldType::Keyword { lowercase: false },
        stored: true,
        indexed: true,
        fast: true,
        multi: false,
    }
}

fn text(name: &str, analyzer: &str) -> FieldDef {
    FieldDef {
        name: name.into(),
        ftype: FieldType::Text {
            analyzer: analyzer.into(),
            search_as_you_type: false,
            positions: true,
        },
        stored: true,
        indexed: true,
        fast: false,
        multi: false,
    }
}

fn schema(analyzers: Vec<AnalyzerDef>, analyzer: &str) -> IndexSchema {
    IndexSchema {
        streaming: None,
        analyzers,
        name: "syn".into(),
        id_field: "id".into(),
        fields: vec![keyword("id"), text("body", analyzer)],
        counters: Vec::new(),
        commit_interval_ms: 1_000,
        shards: 1,
        routing_field: None,
        shard_nodes: None,
        placement_version: 0,
    }
}

fn rule(words: &[&str]) -> Vec<String> {
    words.iter().map(|w| (*w).to_string()).collect()
}

fn gear() -> Vec<AnalyzerDef> {
    vec![AnalyzerDef {
        stopwords: Vec::new(),
        name: "gear".into(),
        base: "standard".into(),
        synonyms: vec![rule(&["laptop", "notebook", "ultrabook"])],
    }]
}

struct Fixture {
    index: WagonIndex,
    _dir: tempfile::TempDir,
}

fn open(schema: IndexSchema, docs: &[(&str, &str)]) -> Fixture {
    let dir = tempfile::tempdir().expect("tempdir");
    let index = WagonIndex::open_with(
        dir.path(),
        schema,
        IndexOptions {
            background_commit: false,
            ..Default::default()
        },
    )
    .expect("open");
    for (id, body) in docs {
        let doc = Document::new(*id)
            .with("id", Value::Str((*id).into()))
            .with("body", Value::Str((*body).into()));
        index.index_doc(&doc).expect("index");
    }
    index.commit().expect("commit");
    Fixture { index, _dir: dir }
}

fn try_open(schema: IndexSchema) -> wagon_core::Result<()> {
    let dir = tempfile::tempdir().expect("tempdir");
    WagonIndex::open_with(dir.path(), schema, IndexOptions::default()).map(|_| ())
}

impl Fixture {
    fn matching(&self, query: &Query) -> Vec<String> {
        let reader = self.index.reader();
        let ctx = QueryCtx::from_reader(&reader);
        let compiled =
            wagon_query::compile(query, &ctx).unwrap_or_else(|e| panic!("{query:?}: {e}"));
        let top = reader
            .searcher()
            .search(&*compiled, &TopDocs::with_limit(20).order_by_score())
            .expect("search");
        let mut ids: Vec<String> = top
            .into_iter()
            .map(|(_, addr)| reader.document_at(addr).expect("stored doc").id)
            .collect();
        ids.sort();
        ids
    }

    /// Ids matching a `match` query on `body`, sorted.
    fn hits(&self, text: &str) -> Vec<String> {
        self.matching(&Query::Match {
            field: "body".into(),
            text: text.into(),
            operator: None,
            fuzziness: None,
            boost: None,
            minimum_should_match: None,
            options: Default::default(),
        })
    }
}

#[test]
fn a_query_finds_the_other_words_in_its_group() {
    let f = open(
        schema(gear(), "gear"),
        &[
            ("1", "a thin laptop"),
            ("2", "a cheap notebook"),
            ("3", "a fast ultrabook"),
            ("4", "a desktop computer"),
        ],
    );
    for word in ["laptop", "notebook", "ultrabook"] {
        assert_eq!(f.hits(word), ["1", "2", "3"], "searching for {word}");
    }
    assert_eq!(f.hits("desktop"), ["4"], "a word outside the group");
}

#[test]
fn the_list_is_read_at_query_time_not_baked_into_the_index() {
    // The claim that makes a synonym list changeable without a reindex: the
    // same documents, written the same way, answer differently under a
    // different list. That is only possible if the list is read when the
    // query is compiled.
    let docs: &[(&str, &str)] = &[("1", "a thin laptop"), ("4", "a desktop computer")];
    let first = open(schema(gear(), "gear"), docs);
    let second = open(
        schema(
            vec![AnalyzerDef {
                stopwords: Vec::new(),
                name: "gear".into(),
                base: "standard".into(),
                synonyms: vec![rule(&["laptop", "desktop"])],
            }],
            "gear",
        ),
        docs,
    );

    assert_eq!(first.hits("notebook"), ["1"], "first list knows notebook");
    assert!(
        second.hits("notebook").is_empty(),
        "second list never mentions notebook, so nothing should match"
    );
    assert_eq!(
        second.hits("desktop"),
        ["1", "4"],
        "second list makes desktop reach the laptop"
    );
    assert_eq!(
        first.hits("desktop"),
        ["4"],
        "first list leaves desktop alone"
    );
}

#[test]
fn a_field_with_no_synonyms_is_untouched() {
    let f = open(
        schema(Vec::new(), "standard"),
        &[("1", "a thin laptop"), ("2", "a cheap notebook")],
    );
    assert_eq!(f.hits("laptop"), ["1"]);
    assert_eq!(f.hits("notebook"), ["2"]);
}

#[test]
fn the_list_is_written_in_words_and_stemmed_for_you() {
    // The list is written in plain words and stemmed when it is built, so
    // on an English field a plural still reaches the group: the query stems
    // to `notebook`, and the list was stemmed the same way.
    //
    // This failed when expansion ran before stemming -- `notebooks` never
    // matched a list holding `notebook`, so the synonym fired for exactly
    // the uninflected words and no others.
    let f = open(
        schema(
            vec![AnalyzerDef {
                stopwords: Vec::new(),
                name: "gear_en".into(),
                base: "english".into(),
                synonyms: vec![rule(&["laptop", "notebook"])],
            }],
            "gear_en",
        ),
        &[("1", "two thin laptops"), ("2", "a cheap notebook")],
    );
    assert_eq!(
        f.hits("notebooks"),
        ["1", "2"],
        "a plural should reach both through the stem"
    );
}

#[test]
fn a_multi_word_rule_is_refused_when_the_index_opens() {
    let err = try_open(schema(
        vec![AnalyzerDef {
            stopwords: Vec::new(),
            name: "places".into(),
            base: "standard".into(),
            synonyms: vec![rule(&["ny", "new york"])],
        }],
        "places",
    ))
    .expect_err("a multi-word synonym should not open");
    let msg = err.to_string();
    assert!(msg.contains("new york"), "{msg}");
    assert!(
        msg.contains("phrase query"),
        "the refusal should say what would break: {msg}"
    );
}

#[test]
fn an_unknown_base_is_refused_rather_than_defaulted() {
    let err = try_open(schema(
        vec![AnalyzerDef {
            stopwords: Vec::new(),
            name: "gear".into(),
            base: "klingon".into(),
            synonyms: vec![rule(&["a", "b"])],
        }],
        "gear",
    ))
    .expect_err("an unknown base should not open");
    assert!(err.to_string().contains("klingon"), "{err}");
}

#[test]
fn two_indices_may_define_the_same_name_differently() {
    // The analyzers are built over a process-wide registry, so this is the
    // test that each index got its own and neither overwrote the other.
    let docs: &[(&str, &str)] = &[("1", "a thin laptop")];
    let a = open(schema(gear(), "gear"), docs);
    let b = open(
        schema(
            vec![AnalyzerDef {
                stopwords: Vec::new(),
                name: "gear".into(),
                base: "standard".into(),
                synonyms: vec![rule(&["laptop", "desktop"])],
            }],
            "gear",
        ),
        docs,
    );

    assert_eq!(a.hits("ultrabook"), ["1"], "index a keeps its own list");
    assert!(
        b.hits("ultrabook").is_empty(),
        "index b never mentioned ultrabook"
    );
    assert_eq!(b.hits("desktop"), ["1"], "index b keeps its own list");
    assert!(
        a.hits("desktop").is_empty(),
        "index a never mentioned desktop"
    );
}

#[test]
fn a_phrase_means_the_words_in_it_and_does_not_expand() {
    // A synonym puts two words at one position; a phrase is a run of
    // positions. Tantivy's `PhraseQuery` takes one term per offset, so an
    // expanded phrase would be read as a longer run of consecutive words
    // and match nothing at all. Somebody quoting a phrase asked for those
    // words, so that is what they get. ADR 0005 says so out loud.
    let f = open(
        schema(gear(), "gear"),
        &[("1", "a thin laptop case"), ("2", "a notebook case")],
    );
    let phrase = |text: &str| {
        f.matching(&Query::Phrase {
            field: "body".into(),
            text: text.into(),
            slop: 0,
            boost: None,
            options: Default::default(),
        })
    };
    assert_eq!(phrase("notebook case"), ["2"], "the literal phrase");
    assert_eq!(phrase("laptop case"), ["1"], "and the other literal phrase");

    // The same two words outside a phrase do expand, which is the contrast
    // that makes the rule learnable.
    assert_eq!(
        f.hits("notebook"),
        ["1", "2"],
        "a plain match still expands"
    );
}

/// A word and its synonyms are one word: any of them satisfies `and`, and
/// matching two of them is not matching two words.
#[test]
fn a_word_and_its_synonyms_count_once() {
    let f = open(
        schema(gear(), "gear"),
        &[
            ("1", "cheap ultrabook"),
            ("2", "laptop notebook"),
            ("3", "cheap chair"),
        ],
    );
    let of = |operator: Option<&str>, minimum: Option<i64>| Query::Match {
        field: "body".into(),
        text: "cheap laptop".into(),
        operator: operator.map(str::to_string),
        fuzziness: None,
        boost: None,
        minimum_should_match: minimum.map(wagon_core::query::MinimumShouldMatch::Count),
        options: Default::default(),
    };
    assert_eq!(f.matching(&of(None, None)), ["1", "2", "3"]);
    assert_eq!(f.matching(&of(Some("and"), None)), ["1"]);
    assert_eq!(f.matching(&of(None, Some(2))), ["1"]);
}
