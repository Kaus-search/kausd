//! Unicode tokenisers, filters and the analyzer registry.
//!
//! Wagon is built for multilingual search (capability W2), and analysis is where a
//! multilingual engine usually goes wrong. The failure is silent: a tokeniser that
//! splits on "non-alphanumeric" characters looks correct on English, builds a valid
//! index, serves fast queries, and returns the wrong documents for every Indic
//! script, because vowel signs and viramas are marks rather than letters and get
//! treated as separators. Nothing in the system reports an error. This crate exists
//! so that one decision - [`UnicodeWordTokenizer`], UAX #29 word boundaries - is made
//! once, in one place, with tests in Telugu, Tamil, Kannada, Malayalam and Hindi
//! that fail loudly if anyone changes it.
//!
//! # Layout
//!
//! - [`UnicodeWordTokenizer`] - the word splitter.
//! - [`LowerCaser`], [`EdgeNgramFilter`], [`ShingleFilter`] - the filters.
//! - [`AnalyzerRegistry`] - names to chains, and registration into a Tantivy
//!   [`tantivy::tokenizer::TokenizerManager`].
//! - [`analyze`] - run a named analyzer over text, for `_analyze` and query parsing.
//!
//! # Built-in analyzers
//!
//! | name | chain | used for |
//! |------|-------|----------|
//! | `standard` | words + lowercase | `FieldType::Text` by default |
//! | `keyword` | whole input, one term | `FieldType::Keyword` |
//! | `keyword_lower` | whole input lowercased | `Keyword { lowercase: true }` |
//! | `prefix` | words + lowercase + edge-ngrams | the `._prefix` subfield |
//! | `shingle_2` | words + lowercase + 2-grams | the `._2gram` subfield |
//! | `shingle_3` | words + lowercase + 3-grams | the `._3gram` subfield |
//!
//! The subfield names themselves are owned by `wagon-schema::sayt_subfields`, which
//! both this crate's callers and wagon-index must use rather than formatting their
//! own, so indexing and querying cannot drift apart.
//!
//! ```
//! use wagon_analysis::{analyze, STANDARD};
//!
//! let tokens = analyze(STANDARD, "Hello తెలుగు 123").unwrap();
//! let texts: Vec<&str> = tokens.iter().map(|t| t.text.as_str()).collect();
//! assert_eq!(texts, ["hello", "తెలుగు", "123"]);
//! ```

pub mod filters;
pub mod registry;
pub mod synonyms;
pub mod token;
pub mod tokenizer;

#[cfg(test)]
mod testutil;

pub use filters::{EdgeNgramFilter, LowerCaser, ShingleFilter, SHINGLE_SEPARATOR};
pub use registry::{
    analyze, default_registry, keyword_analyzer, keyword_lower_analyzer, prefix_analyzer,
    shingle_analyzer, standard_analyzer, stemming_analyzer, AnalyzerRegistry, BUILTIN_ANALYZERS,
    KEYWORD, KEYWORD_LOWER, PREFIX, PREFIX_MAX_GRAM, PREFIX_MIN_GRAM, SHINGLE_2, SHINGLE_3,
    STANDARD, STEMMING_ANALYZERS,
};
pub use token::Token;
pub use tokenizer::UnicodeWordTokenizer;
