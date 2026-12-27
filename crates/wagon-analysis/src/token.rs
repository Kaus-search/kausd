//! The token shape Wagon exposes outside the analysis crate.
//!
//! Tantivy has its own `Token` type, but it carries `position_length`, which is an
//! indexing detail, and it is not part of `wagon-core`. `_analyze` responses and the
//! query parser both want a small, stable, serialisable record, so this is it.

use serde::{Deserialize, Serialize};

/// One analysed term.
///
/// `offset_from` / `offset_to` are **byte** offsets into the original input, so
/// `&text[offset_from..offset_to]` is the substring that produced the token. They are
/// byte offsets rather than character offsets because that is what Tantivy records
/// and what highlighting needs; for multi-byte scripts (every Indic script) character
/// offsets would be a different number, so do not mix the two.
///
/// A filter that derives several terms from one source term (edge-ngrams, shingles)
/// keeps the source token's offsets, matching Lucene.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Token {
    pub text: String,
    /// Index of the token in the stream, counting from 0. Several tokens may share a
    /// position when a filter expands one term into many.
    pub position: usize,
    pub offset_from: usize,
    pub offset_to: usize,
}

impl Token {
    pub fn new(
        text: impl Into<String>,
        position: usize,
        offset_from: usize,
        offset_to: usize,
    ) -> Self {
        Token {
            text: text.into(),
            position,
            offset_from,
            offset_to,
        }
    }
}

impl From<&tantivy::tokenizer::Token> for Token {
    fn from(t: &tantivy::tokenizer::Token) -> Self {
        Token {
            text: t.text.clone(),
            position: t.position,
            offset_from: t.offset_from,
            offset_to: t.offset_to,
        }
    }
}

impl From<tantivy::tokenizer::Token> for Token {
    fn from(t: tantivy::tokenizer::Token) -> Self {
        Token {
            text: t.text,
            position: t.position,
            offset_from: t.offset_from,
            offset_to: t.offset_to,
        }
    }
}
