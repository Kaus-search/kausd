//! The corpus: a deterministic synthetic dataset, the Wagon schema it is loaded
//! into, and the OpenSearch mapping derived from that schema.
//!
//! Determinism is the point. The generator is seeded and uses its own PRNG, so
//! the same `--seed` and `--docs` produce byte-identical documents on any
//! machine and any run — a benchmark whose corpus drifts between runs cannot
//! be compared against its own history.

use serde_json::{json, Map, Value};
use wagon_core::schema::{CounterDef, CounterType, FieldDef, FieldType, IndexSchema};

/// A document, flat, ready to send to either engine.
pub type Doc = Map<String, Value>;

/// splitmix64. Small, fast, and reproducible without pulling in a crate that is
/// not already in the workspace.
pub struct Rng(u64);

impl Rng {
    pub fn new(seed: u64) -> Self {
        Rng(seed)
    }

    pub fn next_u64(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    /// Uniform in `0..n`.
    pub fn below(&mut self, n: usize) -> usize {
        if n == 0 {
            return 0;
        }
        (self.next_u64() % n as u64) as usize
    }

    /// Uniform in `[0, 1)`.
    pub fn unit(&mut self) -> f64 {
        (self.next_u64() >> 11) as f64 / (1u64 << 53) as f64
    }

    /// Skewed towards 0, so a handful of terms are common and most are rare.
    /// Without this every term has the same document frequency and IDF — and
    /// then BM25 has nothing to tell apart, which would make the whole ranking
    /// comparison vacuous.
    pub fn skewed_below(&mut self, n: usize) -> usize {
        let u = self.unit();
        ((u * u * u) * n as f64) as usize % n.max(1)
    }
}

/// The languages in the corpus. Five Indic scripts plus English, because
/// correct UAX #29 segmentation of Indic text is one of the things Wagon claims
/// and one of the places a tokeniser difference would show up.
pub const LANGUAGES: [&str; 6] = ["te", "ta", "kn", "ml", "hi", "en"];

/// Per-language vocabulary. The first few entries of each list are drawn more
/// often than the rest (see [`Rng::skewed_below`]), which is what gives the
/// corpus a realistic spread of document frequencies.
fn vocabulary(language: &str) -> &'static [&'static str] {
    match language {
        "te" => &[
            "శోధన",
            "సూచిక",
            "పత్రం",
            "పదం",
            "భాష",
            "విలోమ",
            "యంత్రం",
            "వేగం",
            "డేటా",
            "సర్వర్",
            "ప్రశ్న",
            "ఫలితం",
            "క్రమం",
            "నిల్వ",
            "విభాగం",
            "కొత్త",
            "పాత",
            "మంచి",
            "చిన్న",
            "పెద్ద",
            "అధిక",
            "తక్కువ",
            "సమయం",
            "రోజు",
            "వారం",
            "నెల",
            "సంవత్సరం",
            "వినియోగదారు",
            "సందేశం",
            "చిత్రం",
            "వీడియో",
            "సంగీతం",
            "పుస్తకం",
            "వార్త",
            "కథ",
            "రచయిత",
            "శీర్షిక",
            "విషయం",
            "జాబితా",
            "సంఖ్య",
            "మార్పు",
            "నవీకరణ",
            "పనిచేస్తుంది",
            "అనుసంధానిస్తుంది",
        ],
        "ta" => &[
            "தேடல்",
            "அட்டவணை",
            "ஆவணம்",
            "சொல்",
            "மொழி",
            "தலைகீழ்",
            "பதிப்பு",
            "வேகம்",
            "தரவு",
            "சேவையகம்",
            "வினா",
            "முடிவு",
            "வரிசை",
            "சேமிப்பு",
            "பிரிவு",
            "புதிய",
            "பழைய",
            "நல்ல",
            "சிறிய",
            "பெரிய",
            "அதிக",
            "குறைவு",
            "நேரம்",
            "நாள்",
            "வாரம்",
            "மாதம்",
            "ஆண்டு",
            "பயனர்",
            "செய்தி",
            "படம்",
            "வீடியோ",
            "இசை",
            "புத்தகம்",
            "கதை",
            "எழுத்தாளர்",
            "தலைப்பு",
            "பட்டியல்",
            "எண்",
            "மாற்றம்",
            "புதுப்பிப்பு",
            "இணைக்கிறது",
            "ஒவ்வொரு",
        ],
        "kn" => &[
            "ಹುಡುಕಾಟ",
            "ಸೂಚಿ",
            "ದಾಖಲೆ",
            "ಪದ",
            "ಭಾಷೆ",
            "ವಿಲೋಮ",
            "ಎಂಜಿನ್",
            "ವೇಗ",
            "ದತ್ತಾಂಶ",
            "ಪರಿಚಾರಕ",
            "ಪ್ರಶ್ನೆ",
            "ಫಲಿತಾಂಶ",
            "ಕ್ರಮ",
            "ಸಂಗ್ರಹ",
            "ವಿಭಾಗ",
            "ಹೊಸ",
            "ಹಳೆಯ",
            "ಒಳ್ಳೆಯ",
            "ಸಣ್ಣ",
            "ದೊಡ್ಡ",
            "ಹೆಚ್ಚು",
            "ಕಡಿಮೆ",
            "ಸಮಯ",
            "ದಿನ",
            "ವಾರ",
            "ತಿಂಗಳು",
            "ವರ್ಷ",
            "ಬಳಕೆದಾರ",
            "ಸಂದೇಶ",
            "ಚಿತ್ರ",
            "ವೀಡಿಯೊ",
            "ಸಂಗೀತ",
            "ಪುಸ್ತಕ",
            "ಕಥೆ",
            "ಲೇಖಕ",
            "ಶೀರ್ಷಿಕೆ",
            "ಪಟ್ಟಿ",
            "ಸಂಖ್ಯೆ",
            "ಬದಲಾವಣೆ",
            "ನವೀಕರಣ",
            "ಜೋಡಿಸುತ್ತದೆ",
            "ಮಾಡುತ್ತದೆ",
        ],
        "ml" => &[
            "തിരയൽ",
            "സൂചിക",
            "രേഖ",
            "പദം",
            "ഭാഷ",
            "വിപരീത",
            "മലയാളം",
            "വേഗത",
            "ഡാറ്റ",
            "സെർവർ",
            "ചോദ്യം",
            "ഫലം",
            "ക്രമം",
            "സംഭരണം",
            "വിഭാഗം",
            "പുതിയ",
            "പഴയ",
            "നല്ല",
            "ചെറിയ",
            "വലിയ",
            "കൂടുതൽ",
            "കുറവ്",
            "സമയം",
            "ദിവസം",
            "ആഴ്ച",
            "മാസം",
            "വർഷം",
            "ഉപയോക്താവ്",
            "സന്ദേശം",
            "ചിത്രം",
            "വീഡിയോ",
            "സംഗീതം",
            "പുസ്തകം",
            "കഥ",
            "എഴുത്തുകാരൻ",
            "തലക്കെട്ട്",
            "പട്ടിക",
            "സംഖ്യ",
            "മാറ്റം",
            "പുതുക്കൽ",
            "ബന്ധിപ്പിക്കുന്നു",
            "അടങ്ങിയ",
        ],
        "hi" => &[
            "खोज",
            "सूचकांक",
            "दस्तावेज़",
            "शब्द",
            "भाषा",
            "व्युत्क्रमित",
            "संस्करण",
            "गति",
            "डेटा",
            "सर्वर",
            "प्रश्न",
            "परिणाम",
            "क्रम",
            "भंडारण",
            "विभाग",
            "नया",
            "पुराना",
            "अच्छा",
            "छोटा",
            "बड़ा",
            "अधिक",
            "कम",
            "समय",
            "दिन",
            "सप्ताह",
            "महीना",
            "वर्ष",
            "उपयोगकर्ता",
            "संदेश",
            "चित्र",
            "वीडियो",
            "संगीत",
            "पुस्तक",
            "कहानी",
            "लेखक",
            "शीर्षक",
            "सूची",
            "संख्या",
            "परिवर्तन",
            "अद्यतन",
            "जोड़ता",
            "प्रत्येक",
        ],
        _ => &[
            "search",
            "index",
            "document",
            "term",
            "language",
            "inverted",
            "engine",
            "speed",
            "data",
            "server",
            "query",
            "result",
            "order",
            "storage",
            "section",
            "new",
            "old",
            "good",
            "small",
            "large",
            "more",
            "less",
            "time",
            "day",
            "week",
            "month",
            "year",
            "user",
            "message",
            "image",
            "video",
            "music",
            "book",
            "story",
            "author",
            "title",
            "list",
            "number",
            "change",
            "update",
            "token",
            "ranking",
            "relevance",
            "cluster",
            "segment",
            "posting",
            "vector",
            "filter",
            "aggregate",
            "tokenisation",
        ],
    }
}

/// Author names are Latin script in every language, so prefix, wildcard and
/// multi-match cases have one field whose behaviour does not depend on which
/// script the document is in.
const AUTHOR_SURNAMES: [&str; 12] = [
    "Sharma", "Nair", "Babu", "Rao", "Menon", "Kumar", "Reddy", "Iyer", "Das", "Patel", "Bose",
    "Gupta",
];
const AUTHOR_GIVEN: [&str; 12] = [
    "Anita", "Meera", "Suresh", "Lakshmi", "Arjun", "Ravi", "Priya", "Vikram", "Deepa", "Rahul",
    "Sneha", "Kiran",
];

const TAGS: [&str; 14] = [
    "rust",
    "search",
    "indexing",
    "release",
    "howto",
    "telugu",
    "tamil",
    "kannada",
    "malayalam",
    "hindi",
    "english",
    "Performance",
    "Operations",
    "Ranking",
];

const CATEGORIES: [&str; 8] = [
    "news",
    "opinion",
    "tutorial",
    "release-notes",
    "interview",
    "review",
    "analysis",
    "announcement",
];

const REGIONS: [&str; 6] = ["south", "north", "east", "west", "central", "overseas"];

/// First instant in the corpus: 2024-01-01T00:00:00Z in epoch milliseconds.
pub const EPOCH_START_MS: i64 = 1_704_067_200_000;
/// Span of `created_at` values: 720 days.
pub const EPOCH_SPAN_MS: i64 = 720 * 24 * 60 * 60 * 1000;

/// Generate `n` documents from `seed`.
///
/// Every value is a pure function of the seed and the document's ordinal, so
/// two runs with the same arguments produce the same corpus.
/// Where a run's documents come from.
///
/// A benchmark corpus is read twice, once per engine, and at the sizes worth
/// measuring it cannot be held in memory beside the engines. So it is
/// described rather than materialised, and handed over as a fresh stream each
/// time it is needed.
pub enum Corpus {
    /// A corpus read from a file, small enough to hold. The demo corpus.
    Fixed(Vec<Doc>),
    /// A corpus the generator makes on demand, deterministic in `seed`.
    Generated { docs: usize, seed: u64 },
}

impl Corpus {
    /// How many documents this corpus holds.
    pub fn len(&self) -> usize {
        match self {
            Corpus::Fixed(docs) => docs.len(),
            Corpus::Generated { docs, .. } => *docs,
        }
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// The documents, from the beginning, without holding them.
    pub fn stream(&self) -> Box<dyn Iterator<Item = Doc> + '_> {
        match self {
            Corpus::Fixed(docs) => Box::new(docs.iter().cloned()),
            Corpus::Generated { docs, seed } => Box::new(stream(*docs, *seed)),
        }
    }

    /// The first `max` documents, for things that need to look at the corpus
    /// rather than load it: picking query terms, picking ids to bump.
    ///
    /// A sample, not the whole corpus, because the whole corpus may be a
    /// billion documents. The generator draws each document independently, so
    /// a prefix has the same shape as the whole: the terms that are common in
    /// it are the terms that are common everywhere. What a sample cannot give
    /// is an absolute frequency, and nothing here asks for one -- the suite
    /// compares the two engines against each other at run time, never against
    /// a count worked out here.
    pub fn sample(&self, max: usize) -> Vec<Doc> {
        self.stream().take(max).collect()
    }
}

/// The corpus as a stream, one document at a time.
///
/// Identical, document for document, to what [`generate`] returns for the same
/// `n` and `seed` -- it is the same loop -- but it never holds more than the
/// document it is handing over. A `Doc` is a `Map<String, Value>` of nineteen
/// fields, well over a kilobyte of heap once its keys and strings are counted,
/// so a corpus big enough to be worth measuring does not fit in memory beside
/// the engines it is meant to be measuring.
///
/// The generator is one rolling RNG, so it cannot be seeked: a caller that
/// needs the corpus twice -- once per engine -- asks for a fresh stream with
/// the same seed and gets the same documents in the same order.
pub fn stream(n: usize, seed: u64) -> impl Iterator<Item = Doc> {
    let mut rng = Rng::new(seed);
    (0..n).map(move |i| make_doc(&mut rng, i))
}

/// The corpus, all of it resident. Prefer [`stream`] for anything large.
pub fn generate(n: usize, seed: u64) -> Vec<Doc> {
    stream(n, seed).collect()
}

fn make_doc(rng: &mut Rng, i: usize) -> Doc {
    {
        let rng = &mut *rng;
        let language = LANGUAGES[rng.below(LANGUAGES.len())];
        let vocab = vocabulary(language);

        let title_len = 3 + rng.below(4);
        let title: Vec<&str> = (0..title_len)
            .map(|_| vocab[rng.skewed_below(vocab.len())])
            .collect();

        let body_len = 12 + rng.below(29);
        let body: Vec<&str> = (0..body_len)
            .map(|_| vocab[rng.skewed_below(vocab.len())])
            .collect();

        let author_n = rng.below(AUTHOR_GIVEN.len() * AUTHOR_SURNAMES.len());
        let given = AUTHOR_GIVEN[author_n % AUTHOR_GIVEN.len()];
        let surname = AUTHOR_SURNAMES[author_n / AUTHOR_GIVEN.len()];
        let author_id = format!("a{author_n:03}");

        let tag_count = 1 + rng.below(3);
        let mut tags: Vec<String> = Vec::with_capacity(tag_count);
        for _ in 0..tag_count {
            let t = TAGS[rng.skewed_below(TAGS.len())].to_string();
            if !tags.contains(&t) {
                tags.push(t);
            }
        }

        let created_at = EPOCH_START_MS + (rng.unit() * EPOCH_SPAN_MS as f64) as i64;

        let mut doc = Map::new();
        doc.insert("id".into(), json!(format!("d{i:07}")));
        doc.insert("title".into(), json!(title.join(" ")));
        doc.insert("body".into(), json!(body.join(" ")));
        doc.insert("author_id".into(), json!(author_id));
        doc.insert("author_name".into(), json!(format!("{given} {surname}")));
        doc.insert("tags".into(), json!(tags));
        doc.insert("language".into(), json!(language));
        doc.insert(
            "category".into(),
            json!(CATEGORIES[rng.skewed_below(CATEGORIES.len())]),
        );
        doc.insert("created_at".into(), json!(created_at));
        doc.insert("word_count".into(), json!(title_len + body_len));
        doc.insert(
            "rating".into(),
            json!((rng.unit() * 500.0).round() / 100.0), // 0.00 .. 5.00
        );
        doc.insert("published".into(), json!(rng.unit() < 0.85));

        // Two deliberately sparse fields, so `exists` has something to find and
        // so sorting has documents with no value for the key.
        if rng.unit() < 0.6 {
            doc.insert(
                "updated_at".into(),
                json!(created_at + (rng.unit() * 30.0 * 86_400_000.0) as i64),
            );
        }
        if rng.unit() < 0.75 {
            doc.insert("region".into(), json!(REGIONS[rng.below(REGIONS.len())]));
        }

        doc
    }
}

// ------------------------------------------------------------------ schema ---

fn text(analyzer: &str, sayt: bool) -> FieldType {
    FieldType::Text {
        analyzer: analyzer.to_string(),
        search_as_you_type: sayt,
        positions: true,
    }
}

fn field(name: &str, ftype: FieldType, fast: bool, multi: bool) -> FieldDef {
    FieldDef {
        name: name.to_string(),
        ftype,
        stored: true,
        indexed: true,
        fast,
        multi,
    }
}

/// The Wagon schema the synthetic corpus is loaded into.
pub fn wagon_schema(index: &str) -> IndexSchema {
    IndexSchema {
        streaming: None,
        analyzers: Vec::new(),
        name: index.to_string(),
        id_field: "id".to_string(),
        fields: vec![
            field("id", FieldType::Keyword { lowercase: false }, true, false),
            field("title", text("standard", true), false, false),
            field("body", text("standard", false), false, false),
            field(
                "author_id",
                FieldType::Keyword { lowercase: false },
                true,
                false,
            ),
            field("author_name", text("standard", true), false, false),
            field("tags", FieldType::Keyword { lowercase: true }, true, true),
            field(
                "language",
                FieldType::Keyword { lowercase: false },
                true,
                false,
            ),
            field(
                "category",
                FieldType::Keyword { lowercase: false },
                true,
                false,
            ),
            field(
                "region",
                FieldType::Keyword { lowercase: false },
                true,
                false,
            ),
            field("created_at", FieldType::Date, true, false),
            field("updated_at", FieldType::Date, true, false),
            field("word_count", FieldType::I64, true, false),
            field("rating", FieldType::F64, true, false),
            field("published", FieldType::Bool, true, false),
        ],
        // Counters have no OpenSearch counterpart at all — a counter bump there
        // is a document reindex. They are therefore out of the differential
        // comparison; see docs/benchmarks.md.
        counters: vec![
            CounterDef {
                name: "likes".into(),
                ctype: CounterType::I64,
                default: Some(0.0),
            },
            CounterDef {
                name: "views".into(),
                ctype: CounterType::I64,
                default: Some(0.0),
            },
        ],
        commit_interval_ms: 1000,
        // The parity corpus is deliberately unsharded: OpenSearch is configured
        // with one shard for the same reason (see the settings below), so that
        // both engines compute IDF over one collection and the scores are
        // comparable at all.
        shards: 1,
        routing_field: None,
        shard_nodes: None,
        placement_version: 0,
    }
}

/// The OpenSearch index body (settings + mappings) **derived from** a Wagon
/// schema, so the two engines are told about the same fields in the same way.
///
/// The translation, field type by field type:
///
/// | Wagon | OpenSearch | note |
/// |---|---|---|
/// | `text` + `standard` analyzer | `text`, `analyzer: standard` | both are UAX #29 word split then lowercase |
/// | `text` + `positions: true` | `index_options: positions` | phrase and phrase-prefix need positions on both sides |
/// | `text` + `search_as_you_type` | plain `text` | Wagon indexes shingles and an edge-ngram subfield; OpenSearch's `match_phrase_prefix` reaches the same behaviour from the plain field, so the mapping stays minimal and the *query* carries the difference |
/// | `keyword` | `keyword` | |
/// | `keyword` + `lowercase` | `keyword` | Wagon indexes a folded subfield; OpenSearch takes `case_insensitive: true` on the query instead. Same intent, different mechanism — flagged in the report |
/// | `date` | `date`, `format: epoch_millis` | Wagon dates are epoch milliseconds |
/// | `i64` / `f64` / `bool` | `long` / `double` / `boolean` | |
/// | `fast: true` | `doc_values: true` | needed for sort, aggregations and collapse on both |
/// | `stored: true` | `_source` | OpenSearch serves fields from `_source`; per-field `store` would duplicate them |
/// | `multi: true` | nothing | OpenSearch arrays need no mapping change |
///
/// Settings: **1 shard, 0 replicas**, so OpenSearch computes BM25 IDF over one
/// shard — the closest a sharded engine gets to Wagon's global IDF. The refresh
/// interval is set to `1s` to match the Wagon schema's `commit_interval_ms`.
pub fn opensearch_index_body(schema: &IndexSchema) -> Value {
    let mut properties = Map::new();
    for f in &schema.fields {
        let mut m = Map::new();
        match &f.ftype {
            // The differential suite compares against OpenSearch, which calls
            // this `dense_vector` with `dims` too; the queries over it are not
            // in the shared suite yet, so the mapping is enough.
            FieldType::DenseVector { dims, .. } => {
                m.insert("type".into(), json!("dense_vector"));
                m.insert("dims".into(), json!(dims));
            }
            FieldType::Text {
                analyzer,
                positions,
                ..
            } => {
                m.insert("type".into(), json!("text"));
                m.insert("analyzer".into(), json!(analyzer));
                m.insert(
                    "index_options".into(),
                    json!(if *positions { "positions" } else { "freqs" }),
                );
            }
            FieldType::Keyword { .. } => {
                m.insert("type".into(), json!("keyword"));
                m.insert("doc_values".into(), json!(f.fast));
            }
            FieldType::Date => {
                m.insert("type".into(), json!("date"));
                m.insert("format".into(), json!("epoch_millis"));
                m.insert("doc_values".into(), json!(f.fast));
            }
            FieldType::I64 => {
                m.insert("type".into(), json!("long"));
                m.insert("doc_values".into(), json!(f.fast));
            }
            FieldType::U64 => {
                m.insert("type".into(), json!("unsigned_long"));
                m.insert("doc_values".into(), json!(f.fast));
            }
            FieldType::F64 => {
                m.insert("type".into(), json!("double"));
                m.insert("doc_values".into(), json!(f.fast));
            }
            FieldType::Bool => {
                m.insert("type".into(), json!("boolean"));
                m.insert("doc_values".into(), json!(f.fast));
            }
            FieldType::Json => {
                m.insert("type".into(), json!("object"));
                m.insert("enabled".into(), json!(false));
            }
        }
        if !f.indexed {
            m.insert("index".into(), json!(false));
        }
        properties.insert(f.name.clone(), Value::Object(m));
    }

    // Counters have no OpenSearch concept to map to. The nearest thing is an
    // ordinary numeric field in `_source`, which is exactly the point: changing
    // it means rewriting the document. They are mapped here only so the
    // write-path comparison in `run::counter_benchmark` has somewhere to put
    // the value — under `dynamic: strict` an unmapped field would be rejected.
    for c in &schema.counters {
        let os_type = match c.ctype {
            CounterType::I64 | CounterType::I64Set => "long",
            CounterType::F64 => "double",
        };
        properties.insert(c.name.clone(), json!({"type": os_type, "doc_values": true}));
    }

    json!({
        "settings": {
            "index": {
                // One shard, no replicas: see the doc comment and
                // docs/benchmarks.md. This is the fairest configuration for a
                // BM25 comparison against an engine with global IDF.
                "number_of_shards": 1,
                "number_of_replicas": 0,
                "refresh_interval": format!("{}ms", schema.commit_interval_ms),
                // Pagination cases page past the first 10 000 hits on neither
                // engine, but the setting is pinned so a default change cannot
                // silently alter the comparison.
                "max_result_window": 10_000
            }
        },
        "mappings": {
            // No dynamic mapping, matching Wagon's "schemas are declared" rule.
            // A field arriving that the mapping does not declare is an error on
            // both engines rather than a guess.
            "dynamic": "strict",
            "properties": properties
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn generation_is_reproducible() {
        let a = generate(200, 42);
        let b = generate(200, 42);
        assert_eq!(a, b);
    }

    #[test]
    fn a_different_seed_gives_a_different_corpus() {
        let a = generate(200, 42);
        let b = generate(200, 43);
        assert_ne!(a, b);
    }

    #[test]
    fn ids_are_unique_and_ordered() {
        let docs = generate(500, 7);
        assert_eq!(docs[0]["id"], json!("d0000000"));
        assert_eq!(docs[499]["id"], json!("d0000499"));
        let unique: std::collections::HashSet<&Value> = docs.iter().map(|d| &d["id"]).collect();
        assert_eq!(unique.len(), 500);
    }

    #[test]
    fn every_language_appears_and_sparse_fields_are_sparse() {
        let docs = generate(3_000, 11);
        for lang in LANGUAGES {
            assert!(
                docs.iter().any(|d| d["language"] == json!(lang)),
                "no document in {lang}"
            );
        }
        let with_region = docs.iter().filter(|d| d.contains_key("region")).count();
        assert!(
            with_region > 0 && with_region < docs.len(),
            "region: {with_region}"
        );
        let with_updated = docs.iter().filter(|d| d.contains_key("updated_at")).count();
        assert!(
            with_updated > 0 && with_updated < docs.len(),
            "updated_at: {with_updated}"
        );
    }

    #[test]
    fn term_frequencies_are_skewed_not_uniform() {
        // If every term were equally frequent, IDF would be flat and the rank
        // comparison would be measuring nothing.
        let docs = generate(2_000, 3);
        let mut counts: std::collections::HashMap<String, usize> = std::collections::HashMap::new();
        for d in &docs {
            if d["language"] != json!("en") {
                continue;
            }
            for tok in d["body"].as_str().unwrap().split(' ') {
                *counts.entry(tok.to_string()).or_default() += 1;
            }
        }
        let mut freqs: Vec<usize> = counts.values().copied().collect();
        freqs.sort_unstable();
        let max = *freqs.last().unwrap();
        let median = freqs[freqs.len() / 2];
        assert!(max > median * 5, "max {max}, median {median}");
    }

    #[test]
    fn the_opensearch_mapping_matches_the_wagon_schema_field_for_field() {
        let schema = wagon_schema("parity_posts");
        let body = opensearch_index_body(&schema);
        let props = body["mappings"]["properties"].as_object().unwrap();
        assert_eq!(props.len(), schema.fields.len() + schema.counters.len());
        // Counters are mapped as plain numbers, because that is all
        // OpenSearch has.
        assert_eq!(props["likes"]["type"], json!("long"));
        assert_eq!(props["title"]["type"], json!("text"));
        assert_eq!(props["title"]["analyzer"], json!("standard"));
        assert_eq!(props["title"]["index_options"], json!("positions"));
        assert_eq!(props["tags"]["type"], json!("keyword"));
        assert_eq!(props["tags"]["doc_values"], json!(true));
        assert_eq!(props["created_at"]["type"], json!("date"));
        assert_eq!(props["created_at"]["format"], json!("epoch_millis"));
        assert_eq!(props["word_count"]["type"], json!("long"));
        assert_eq!(props["rating"]["type"], json!("double"));
        assert_eq!(props["published"]["type"], json!("boolean"));
        assert_eq!(body["settings"]["index"]["number_of_shards"], json!(1));
        assert_eq!(body["settings"]["index"]["number_of_replicas"], json!(0));
        assert_eq!(
            body["settings"]["index"]["refresh_interval"],
            json!("1000ms")
        );
    }
}

#[cfg(test)]
mod stream_tests {
    use super::*;

    #[test]
    fn streaming_gives_the_same_corpus_as_holding_it() {
        // The whole point: a run that streams its corpus must measure the same
        // documents as a run that held it, or every number moves for a reason
        // that has nothing to do with the engines.
        let held = generate(5_000, 20251211);
        let streamed: Vec<Doc> = stream(5_000, 20251211).collect();
        assert_eq!(held, streamed);
    }

    #[test]
    fn a_fresh_stream_repeats_itself() {
        // Each engine is loaded from its own stream, so the second must be the
        // first, document for document.
        let a: Vec<Doc> = stream(2_000, 7).collect();
        let b: Vec<Doc> = stream(2_000, 7).collect();
        assert_eq!(a, b);
    }

    #[test]
    fn a_sample_is_a_prefix_of_the_corpus() {
        let c = Corpus::Generated {
            docs: 10_000,
            seed: 3,
        };
        let sample = c.sample(100);
        let full: Vec<Doc> = stream(10_000, 3).take(100).collect();
        assert_eq!(sample, full);
        assert_eq!(c.len(), 10_000);
    }

    #[test]
    fn a_sample_cannot_exceed_the_corpus() {
        let c = Corpus::Generated { docs: 50, seed: 1 };
        assert_eq!(c.sample(1_000).len(), 50);
    }
}
