//! Named analyzer chains, and how they reach Tantivy.
//!
//! A schema names an analyzer (`"standard"`), an index needs the matching Tantivy
//! `TextAnalyzer`, and `_analyze` needs to run one by name without an index. All
//! three go through [`AnalyzerRegistry`].

use std::collections::BTreeMap;
use std::sync::{OnceLock, RwLock};

use kaus_core::{KausError, Result};
use tantivy::tokenizer::{RawTokenizer, TextAnalyzer, TokenStream, TokenizerManager};

use crate::filters::{EdgeNgramFilter, LowerCaser, ShingleFilter};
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
/// cannot be answered from the `._prefix` subfield alone; kaus-query must fall back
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
    /// names. kaus-index calls this on the manager it gives to its `Index`, so an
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
    /// Returns `KausError::BadRequest` for an unknown analyzer rather than falling
    /// back to a default: silently analysing with the wrong chain is the kind of bug
    /// that only shows up as missing search results months later.
    pub fn analyze(&self, analyzer_name: &str, text: &str) -> Result<Vec<Token>> {
        let mut analyzer = self.get(analyzer_name).ok_or_else(|| {
            KausError::BadRequest(format!(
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
        // RawTokenizer always emits exactly one token. kaus-index must not index an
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
