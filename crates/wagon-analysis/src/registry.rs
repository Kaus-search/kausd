//! Named analyzer chains, and how they reach Tantivy.
//!
//! A schema names an analyzer (`"standard"`), an index needs the matching Tantivy
//! `TextAnalyzer`, and `_analyze` needs to run one by name without an index. All
//! three go through [`AnalyzerRegistry`].

use std::collections::BTreeMap;
use std::sync::{OnceLock, RwLock};

use tantivy::tokenizer::{
    Language, RawTokenizer, Stemmer, StopWordFilter, TextAnalyzer, TokenStream, TokenizerManager,
};
use wagon_core::{Result, WagonError};

use crate::filters::{EdgeNgramFilter, LowerCaser, ShingleFilter};
use crate::synonyms::{SynonymFilter, SynonymSet};
use crate::token::Token;
use crate::tokenizer::UnicodeWordTokenizer;

/// UAX #29 word split, lowercased. The default for `FieldType::Text`.
pub const STANDARD: &str = "standard";
/// The whole field value as one term, untouched.
pub const KEYWORD: &str = "keyword";
/// The whole field value as one lowercased term: case-insensitive exact match.
pub const KEYWORD_LOWER: &str = "keyword_lower";
/// Words, lowercased, expanded into prefixes. For the `._prefix` subfield.
pub const PREFIX: &str = "prefix";
/// Adjacent word pairs. For the `._2gram` subfield.
pub const SHINGLE_2: &str = "shingle_2";
/// Adjacent word triples. For the `._3gram` subfield.
pub const SHINGLE_3: &str = "shingle_3";

/// Shortest prefix indexed by the `prefix` analyzer.
pub const PREFIX_MIN_GRAM: usize = 1;
/// Longest prefix indexed by the `prefix` analyzer. A query term longer than this
/// cannot be answered from the `._prefix` subfield alone; wagon-query must fall back
/// to the root field (truncating to a 20-character prefix term plus a check on the
/// root field is the usual trick).
pub const PREFIX_MAX_GRAM: usize = 20;

/// Every analyzer the engine ships with, in the order they are registered.
pub const BUILTIN_ANALYZERS: [&str; 6] = [
    STANDARD,
    KEYWORD,
    KEYWORD_LOWER,
    PREFIX,
    SHINGLE_2,
    SHINGLE_3,
];

/// Language analyzers, named as Elasticsearch names them, so a mapping that
/// says `"analyzer": "english"` means here what it means there.
///
/// Every language Tantivy's Snowball binding offers is registered. There is no
/// `stop` filter in these chains: Elasticsearch's language analyzers remove
/// stop words as well as stemming, and Wagon does not, so `the` is a term here
/// and is not there. That difference is visible in scores rather than in
/// matches, and removing words the user typed is the kind of help that is very
/// hard to debug from the outside.
pub const STEMMING_ANALYZERS: &[(&str, Language)] = &[
    ("arabic", Language::Arabic),
    ("danish", Language::Danish),
    ("dutch", Language::Dutch),
    ("english", Language::English),
    ("finnish", Language::Finnish),
    ("french", Language::French),
    ("german", Language::German),
    ("greek", Language::Greek),
    ("hungarian", Language::Hungarian),
    ("italian", Language::Italian),
    ("norwegian", Language::Norwegian),
    ("portuguese", Language::Portuguese),
    ("romanian", Language::Romanian),
    ("russian", Language::Russian),
    ("spanish", Language::Spanish),
    ("swedish", Language::Swedish),
    ("tamil", Language::Tamil),
    ("turkish", Language::Turkish),
];

/// Name to analyzer chain.
///
/// Cloning a `TextAnalyzer` is cheap (it boxes a cloneable tokenizer), and running
/// one needs `&mut`, so [`AnalyzerRegistry::get`] hands out clones rather than
/// references.
pub struct AnalyzerRegistry {
    analyzers: RwLock<BTreeMap<String, TextAnalyzer>>,
}

impl Default for AnalyzerRegistry {
    fn default() -> Self {
        Self::new()
    }
}

impl AnalyzerRegistry {
    /// A registry holding the built-in analyzers.
    pub fn new() -> Self {
        let registry = AnalyzerRegistry {
            analyzers: RwLock::new(BTreeMap::new()),
        };
        registry.register(STANDARD, standard_analyzer());
        registry.register(KEYWORD, keyword_analyzer());
        registry.register(KEYWORD_LOWER, keyword_lower_analyzer());
        registry.register(PREFIX, prefix_analyzer());
        registry.register(SHINGLE_2, shingle_analyzer(2, 2));
        registry.register(SHINGLE_3, shingle_analyzer(3, 3));
        for (name, lang) in STEMMING_ANALYZERS {
            registry.register(*name, stemming_analyzer(*lang));
        }
        registry
    }

    /// A registry with no analyzers at all. Only useful in tests.
    pub fn empty() -> Self {
        AnalyzerRegistry {
            analyzers: RwLock::new(BTreeMap::new()),
        }
    }

    /// Add or replace an analyzer. Replacing one that an index already uses does not
    /// re-analyse anything already indexed, so the two can disagree: treat it as a
    /// reindex.
    pub fn register(&self, name: impl Into<String>, analyzer: TextAnalyzer) {
        let mut guard = self
            .analyzers
            .write()
            .expect("analyzer registry lock poisoned");
        let name = name.into();
        if guard.insert(name.clone(), analyzer).is_some() {
            tracing::warn!(
                analyzer = %name,
                "analyzer replaced; documents already indexed with the previous chain are \
                 not re-analysed"
            );
        } else {
            tracing::debug!(analyzer = %name, "analyzer registered");
        }
    }

    pub fn get(&self, name: &str) -> Option<TextAnalyzer> {
        let guard = self
            .analyzers
            .read()
            .expect("analyzer registry lock poisoned");
        guard.get(name).cloned()
    }

    pub fn contains(&self, name: &str) -> bool {
        let guard = self
            .analyzers
            .read()
            .expect("analyzer registry lock poisoned");
        guard.contains_key(name)
    }

    /// Registered names, sorted.
    pub fn names(&self) -> Vec<String> {
        let guard = self
            .analyzers
            .read()
            .expect("analyzer registry lock poisoned");
        guard.keys().cloned().collect()
    }

    /// Register every analyzer into a Tantivy [`TokenizerManager`], under the same
    /// names. wagon-index calls this on the manager it gives to its `Index`, so an
    /// `IndexSchema` naming `"standard"` resolves to the same chain `_analyze` runs.
    pub fn install(&self, manager: &TokenizerManager) {
        let guard = self
            .analyzers
            .read()
            .expect("analyzer registry lock poisoned");
        for (name, analyzer) in guard.iter() {
            manager.register(name, analyzer.clone());
        }
    }

    /// A Tantivy tokenizer manager carrying Tantivy's own defaults (`raw`,
    /// `default`, `whitespace`) plus everything in this registry.
    pub fn tokenizer_manager(&self) -> TokenizerManager {
        let manager = TokenizerManager::default();
        self.install(&manager);
        manager
    }

    /// Run an analyzer over some text.
    ///
    /// Returns `WagonError::BadRequest` for an unknown analyzer rather than falling
    /// back to a default: silently analysing with the wrong chain is the kind of bug
    /// that only shows up as missing search results months later.
    pub fn analyze(&self, analyzer_name: &str, text: &str) -> Result<Vec<Token>> {
        let mut analyzer = self.get(analyzer_name).ok_or_else(|| {
            WagonError::BadRequest(format!(
                "unknown analyzer {analyzer_name:?}; registered: {}",
                self.names().join(", ")
            ))
        })?;
        let mut out = Vec::new();
        let mut stream = analyzer.token_stream(text);
        while stream.advance() {
            out.push(Token::from(stream.token()));
        }
        Ok(out)
    }
}

/// The process-wide registry of built-in analyzers, for callers with no index in
/// hand (`_analyze` on an unknown index, query parsing in tests, the CLI).
pub fn default_registry() -> &'static AnalyzerRegistry {
    static DEFAULT: OnceLock<AnalyzerRegistry> = OnceLock::new();
    DEFAULT.get_or_init(AnalyzerRegistry::new)
}

/// Analyse `text` with a built-in analyzer. See [`AnalyzerRegistry::analyze`].
pub fn analyze(analyzer_name: &str, text: &str) -> Result<Vec<Token>> {
    default_registry().analyze(analyzer_name, text)
}

// --- the chains themselves ---------------------------------------------------

pub fn standard_analyzer() -> TextAnalyzer {
    TextAnalyzer::builder(UnicodeWordTokenizer::new())
        .filter(LowerCaser)
        .build()
}

/// UAX #29 word split, lowercased, then reduced to its Snowball stem.
///
/// Stemming is lossy and deliberately so: `running`, `runs` and `ran` all
/// become `run`, which is what makes a search for one of them find the
/// others. It also means the stem is not a word -- English `business` stems
/// to `busi` -- so a stemmed field is for matching, never for display.
///
/// **The same analyzer must run over the query.** That is already how Wagon
/// works: a field names one analyzer and both the writer and the query
/// compiler ask the registry for it by name. Highlighting depends on the same
/// property, which is why it analyses rather than comparing strings.
pub fn stemming_analyzer(language: Language) -> TextAnalyzer {
    TextAnalyzer::builder(UnicodeWordTokenizer::new())
        .filter(LowerCaser)
        .filter(Stemmer::new(language))
        .build()
}

pub fn keyword_analyzer() -> TextAnalyzer {
    TextAnalyzer::builder(RawTokenizer::default()).build()
}

pub fn keyword_lower_analyzer() -> TextAnalyzer {
    TextAnalyzer::builder(RawTokenizer::default())
        .filter(LowerCaser)
        .build()
}

pub fn prefix_analyzer() -> TextAnalyzer {
    TextAnalyzer::builder(UnicodeWordTokenizer::new())
        .filter(LowerCaser)
        .filter(EdgeNgramFilter::new(PREFIX_MIN_GRAM, PREFIX_MAX_GRAM, true))
        .build()
}

pub fn shingle_analyzer(min_gram: usize, max_gram: usize) -> TextAnalyzer {
    TextAnalyzer::builder(UnicodeWordTokenizer::new())
        .filter(LowerCaser)
        .filter(ShingleFilter::new(min_gram, max_gram))
        .build()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::{analyzer_tokens, texts};

    fn run(name: &str, text: &str) -> Vec<String> {
        analyze(name, text)
            .unwrap()
            .into_iter()
            .map(|t| t.text)
            .collect()
    }

    #[test]
    fn every_builtin_is_registered() {
        let names = default_registry().names();
        for builtin in BUILTIN_ANALYZERS {
            assert!(names.contains(&builtin.to_string()), "missing {builtin}");
        }
    }

    #[test]
    fn standard_splits_and_lowercases() {
        assert_eq!(run(STANDARD, "Hello, World!"), ["hello", "world"]);
        assert_eq!(run(STANDARD, "Hello తెలుగు 123"), ["hello", "తెలుగు", "123"]);
    }

    #[test]
    fn keyword_keeps_the_whole_input() {
        assert_eq!(run(KEYWORD, "New Delhi, India"), ["New Delhi, India"]);
        assert_eq!(run(KEYWORD, "తెలుగు భాష"), ["తెలుగు భాష"]);
    }

    #[test]
    fn keyword_lower_keeps_the_whole_input_folded() {
        assert_eq!(run(KEYWORD_LOWER, "New Delhi, India"), ["new delhi, india"]);
    }

    #[test]
    fn keyword_of_empty_input_is_one_empty_term() {
        // RawTokenizer always emits exactly one token. wagon-index must not index an
        // empty string as a term; it should skip the value instead.
        assert_eq!(run(KEYWORD, ""), [""]);
    }

    #[test]
    fn prefix_emits_prefixes_of_every_word() {
        assert_eq!(
            run(PREFIX, "Shoe bag"),
            ["s", "sh", "sho", "shoe", "b", "ba", "bag"]
        );
    }

    #[test]
    fn prefix_over_telugu() {
        assert_eq!(run(PREFIX, "భాష"), ["భ", "భా", "భాష"]);
    }

    #[test]
    fn shingle_analyzers() {
        assert_eq!(
            run(SHINGLE_2, "Quick Brown Fox"),
            ["quick brown", "brown fox"]
        );
        assert_eq!(run(SHINGLE_3, "Quick Brown Fox"), ["quick brown fox"]);
        assert_eq!(run(SHINGLE_3, "Quick Brown"), Vec::<String>::new());
    }

    #[test]
    fn analyze_reports_offsets_into_the_original_text() {
        let text = "తెలుగు భాష";
        let toks = analyze(STANDARD, text).unwrap();
        assert_eq!(toks.len(), 2);
        assert_eq!(&text[toks[1].offset_from..toks[1].offset_to], "భాష");
        assert_eq!(toks[1].position, 1);
    }

    #[test]
    fn unknown_analyzer_is_a_bad_request() {
        let err = analyze("nope", "x").unwrap_err();
        assert_eq!(err.status_code(), 400);
        assert!(err.to_string().contains("nope"), "{err}");
    }

    #[test]
    fn custom_analyzers_can_be_registered() {
        let registry = AnalyzerRegistry::empty();
        assert!(registry.analyze(STANDARD, "x").is_err());
        registry.register("my_prefix", prefix_analyzer());
        assert_eq!(registry.names(), ["my_prefix"]);
        assert_eq!(
            registry
                .analyze("my_prefix", "ab")
                .unwrap()
                .into_iter()
                .map(|t| t.text)
                .collect::<Vec<_>>(),
            ["a", "ab"]
        );
    }

    #[test]
    fn install_puts_every_analyzer_in_a_tokenizer_manager() {
        let registry = AnalyzerRegistry::new();
        let manager = registry.tokenizer_manager();
        for builtin in BUILTIN_ANALYZERS {
            assert!(manager.get(builtin).is_some(), "missing {builtin}");
        }
        // Tantivy's own defaults survive.
        assert!(manager.get("raw").is_some());

        let analyzer = manager.get(STANDARD).unwrap();
        assert_eq!(
            texts(&analyzer_tokens(&analyzer, "Hello ಕನ್ನಡ")),
            ["hello", "ಕನ್ನಡ"]
        );
    }

    #[test]
    fn registries_are_shareable_across_threads() {
        let registry = std::sync::Arc::new(AnalyzerRegistry::new());
        let handles: Vec<_> = (0..4)
            .map(|_| {
                let registry = registry.clone();
                std::thread::spawn(move || registry.analyze(STANDARD, "తెలుగు భాష").unwrap().len())
            })
            .collect();
        for h in handles {
            assert_eq!(h.join().unwrap(), 2);
        }
    }
}

#[cfg(test)]
mod stemming_tests {
    use super::*;

    fn terms(analyzer: &str, text: &str) -> Vec<String> {
        analyze(analyzer, text)
            .expect("analyzer is registered")
            .into_iter()
            .map(|t| t.text)
            .collect()
    }

    #[test]
    fn english_folds_the_forms_of_a_verb_onto_one_stem() {
        // The whole point: one of these finds the others.
        assert_eq!(terms("english", "running"), terms("english", "runs"));
        assert_eq!(terms("english", "running"), ["run"]);
    }

    #[test]
    fn the_standard_analyzer_still_does_not_stem() {
        assert_eq!(terms("standard", "running"), ["running"]);
    }

    #[test]
    fn every_language_in_the_table_is_registered_and_runs() {
        for (name, _) in STEMMING_ANALYZERS {
            let got = analyze(name, "test word")
                .unwrap_or_else(|e| panic!("analyzer {name} is not usable: {e}"));
            assert!(!got.is_empty(), "{name} produced no tokens");
        }
    }

    #[test]
    fn a_language_analyzer_lowercases_as_well_as_stems() {
        assert_eq!(terms("english", "RUNNING"), ["run"]);
    }

    #[test]
    fn stemming_is_per_language_and_they_disagree() {
        // German `laufen` -> `lauf`; the English stemmer leaves it alone.
        assert_eq!(terms("german", "laufen"), ["lauf"]);
        assert_ne!(terms("english", "laufen"), terms("german", "laufen"));
    }

    #[test]
    fn stop_words_survive_because_wagon_does_not_remove_them() {
        // Elasticsearch's `english` analyzer drops `the`. Wagon keeps it, and
        // the mapping translator says so rather than letting it surprise
        // somebody comparing scores.
        assert!(terms("english", "the dog").contains(&"the".to_string()));
    }

    #[test]
    fn the_analyzer_is_stable_across_calls() {
        // A stemmer holding mutable state across token streams would make the
        // second document in a batch analyse differently from the first.
        let once = terms("english", "running jumping");
        let twice = terms("english", "running jumping");
        assert_eq!(once, twice);
        assert_eq!(once, ["run", "jump"]);
    }

    #[test]
    fn the_query_and_the_document_reduce_to_the_same_term() {
        // This is the property highlighting and matching both depend on.
        let doc = terms("english", "she was running fast");
        let query = terms("english", "run");
        assert!(doc.contains(&query[0]));
    }
}

/// The name the query side looks for first: a chain that expands synonyms.
///
/// A field names one analyzer, and the writer and the query compiler both
/// ask for it. Synonyms must reach only the second of those, so a definition
/// carrying them registers two entries: its own name, which writes the
/// index, and this one, which compiles queries. `wagon-query` asks for this
/// and falls back to the plain name, so a field with no synonyms behaves
/// exactly as it did before synonyms existed.
///
/// The separator is a NUL, which no analyzer name can contain, so this can
/// never collide with a name somebody chose.
#[must_use]
pub fn search_variant_of(name: &str) -> String {
    format!("{name}\u{0}search")
}

/// A base chain rebuilt with stop-word removal and synonym expansion inserted.
///
/// Rebuilt rather than wrapped because a [`TextAnalyzer`] is opaque once
/// built: there is no way to reach inside one and add a filter.
///
/// Stop words go **before** stemming, because a list is written in words and a
/// stemmer may already have changed them. A removed word leaves its position
/// behind it, so the phrase `state of the art` does not start matching `state
/// art`, which nobody wrote.
///
/// Synonym expansion goes **after** stemming, and the list is stemmed to match.
/// The first version put it before, reasoning that a list written in stems
/// (`runn`, not `running`) is unmaintainable -- which is true, and is not
/// what that ordering bought. A query arrives unstemmed, so `notebooks`
/// against a list holding `notebook` simply missed, and the synonym never
/// fired for any inflected word. Stemming the list at build time gives the
/// same thing the ordering was meant to: the file is written in plain
/// words, and matching happens in the form the index actually holds.
fn chain(
    base: &str,
    stopwords: &[StopWordFilter],
    synonyms: &[Vec<String>],
) -> Result<TextAnalyzer> {
    let language = STEMMING_ANALYZERS
        .iter()
        .find(|(n, _)| *n == base)
        .map(|(_, lang)| *lang);
    if base != STANDARD && language.is_none() {
        return Err(WagonError::BadRequest(format!(
            "neither stop words nor synonyms can be added to `{base}`. They are a \
             text thing, and that analyzer either does not split text into words or \
             is not one this engine can rebuild with a filter inserted. Build on \
             `{STANDARD}` or on a language analyzer"
        )));
    }

    let mut built = TextAnalyzer::builder(UnicodeWordTokenizer::new())
        .filter(LowerCaser)
        .dynamic();
    for stop in stopwords {
        built = built.filter_dynamic(stop.clone());
    }
    if let Some(lang) = language {
        built = built.filter_dynamic(Stemmer::new(lang));
    }
    if !synonyms.is_empty() {
        // Validated as written, so a refusal names the word the user typed and
        // not something a stemmer produced from it.
        let as_written = SynonymSet::new(synonyms.to_vec())
            .map_err(|e| WagonError::BadRequest(e.to_string()))?;
        let set = match language {
            None => as_written,
            Some(lang) => {
                let stemmed: Vec<Vec<String>> = synonyms
                    .iter()
                    .map(|group| group.iter().map(|w| stem(lang, w)).collect())
                    .collect();
                SynonymSet::new(stemmed).map_err(|e| WagonError::BadRequest(e.to_string()))?
            }
        };
        built = built.filter_dynamic(SynonymFilter::new(set));
    }
    Ok(built.build())
}

/// One entry of a synonym list, in the form a stemmed index holds it.
fn stem(language: Language, word: &str) -> String {
    let mut analyzer = stemming_analyzer(language);
    let mut stream = analyzer.token_stream(word);
    let mut out = String::new();
    while stream.advance() {
        if !out.is_empty() {
            out.push(' ');
        }
        out.push_str(&stream.token().text);
    }
    out
}

/// The filters a definition's `stopwords` asks for.
///
/// An entry is either a word or the name of a whole list, spelled the way
/// Elasticsearch spells it: `_english_`. The lists are Tantivy's, and the
/// English one is Lucene's, word for word.
fn stopword_filters(entries: &[String]) -> Result<Vec<StopWordFilter>> {
    let mut filters = Vec::new();
    let mut words = Vec::new();
    for entry in entries {
        let word = entry.trim().to_lowercase();
        if let Some(name) = word.strip_prefix('_').and_then(|w| w.strip_suffix('_')) {
            if name == "none" {
                continue;
            }
            filters.push(stopwords_of(name).ok_or_else(|| {
                let known: Vec<String> = STEMMING_ANALYZERS
                    .iter()
                    .filter(|(n, _)| stopwords_of(n).is_some())
                    .map(|(n, _)| format!("_{n}_"))
                    .collect();
                WagonError::BadRequest(format!(
                    "there is no stop-word list called `{entry}`. The lists are: {}",
                    known.join(", ")
                ))
            })?);
            continue;
        }
        // Compared a token at a time, so an entry the tokenizer would split
        // could never be removed and would sit in the list looking as if it
        // had been.
        let mut analyzer = standard_analyzer();
        let mut stream = analyzer.token_stream(&word);
        let whole = stream.advance() && stream.token().text == word && !stream.advance();
        if !whole {
            return Err(WagonError::BadRequest(format!(
                "stop word `{entry}` is not one word, so no token would ever equal \
                 it. List each word separately"
            )));
        }
        words.push(word.clone());
    }
    if !words.is_empty() {
        filters.push(StopWordFilter::remove(words));
    }
    Ok(filters)
}

/// The stop words of one language, or `None` where there is no list. There
/// are fewer lists than stemmers.
fn stopwords_of(language: &str) -> Option<StopWordFilter> {
    let (_, lang) = STEMMING_ANALYZERS.iter().find(|(n, _)| *n == language)?;
    StopWordFilter::new(*lang)
}

/// Install the analyzers an index defines for itself.
///
/// An unknown `base` is an error and never a silent fall back to
/// `standard`: analysing with the wrong chain shows up months later as
/// results that are missing for no visible reason.
pub fn register_index_analyzers(
    registry: &AnalyzerRegistry,
    defs: &[wagon_core::schema::AnalyzerDef],
) -> Result<()> {
    for def in defs {
        let base = registry.get(&def.base).ok_or_else(|| {
            WagonError::BadRequest(format!(
                "analyzer `{}` is built on `{}`, which is not an analyzer this engine has",
                def.name, def.base
            ))
        })?;
        let named = |e: WagonError| WagonError::BadRequest(format!("analyzer `{}`: {e}", def.name));
        let stopwords = stopword_filters(&def.stopwords).map_err(named)?;
        // Stop words are removed when writing as well as when searching. Left
        // in the index they would still be scored by nothing and matched by
        // nothing, at the price of their posting lists, which are the longest
        // there are.
        let indexing = if stopwords.is_empty() {
            base
        } else {
            chain(&def.base, &stopwords, &[]).map_err(named)?
        };
        if def.synonyms.is_empty() {
            // Neither list is just an alias. Harmless, and a reasonable thing
            // to want when a mapping is generated.
            registry.register(def.name.clone(), indexing);
            continue;
        }
        let searching = chain(&def.base, &stopwords, &def.synonyms).map_err(named)?;
        // Indexing writes without the synonyms. This is the half that makes
        // that list changeable without a reindex.
        registry.register(def.name.clone(), indexing);
        registry.register(search_variant_of(&def.name), searching);
    }
    Ok(())
}
