//! The query suite: every shape both engines support, written twice.
//!
//! Each case carries the Wagon `SearchRequest` body and the OpenSearch search
//! body that is meant to be equivalent, plus how the two results should be
//! compared. Where the two engines cannot be made equivalent, the case carries
//! a `note` saying so and the report prints it next to the numbers rather than
//! quietly dropping the case.

use serde_json::{json, Value};
use std::collections::HashMap;
use wagon_core::schema::IndexSchema;

use crate::corpus::Doc;

/// How a case's two result sets are compared.
#[derive(Debug, Clone, PartialEq)]
pub enum Compare {
    /// Scores do not matter: the engines must return the *same documents* and
    /// the same total. Any difference here is a real bug, not a tuning
    /// question, and the report says so loudly.
    ExactSet,
    /// Sort order is fully determined by the request, so the id lists must
    /// match position for position.
    ExactOrder,
    /// Relevance ranking. Scores will differ by design; the question is
    /// whether the order agrees.
    Rank,
    /// A collapsed page: compared on the sequence of group keys, not on which
    /// document each engine chose to represent its group.
    CollapseGroups { key: String },
    /// Aggregation results, normalised per shape before comparing.
    Agg(Vec<(String, AggShape)>),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AggShape {
    /// `{"buckets":[{"key":..,"doc_count":..}]}`
    Terms,
    /// `{"buckets":[{..,"doc_count":..}]}` compared by position.
    Range,
    /// `{"value": n}`
    SingleValue,
    /// `{"count","min","max","sum","avg"}`
    Stats,
    /// `{"doc_count": n, <sub-aggs>}`
    Filter(Box<Vec<(String, AggShape)>>),
}

#[derive(Debug, Clone)]
pub struct Case {
    pub name: String,
    /// The query shape, for grouping in the report.
    pub shape: &'static str,
    pub compare: Compare,
    /// Body for `POST /v1/indices/{index}/_search`.
    pub wagon: Value,
    /// Body for `POST /{index}/_search`.
    pub os: Value,
    /// A known, documented reason the two cannot be exactly equivalent.
    pub note: Option<String>,
}

// ------------------------------------------------------------------ probes ---

/// Concrete query terms drawn from the corpus that is actually loaded.
///
/// Hard-coding query text would mean the quick (demo corpus) and full
/// (synthetic corpus) runs test different things, and a query that matches
/// nothing compares two empty result sets, which proves nothing. So the probes
/// are measured from the corpus: the most common token per language, a bigram
/// that really occurs, a tag that is really used, and so on.
#[derive(Debug, Clone)]
pub struct Probes {
    /// Most frequent token per language.
    pub top_term: HashMap<String, String>,
    /// A middling-frequency token per language.
    pub mid_term: HashMap<String, String>,
    /// Two *different* tokens that occur adjacently, per language.
    pub phrase: HashMap<String, String>,
    /// A bigram of the same token twice, per language, where the corpus has
    /// one. Degenerate as a query, but it is where the two engines' sloppy
    /// phrase matching comes apart, so it gets its own case.
    pub repeated_phrase: HashMap<String, String>,
    /// A token at least 6 characters long, and the same token with one
    /// character deleted — edit distance exactly 1.
    pub fuzzy: HashMap<String, (String, String)>,
    pub languages: Vec<String>,
    pub tag: String,
    pub tag_mixed_case: Option<String>,
    pub category: Option<String>,
    pub author_id: String,
    pub author_prefix: String,
    pub date_lo: i64,
    pub date_hi: i64,
}

fn tokens(s: &str) -> Vec<String> {
    s.split(|c: char| !c.is_alphanumeric() && !is_indic_mark(c))
        .filter(|t| !t.is_empty())
        .map(|t| t.to_lowercase())
        .collect()
}

/// Combining marks and viramas are part of the word in Indic scripts; splitting
/// on them is exactly the tokenisation bug the Wagon README calls out, and the
/// probe builder must not make it.
fn is_indic_mark(c: char) -> bool {
    matches!(c as u32, 0x0900..=0x0D7F)
}

impl Probes {
    pub fn from_corpus(docs: &[Doc]) -> Probes {
        let mut doc_freq: HashMap<String, HashMap<String, usize>> = HashMap::new();
        let mut bigram_freq: HashMap<String, HashMap<String, usize>> = HashMap::new();
        let mut tag_freq: HashMap<String, usize> = HashMap::new();
        let mut category_freq: HashMap<String, usize> = HashMap::new();
        let mut author_freq: HashMap<String, usize> = HashMap::new();
        let mut dates: Vec<i64> = Vec::new();
        let mut languages: Vec<String> = Vec::new();

        for d in docs {
            let lang = d
                .get("language")
                .and_then(|v| v.as_str())
                .unwrap_or("en")
                .to_string();
            if !languages.contains(&lang) {
                languages.push(lang.clone());
            }
            let body = d.get("body").and_then(|v| v.as_str()).unwrap_or("");
            let title = d.get("title").and_then(|v| v.as_str()).unwrap_or("");
            let toks = tokens(body);
            let per_doc: std::collections::HashSet<&String> = toks.iter().collect();
            let entry = doc_freq.entry(lang.clone()).or_default();
            for t in per_doc {
                *entry.entry(t.clone()).or_default() += 1;
            }
            let bg = bigram_freq.entry(lang.clone()).or_default();
            for w in toks.windows(2) {
                *bg.entry(format!("{} {}", w[0], w[1])).or_default() += 1;
            }
            // Titles contribute to the token pool too, so phrase-prefix has
            // something to lead with.
            let tt = tokens(title);
            let entry = doc_freq.entry(lang.clone()).or_default();
            for t in tt {
                entry.entry(t).or_default();
            }

            if let Some(tags) = d.get("tags").and_then(|v| v.as_array()) {
                for t in tags {
                    if let Some(s) = t.as_str() {
                        *tag_freq.entry(s.to_string()).or_default() += 1;
                    }
                }
            }
            if let Some(c) = d.get("category").and_then(|v| v.as_str()) {
                *category_freq.entry(c.to_string()).or_default() += 1;
            }
            if let Some(a) = d.get("author_id").and_then(|v| v.as_str()) {
                *author_freq.entry(a.to_string()).or_default() += 1;
            }
            if let Some(ts) = d.get("created_at").and_then(|v| v.as_i64()) {
                dates.push(ts);
            }
        }
        languages.sort();

        let most_common = |m: &HashMap<String, usize>| -> Option<String> {
            let mut v: Vec<(&String, &usize)> = m.iter().collect();
            v.sort_by(|a, b| b.1.cmp(a.1).then_with(|| a.0.cmp(b.0)));
            v.first().map(|(k, _)| (*k).clone())
        };

        let mut top_term = HashMap::new();
        let mut mid_term = HashMap::new();
        let mut fuzzy = HashMap::new();
        for (lang, counts) in &doc_freq {
            let mut ranked: Vec<(&String, &usize)> = counts.iter().collect();
            ranked.sort_by(|a, b| b.1.cmp(a.1).then_with(|| a.0.cmp(b.0)));
            if let Some((t, _)) = ranked.first() {
                top_term.insert(lang.clone(), (*t).clone());
            }
            if let Some((t, _)) = ranked.get(ranked.len() / 4) {
                mid_term.insert(lang.clone(), (*t).clone());
            }
            // A frequent token long enough to tolerate one edit, and that
            // token with its fourth character removed.
            if let Some((t, _)) = ranked.iter().find(|(t, _)| t.chars().count() >= 6) {
                let chars: Vec<char> = t.chars().collect();
                let typo: String = chars
                    .iter()
                    .enumerate()
                    .filter(|(i, _)| *i != 3)
                    .map(|(_, c)| *c)
                    .collect();
                fuzzy.insert(lang.clone(), ((*t).clone(), typo));
            }
        }

        let mut phrase = HashMap::new();
        let mut repeated_phrase = HashMap::new();
        for (lang, counts) in &bigram_freq {
            let mut ranked: Vec<(&String, &usize)> = counts.iter().collect();
            ranked.sort_by(|a, b| b.1.cmp(a.1).then_with(|| a.0.cmp(b.0)));
            let halves = |p: &str| -> Option<(String, String)> {
                p.split_once(' ')
                    .map(|(a, b)| (a.to_string(), b.to_string()))
            };
            // The commonest bigram in a corpus with a skewed vocabulary is
            // often the commonest word twice. That is a degenerate phrase
            // query and a poor representative of the shape, so the ordinary
            // phrase cases take the commonest bigram of two *different*
            // tokens, and the repeated one gets a case of its own.
            if let Some((p, _)) = ranked
                .iter()
                .find(|(p, n)| **n >= 2 && halves(p).map(|(a, b)| a != b).unwrap_or(false))
            {
                phrase.insert(lang.clone(), (*p).clone());
            }
            if let Some((p, _)) = ranked
                .iter()
                .find(|(p, n)| **n >= 2 && halves(p).map(|(a, b)| a == b).unwrap_or(false))
            {
                repeated_phrase.insert(lang.clone(), (*p).clone());
            }
        }

        dates.sort_unstable();
        let (date_lo, date_hi) = if dates.is_empty() {
            (0, 0)
        } else {
            (dates[dates.len() / 4], dates[(dates.len() * 3) / 4])
        };

        let tag = most_common(&tag_freq).unwrap_or_else(|| "rust".into());
        let tag_mixed_case = tag_freq
            .keys()
            .find(|t| t.chars().any(|c| c.is_uppercase()))
            .cloned();
        let author_id = most_common(&author_freq).unwrap_or_else(|| "a000".into());
        let author_prefix = author_id.chars().take(2).collect();

        Probes {
            top_term,
            mid_term,
            phrase,
            repeated_phrase,
            fuzzy,
            languages,
            tag,
            tag_mixed_case,
            category: most_common(&category_freq),
            author_id,
            author_prefix,
            date_lo,
            date_hi,
        }
    }

    fn term(&self, lang: &str) -> Option<&String> {
        self.top_term.get(lang)
    }
}

// ------------------------------------------------------------------- suite ---

/// How many hits an exact-set case asks for. Deliberately larger than any
/// top-k the rank cases use: if two engines disagree on a filter, the
/// disagreement is usually not in the first ten documents.
pub const EXACT_SET_SIZE: usize = 200;
/// Hits a rank case asks for.
pub const RANK_SIZE: usize = 50;

struct Builder<'a> {
    schema: &'a IndexSchema,
    cases: Vec<Case>,
    skipped: Vec<(String, String)>,
}

impl Builder<'_> {
    fn has(&self, fields: &[&str]) -> Option<String> {
        for f in fields {
            if self.schema.field(f).is_none() {
                return Some((*f).to_string());
            }
        }
        None
    }

    #[allow(clippy::too_many_arguments)]
    fn push(
        &mut self,
        name: &str,
        shape: &'static str,
        needs: &[&str],
        compare: Compare,
        wagon: Value,
        os: Value,
        note: Option<&str>,
    ) {
        if let Some(missing) = self.has(needs) {
            self.skipped.push((
                name.to_string(),
                format!("the active schema has no field {missing:?}"),
            ));
            return;
        }
        self.cases.push(Case {
            name: name.to_string(),
            shape,
            compare,
            wagon,
            os,
            note: note.map(|s| s.to_string()),
        });
    }

    /// A filter-only case: the same predicate on both engines, sorted by id so
    /// the comparison is order-independent in substance and exact in form.
    fn filter(&mut self, name: &str, shape: &'static str, needs: &[&str], k: Value, o: Value) {
        self.filter_noted(name, shape, needs, k, o, None);
    }

    fn filter_noted(
        &mut self,
        name: &str,
        shape: &'static str,
        needs: &[&str],
        k: Value,
        o: Value,
        note: Option<&str>,
    ) {
        // The page of ids is capped, so on a 50 000-document corpus a filter
        // could differ by one document deep in the set and still look
        // identical. The fingerprint closes that: an exact aggregate over
        // *every* matching document, computed by each engine independently.
        // Two sets with the same size, the same oldest and newest document
        // and the same sum of timestamps are the same set in all but the most
        // contrived case, and a single swapped document moves the sum by
        // around a trillion.
        let wagon = json!({
            "query": {"type": "bool", "filter": [k]},
            "size": EXACT_SET_SIZE,
            "sort": [{"field": "id", "desc": false}],
            "source": ["id"],
            "track_total_hits": true,
            "aggs": {"_fingerprint": {"type": "stats", "field": "created_at"}}
        });
        let os = json!({
            "query": {"bool": {"filter": [o]}},
            "size": EXACT_SET_SIZE,
            "sort": [{"id": "asc"}],
            "_source": ["id"],
            "track_total_hits": true,
            "aggs": {"_fingerprint": {"stats": {"field": "created_at"}}}
        });
        let mut needs = needs.to_vec();
        if !needs.contains(&"created_at") {
            needs.push("created_at");
        }
        self.push(name, shape, &needs, Compare::ExactSet, wagon, os, note);
    }

    /// A scored case: no sort, so relevance decides the order.
    fn rank(&mut self, name: &str, shape: &'static str, needs: &[&str], k: Value, o: Value) {
        self.rank_noted(name, shape, needs, k, o, None);
    }

    fn rank_noted(
        &mut self,
        name: &str,
        shape: &'static str,
        needs: &[&str],
        k: Value,
        o: Value,
        note: Option<&str>,
    ) {
        let wagon = json!({
            "query": k,
            "size": RANK_SIZE,
            "source": ["id"],
            "track_total_hits": true
        });
        let os = json!({
            "query": o,
            "size": RANK_SIZE,
            "_source": ["id"],
            "track_total_hits": true
        });
        self.push(name, shape, needs, Compare::Rank, wagon, os, note);
    }
}

/// Build the suite for the schema and corpus actually in use.
///
/// Returns the cases and, separately, the cases that were skipped with the
/// reason — a skipped case is reported, never silently dropped.
pub fn build(schema: &IndexSchema, probes: &Probes) -> (Vec<Case>, Vec<(String, String)>) {
    let mut b = Builder {
        schema,
        cases: Vec::new(),
        skipped: Vec::new(),
    };

    // ---------------------------------------------------------- filters ---

    b.filter(
        "term_keyword",
        "term",
        &["language"],
        json!({"type": "term", "field": "language", "value": "te"}),
        json!({"term": {"language": "te"}}),
    );
    b.filter(
        "term_bool",
        "term",
        &["published"],
        json!({"type": "term", "field": "published", "value": true}),
        json!({"term": {"published": true}}),
    );
    b.filter(
        "term_multivalued_keyword",
        "term",
        &["tags"],
        json!({"type": "term", "field": "tags", "value": probes.tag}),
        json!({"term": {"tags": probes.tag}}),
    );
    b.filter(
        "terms_list",
        "terms",
        &["tags"],
        json!({"type": "terms", "field": "tags", "values": [probes.tag, "howto", "release"]}),
        json!({"terms": {"tags": [probes.tag, "howto", "release"]}}),
    );
    b.filter(
        "terms_empty",
        "terms",
        &["tags"],
        json!({"type": "terms", "field": "tags", "values": []}),
        json!({"terms": {"tags": []}}),
    );
    b.filter(
        "range_date",
        "range",
        &["created_at"],
        json!({"type": "range", "field": "created_at", "gte": probes.date_lo, "lt": probes.date_hi}),
        json!({"range": {"created_at": {"gte": probes.date_lo, "lt": probes.date_hi}}}),
    );
    b.filter(
        "range_numeric",
        "range",
        &["word_count"],
        json!({"type": "range", "field": "word_count", "gte": 20, "lte": 30}),
        json!({"range": {"word_count": {"gte": 20, "lte": 30}}}),
    );
    b.filter(
        "range_float_open",
        "range",
        &["rating"],
        json!({"type": "range", "field": "rating", "gt": 4.0}),
        json!({"range": {"rating": {"gt": 4.0}}}),
    );
    b.filter(
        "exists_sparse_keyword",
        "exists",
        &["region"],
        json!({"type": "exists", "field": "region"}),
        json!({"exists": {"field": "region"}}),
    );
    b.filter(
        "exists_sparse_date",
        "exists",
        &["updated_at"],
        json!({"type": "exists", "field": "updated_at"}),
        json!({"exists": {"field": "updated_at"}}),
    );
    b.filter(
        "exists_dense_field",
        "exists",
        &["title"],
        json!({"type": "exists", "field": "title"}),
        json!({"exists": {"field": "title"}}),
    );
    b.filter(
        "prefix_keyword",
        "prefix",
        &["author_id"],
        json!({"type": "prefix", "field": "author_id", "value": probes.author_prefix}),
        json!({"prefix": {"author_id": {"value": probes.author_prefix}}}),
    );
    if let Some(mixed) = &probes.tag_mixed_case {
        let lowered = mixed.to_lowercase();
        let frag: String = lowered.chars().take(4).collect();
        let shouted = frag.to_uppercase();
        b.filter_noted(
            "prefix_keyword_case_insensitive",
            "prefix",
            &["tags"],
            json!({"type": "prefix", "field": "tags", "value": shouted, "case_insensitive": true}),
            json!({"prefix": {"tags": {"value": shouted, "case_insensitive": true}}}),
            Some(
                "Wagon indexes a folded subfield for a `lowercase` keyword and matches the \
                 pattern against it; OpenSearch folds the pattern at query time against the \
                 verbatim keyword. Same intent, different mechanism.",
            ),
        );
    }
    b.filter(
        "wildcard_keyword",
        "wildcard",
        &["author_id"],
        json!({"type": "wildcard", "field": "author_id", "pattern": "a*7"}),
        json!({"wildcard": {"author_id": {"value": "a*7"}}}),
    );
    b.filter(
        "wildcard_single_char",
        "wildcard",
        &["author_id"],
        json!({"type": "wildcard", "field": "author_id", "pattern": "a0?3"}),
        json!({"wildcard": {"author_id": {"value": "a0?3"}}}),
    );
    b.filter(
        "regexp_keyword",
        "regexp",
        &["author_id"],
        json!({"type": "regexp", "field": "author_id", "pattern": "a0[0-4][0-9]"}),
        json!({"regexp": {"author_id": {"value": "a0[0-4][0-9]"}}}),
    );
    b.filter(
        "bool_filter_must_not",
        "bool",
        &["language", "created_at", "published"],
        json!({"type": "bool",
               "filter": [{"type": "range", "field": "created_at", "gte": probes.date_lo}],
               "must_not": [{"type": "term", "field": "language", "value": "en"}],
               "must": [{"type": "term", "field": "published", "value": true}]}),
        json!({"bool": {
               "filter": [{"range": {"created_at": {"gte": probes.date_lo}}}],
               "must_not": [{"term": {"language": "en"}}],
               "must": [{"term": {"published": true}}]}}),
    );

    // --------------------------------------------------------- full text ---

    for lang in &probes.languages {
        if let Some(term) = probes.term(lang) {
            b.rank(
                &format!("match_{lang}"),
                "match",
                &["body"],
                json!({"type": "match", "field": "body", "text": term}),
                json!({"match": {"body": {"query": term}}}),
            );
        }
    }

    if let (Some(a), Some(c)) = (probes.term("en"), probes.mid_term.get("en")) {
        let both = format!("{a} {c}");
        b.rank(
            "match_operator_or",
            "match",
            &["body"],
            json!({"type": "match", "field": "body", "text": both, "operator": "or"}),
            json!({"match": {"body": {"query": both, "operator": "or"}}}),
        );
        b.rank(
            "match_operator_and",
            "match",
            &["body"],
            json!({"type": "match", "field": "body", "text": both, "operator": "and"}),
            json!({"match": {"body": {"query": both, "operator": "and"}}}),
        );
        b.rank(
            "multi_match_boosted",
            "multi_match",
            &["title", "body"],
            json!({"type": "multi_match",
                   "fields": [{"field": "title", "boost": 2.0}, {"field": "body", "boost": 1.0}],
                   "text": both}),
            json!({"multi_match": {"query": both, "fields": ["title^2", "body"]}}),
        );
        b.rank_noted(
            "multi_match_tie_breaker",
            "multi_match",
            &["title", "body"],
            json!({"type": "multi_match",
                   "fields": [{"field": "title", "boost": 2.0}, {"field": "body", "boost": 1.0}],
                   "text": both, "tie_breaker": 0.3}),
            json!({"multi_match": {"query": both, "fields": ["title^2", "body"],
                                   "type": "best_fields", "tie_breaker": 0.3}}),
            Some(
                "Wagon always uses dis-max when `tie_breaker` is set; OpenSearch's default \
                 multi_match type is `best_fields`, which is dis-max, so these line up — but \
                 OpenSearch's other multi_match types have no Wagon counterpart.",
            ),
        );
    }

    for lang in ["en", "te"] {
        if let Some(p) = probes.phrase.get(lang) {
            b.rank(
                &format!("phrase_{lang}"),
                "phrase",
                &["body"],
                json!({"type": "phrase", "field": "body", "text": p}),
                json!({"match_phrase": {"body": {"query": p}}}),
            );
            b.rank_noted(
                &format!("phrase_slop_{lang}"),
                "phrase",
                &["body"],
                json!({"type": "phrase", "field": "body", "text": p, "slop": 2}),
                json!({"match_phrase": {"body": {"query": p, "slop": 2}}}),
                Some(
                    "KNOWN DIVERGENCE in ranking, not in matching. For a phrase of two \
                     DIFFERENT tokens the two engines match exactly the same documents at \
                     every slop — the totals in the table above agree — but they order them \
                     differently, because Wagon prices a sloppy match more cheaply than \
                     Lucene does. Reduced to a six-document index holding `alpha beta`, \
                     `alpha x beta`, `alpha x y beta`, `alpha x y z beta` and `beta alpha`, \
                     and querying `\"alpha beta\"` at slop 3, the scores are: exact 0.1797 \
                     on both; gap of one 0.1574 (Wagon) against 0.1038 (OpenSearch); gap of \
                     two 0.1400 against 0.0654; gap of three 0.1261 against 0.0444. Two \
                     things follow. Wagon's penalty for distance is far gentler than \
                     Lucene's `1/(1 + distance)`, so a loose match stays near an exact one. \
                     And Wagon scores the TRANSPOSED `beta alpha` at 0.1797 — identical to \
                     the exact phrase, and above every gapped match — where OpenSearch \
                     charges the transposition and scores it 0.0947, below the gap of one. \
                     A user who sorts by relevance will see a different page 1 for any \
                     sloppy phrase. Measured, not gated.",
                ),
            );
        }
    }

    for lang in ["en", "te"] {
        if let Some(p) = probes.repeated_phrase.get(lang) {
            b.rank_noted(
                &format!("phrase_slop_repeated_term_{lang}"),
                "phrase",
                &["body"],
                json!({"type": "phrase", "field": "body", "text": p, "slop": 2}),
                json!({"match_phrase": {"body": {"query": p, "slop": 2}}}),
                Some(
                    "KNOWN DIVERGENCE, and a Wagon bug rather than a design choice. For a \
                     phrase whose terms are the same token repeated, Wagon matches any \
                     document holding two occurrences at any distance once `slop` is \
                     non-zero, ignoring the slop value; OpenSearch honours it. Reduced to a \
                     five-document index: querying `\"aa aa\"` at slop 1, OpenSearch \
                     matches `aa aa` and `aa x aa` and not `aa x y aa`, while Wagon matches \
                     all three and `aa x y z aa` besides. A phrase of two different tokens \
                     behaves identically on both engines at every slop tested.",
                ),
            );
        }
    }

    if let Some(term) = probes.term("en") {
        let lead: String = term
            .chars()
            .take(term.chars().count().saturating_sub(1))
            .collect();
        if !lead.is_empty() {
            b.rank_noted(
                "phrase_prefix_title",
                "phrase_prefix",
                &["title"],
                json!({"type": "phrase_prefix", "field": "title", "text": lead}),
                json!({"match_phrase_prefix": {"title": {"query": lead}}}),
                Some(
                    "Wagon's `search_as_you_type` field indexes shingles and an edge-ngram \
                     subfield and the query uses them; OpenSearch runs `match_phrase_prefix` \
                     over the plain analysed field. Both are search-as-you-type; the term \
                     expansion differs, and OpenSearch caps it at `max_expansions` (50 by \
                     default) while Wagon does not.",
                ),
            );
        }
    }

    for lang in ["en", "te"] {
        if let Some((_full, typo)) = probes.fuzzy.get(lang) {
            b.rank_noted(
                &format!("fuzzy_term_{lang}"),
                "fuzzy",
                &["body"],
                json!({"type": "fuzzy", "field": "body", "value": typo,
                       "fuzziness": 1, "transpositions": true}),
                json!({"fuzzy": {"body": {"value": typo, "fuzziness": 1,
                                          "transpositions": true}}}),
                Some(
                    "Edit distance is pinned to 1 on both sides. The `AUTO` tiers differ \
                     between the engines (Wagon: 0 below 5 characters, 1 below 10, 2 at or \
                     above; OpenSearch: 0 below 3, 1 below 6, 2 at or above), so comparing \
                     AUTO against AUTO would compare two different queries — see the \
                     `fuzzy_auto_tiers` case.",
                ),
            );
            b.rank_noted(
                &format!("fuzzy_auto_tiers_{lang}"),
                "fuzzy",
                &["body"],
                json!({"type": "fuzzy", "field": "body", "value": typo,
                       "fuzziness": {"low": 5, "high": 10}}),
                json!({"fuzzy": {"body": {"value": typo, "fuzziness": "AUTO"}}}),
                Some(
                    "DELIBERATE MISMATCH, kept so the divergence is measured rather than \
                     assumed: each engine's own AUTO tiering, which is not the same tiering. \
                     A migration that relies on AUTO fuzziness will change behaviour.",
                ),
            );
            b.rank(
                &format!("match_fuzzy_{lang}"),
                "match",
                &["body"],
                json!({"type": "match", "field": "body", "text": typo, "fuzziness": 1}),
                json!({"match": {"body": {"query": typo, "fuzziness": 1}}}),
            );
        }
    }

    if let (Some(a), Some(bb)) = (probes.term("en"), probes.mid_term.get("en")) {
        let c = probes
            .mid_term
            .get("te")
            .cloned()
            .unwrap_or_else(|| a.clone());
        b.rank(
            "bool_should_msm_1",
            "bool",
            &["body"],
            json!({"type": "bool", "should": [
                    {"type": "match", "field": "body", "text": a},
                    {"type": "match", "field": "body", "text": bb},
                    {"type": "match", "field": "body", "text": c}],
                   "minimum_should_match": 1}),
            json!({"bool": {"should": [
                    {"match": {"body": a}},
                    {"match": {"body": bb}},
                    {"match": {"body": c}}],
                   "minimum_should_match": 1}}),
        );
        b.rank(
            "bool_should_msm_2",
            "bool",
            &["body"],
            json!({"type": "bool", "should": [
                    {"type": "match", "field": "body", "text": a},
                    {"type": "match", "field": "body", "text": bb},
                    {"type": "match", "field": "body", "text": c}],
                   "minimum_should_match": 2}),
            json!({"bool": {"should": [
                    {"match": {"body": a}},
                    {"match": {"body": bb}},
                    {"match": {"body": c}}],
                   "minimum_should_match": 2}}),
        );
        b.rank(
            "bool_must_with_filter",
            "bool",
            &["body", "language", "created_at"],
            json!({"type": "bool",
                   "must": [{"type": "match", "field": "body", "text": a}],
                   "filter": [{"type": "range", "field": "created_at", "gte": probes.date_lo}],
                   "must_not": [{"type": "term", "field": "language", "value": "hi"}]}),
            json!({"bool": {
                   "must": [{"match": {"body": a}}],
                   "filter": [{"range": {"created_at": {"gte": probes.date_lo}}}],
                   "must_not": [{"term": {"language": "hi"}}]}}),
        );
        b.rank(
            "const_score",
            "const_score",
            &["body"],
            json!({"type": "const_score",
                   "query": {"type": "match", "field": "body", "text": a}, "boost": 1.0}),
            json!({"constant_score": {"filter": {"match": {"body": a}}, "boost": 1.0}}),
        );
    }

    // -------------------------------------------- sorting and pagination ---

    b.push(
        "sort_date_desc",
        "sort",
        &["created_at", "published"],
        Compare::ExactOrder,
        json!({"query": {"type": "bool", "filter": [
                 {"type": "term", "field": "published", "value": true}]},
               "size": RANK_SIZE,
               "sort": [{"field": "created_at", "desc": true}, {"field": "id", "desc": false}],
               "source": ["id"], "track_total_hits": true}),
        json!({"query": {"bool": {"filter": [{"term": {"published": true}}]}},
               "size": RANK_SIZE,
               "sort": [{"created_at": "desc"}, {"id": "asc"}],
               "_source": ["id"], "track_total_hits": true}),
        None,
    );
    b.push(
        "sort_missing_last",
        "sort",
        &["updated_at"],
        Compare::ExactOrder,
        json!({"query": {"type": "match_all"},
               "size": RANK_SIZE,
               "sort": [{"field": "updated_at", "desc": false, "missing_last": true},
                        {"field": "id", "desc": false}],
               "source": ["id"], "track_total_hits": true}),
        json!({"query": {"match_all": {}},
               "size": RANK_SIZE,
               "sort": [{"updated_at": {"order": "asc", "missing": "_last"}}, {"id": "asc"}],
               "_source": ["id"], "track_total_hits": true}),
        Some(
            "Both are told explicitly where missing values go. The DEFAULTS differ: Wagon \
             sorts a missing value as the smallest possible (first ascending, last \
             descending), OpenSearch defaults to `_last` whichever way the sort runs. A \
             migration that never set `missing` will see a different page 1.",
        ),
    );
    b.push(
        "pagination_page_3",
        "pagination",
        &["created_at"],
        Compare::ExactOrder,
        json!({"query": {"type": "match_all"}, "from": 20, "size": 10,
               "sort": [{"field": "created_at", "desc": true}, {"field": "id", "desc": false}],
               "source": ["id"], "track_total_hits": true}),
        json!({"query": {"match_all": {}}, "from": 20, "size": 10,
               "sort": [{"created_at": "desc"}, {"id": "asc"}],
               "_source": ["id"], "track_total_hits": true}),
        None,
    );
    b.push(
        "pagination_deep_1000",
        "pagination",
        &["created_at"],
        Compare::ExactOrder,
        json!({"query": {"type": "match_all"}, "from": 1000, "size": 10,
               "sort": [{"field": "created_at", "desc": true}, {"field": "id", "desc": false}],
               "source": ["id"], "track_total_hits": true}),
        json!({"query": {"match_all": {}}, "from": 1000, "size": 10,
               "sort": [{"created_at": "desc"}, {"id": "asc"}],
               "_source": ["id"], "track_total_hits": true}),
        None,
    );

    // ------------------------------------------------------------ collapse ---

    if let Some(a) = probes.term("en") {
        b.push(
            "collapse_author",
            "collapse",
            &["author_id", "body"],
            Compare::CollapseGroups {
                key: "author_id".into(),
            },
            json!({"query": {"type": "match", "field": "body", "text": a},
                   "size": 20, "collapse": {"field": "author_id"},
                   "source": ["id", "author_id"], "track_total_hits": true}),
            json!({"query": {"match": {"body": a}},
                   "size": 20, "collapse": {"field": "author_id"},
                   "_source": ["id", "author_id"], "track_total_hits": true}),
            Some(
                "`total` means different things: OpenSearch reports matching documents, \
                 before collapsing. The comparison is on the sequence of group keys, \
                 because which document represents a group is settled by the sort's \
                 tie-break and the two engines break ties differently.",
            ),
        );
        b.push(
            "collapse_inner_hits",
            "collapse",
            &["author_id", "body"],
            Compare::CollapseGroups {
                key: "author_id".into(),
            },
            json!({"query": {"type": "match", "field": "body", "text": a},
                   "size": 20, "collapse": {"field": "author_id", "inner_hits": 3},
                   "source": ["id", "author_id"], "track_total_hits": true}),
            json!({"query": {"match": {"body": a}},
                   "size": 20,
                   "collapse": {"field": "author_id",
                                "inner_hits": {"name": "group", "size": 3}},
                   "_source": ["id", "author_id"], "track_total_hits": true}),
            Some(
                "Inner hits themselves are not compared: Wagon returns them inline on the \
                 hit, OpenSearch returns them under a named `inner_hits` block with its own \
                 total. Only the group sequence is compared.",
            ),
        );
    }

    // -------------------------------------------------------- aggregations ---

    b.push(
        "agg_terms_keyword",
        "agg_terms",
        &["language"],
        Compare::Agg(vec![("by_language".into(), AggShape::Terms)]),
        json!({"query": {"type": "match_all"}, "size": 0,
               "aggs": {"by_language": {"type": "terms", "field": "language", "size": 10}}}),
        json!({"query": {"match_all": {}}, "size": 0,
               "aggs": {"by_language": {"terms": {"field": "language", "size": 10}}}}),
        None,
    );
    b.push(
        "agg_terms_multivalued",
        "agg_terms",
        &["tags"],
        Compare::Agg(vec![("by_tag".into(), AggShape::Terms)]),
        json!({"query": {"type": "match_all"}, "size": 0,
               "aggs": {"by_tag": {"type": "terms", "field": "tags", "size": 20}}}),
        json!({"query": {"match_all": {}}, "size": 0,
               "aggs": {"by_tag": {"terms": {"field": "tags", "size": 20}}}}),
        None,
    );
    b.push(
        "agg_range",
        "agg_range",
        &["word_count"],
        Compare::Agg(vec![("buckets".into(), AggShape::Range)]),
        json!({"query": {"type": "match_all"}, "size": 0,
               "aggs": {"buckets": {"type": "range", "field": "word_count",
                        "ranges": [{"to": 20.0}, {"from": 20.0, "to": 35.0}, {"from": 35.0}]}}}),
        json!({"query": {"match_all": {}}, "size": 0,
               "aggs": {"buckets": {"range": {"field": "word_count",
                        "ranges": [{"to": 20.0}, {"from": 20.0, "to": 35.0}, {"from": 35.0}]}}}}),
        None,
    );
    b.push(
        "agg_cardinality",
        "agg_cardinality",
        &["author_id"],
        Compare::Agg(vec![("distinct_authors".into(), AggShape::SingleValue)]),
        json!({"query": {"type": "match_all"}, "size": 0,
               "aggs": {"distinct_authors": {"type": "cardinality", "field": "author_id"}}}),
        json!({"query": {"match_all": {}}, "size": 0,
               "aggs": {"distinct_authors": {"cardinality": {"field": "author_id"}}}}),
        Some(
            "Wagon's cardinality is exact by construction. OpenSearch's is a HyperLogLog++ \
             estimate that happens to be exact below its precision threshold (40 000 by \
             default). Agreement here is not evidence that it agrees at high cardinality.",
        ),
    );
    b.push(
        "agg_value_count_sparse",
        "agg_value_count",
        &["region"],
        Compare::Agg(vec![("region_values".into(), AggShape::SingleValue)]),
        json!({"query": {"type": "match_all"}, "size": 0,
               "aggs": {"region_values": {"type": "value_count", "field": "region"}}}),
        json!({"query": {"match_all": {}}, "size": 0,
               "aggs": {"region_values": {"value_count": {"field": "region"}}}}),
        None,
    );
    b.push(
        "agg_value_count_multivalued",
        "agg_value_count",
        &["tags"],
        Compare::Agg(vec![("tag_values".into(), AggShape::SingleValue)]),
        json!({"query": {"type": "match_all"}, "size": 0,
               "aggs": {"tag_values": {"type": "value_count", "field": "tags"}}}),
        json!({"query": {"match_all": {}}, "size": 0,
               "aggs": {"tag_values": {"value_count": {"field": "tags"}}}}),
        None,
    );
    b.push(
        "agg_stats",
        "agg_stats",
        &["rating"],
        Compare::Agg(vec![("rating_stats".into(), AggShape::Stats)]),
        json!({"query": {"type": "match_all"}, "size": 0,
               "aggs": {"rating_stats": {"type": "stats", "field": "rating"}}}),
        json!({"query": {"match_all": {}}, "size": 0,
               "aggs": {"rating_stats": {"stats": {"field": "rating"}}}}),
        None,
    );
    b.push(
        "agg_stats_date",
        "agg_stats",
        &["created_at"],
        Compare::Agg(vec![("created_stats".into(), AggShape::Stats)]),
        json!({"query": {"type": "match_all"}, "size": 0,
               "aggs": {"created_stats": {"type": "stats", "field": "created_at"}}}),
        json!({"query": {"match_all": {}}, "size": 0,
               "aggs": {"created_stats": {"stats": {"field": "created_at"}}}}),
        None,
    );
    b.push(
        "agg_filter_nested",
        "agg_filter",
        &["language", "tags"],
        Compare::Agg(vec![(
            "english".into(),
            AggShape::Filter(Box::new(vec![("by_tag".into(), AggShape::Terms)])),
        )]),
        json!({"query": {"type": "match_all"}, "size": 0,
               "aggs": {"english": {
                   "type": "filter",
                   "query": {"type": "term", "field": "language", "value": "en"},
                   "aggs": {"by_tag": {"type": "terms", "field": "tags", "size": 5}}}}}),
        json!({"query": {"match_all": {}}, "size": 0,
               "aggs": {"english": {
                   "filter": {"term": {"language": "en"}},
                   "aggs": {"by_tag": {"terms": {"field": "tags", "size": 5}}}}}}),
        None,
    );
    b.push(
        "agg_with_query",
        "agg_terms",
        &["language", "category"],
        Compare::Agg(vec![("by_category".into(), AggShape::Terms)]),
        json!({"query": {"type": "term", "field": "language", "value": "en"}, "size": 0,
               "aggs": {"by_category": {"type": "terms", "field": "category", "size": 10}}}),
        json!({"query": {"term": {"language": "en"}}, "size": 0,
               "aggs": {"by_category": {"terms": {"field": "category", "size": 10}}}}),
        None,
    );

    (b.cases, b.skipped)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::corpus;

    #[test]
    fn probes_come_from_the_corpus() {
        let docs = corpus::generate(2_000, 5);
        let p = Probes::from_corpus(&docs);
        assert_eq!(p.languages.len(), corpus::LANGUAGES.len());
        for lang in corpus::LANGUAGES {
            assert!(p.top_term.contains_key(lang), "no top term for {lang}");
        }
        assert!(p.date_lo < p.date_hi);
        assert!(p.author_id.starts_with('a'));
        assert!(p.tag_mixed_case.is_some());
    }

    #[test]
    fn the_phrase_probe_uses_two_different_tokens() {
        // The commonest bigram in a skewed corpus is usually the commonest
        // word twice, which is a degenerate phrase query and the one place
        // the two engines' sloppy matching disagrees. The ordinary phrase
        // cases must not be built on it.
        let docs = corpus::generate(3_000, 9);
        let p = Probes::from_corpus(&docs);
        for (lang, phrase) in &p.phrase {
            let (a, b) = phrase.split_once(' ').expect("a bigram has two halves");
            assert_ne!(a, b, "phrase probe for {lang} repeats a token: {phrase:?}");
        }
        for (lang, phrase) in &p.repeated_phrase {
            let (a, b) = phrase.split_once(' ').expect("a bigram has two halves");
            assert_eq!(
                a, b,
                "repeated probe for {lang} is not repeated: {phrase:?}"
            );
        }
        assert!(!p.repeated_phrase.is_empty());
    }

    #[test]
    fn indic_tokens_are_not_split_at_vowel_signs() {
        // One Telugu word, one token. Splitting it would be the exact bug the
        // README says Wagon avoids, and would make every Indic probe useless.
        assert_eq!(tokens("పనిచేస్తుంది"), vec!["పనిచేస్తుంది".to_string()]);
        assert_eq!(tokens("hello, world"), vec!["hello", "world"]);
    }

    #[test]
    fn the_full_schema_yields_every_shape() {
        let docs = corpus::generate(2_000, 5);
        let p = Probes::from_corpus(&docs);
        let schema = corpus::wagon_schema("parity_posts");
        let (cases, skipped) = build(&schema, &p);
        assert!(
            skipped.is_empty(),
            "skipped on the full schema: {skipped:?}"
        );
        let shapes: std::collections::HashSet<&str> = cases.iter().map(|c| c.shape).collect();
        for want in [
            "term",
            "terms",
            "range",
            "exists",
            "match",
            "multi_match",
            "phrase",
            "phrase_prefix",
            "prefix",
            "fuzzy",
            "wildcard",
            "regexp",
            "bool",
            "const_score",
            "sort",
            "pagination",
            "collapse",
            "agg_terms",
            "agg_range",
            "agg_cardinality",
            "agg_value_count",
            "agg_stats",
            "agg_filter",
        ] {
            assert!(shapes.contains(want), "no case for shape {want}");
        }
        let names: std::collections::HashSet<&str> =
            cases.iter().map(|c| c.name.as_str()).collect();
        assert_eq!(names.len(), cases.len(), "duplicate case names");
    }

    #[test]
    fn a_narrower_schema_skips_rather_than_fails() {
        let docs = corpus::generate(500, 5);
        let p = Probes::from_corpus(&docs);
        let mut schema = corpus::wagon_schema("parity_posts");
        schema.fields.retain(|f| f.name != "rating");
        let (cases, skipped) = build(&schema, &p);
        assert!(cases.iter().all(|c| c.name != "agg_stats"));
        assert!(skipped.iter().any(|(n, _)| n == "agg_stats"));
        assert!(skipped.iter().any(|(n, _)| n == "range_float_open"));
    }
}
