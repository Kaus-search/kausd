//! Test-only helpers shared by the unit tests in this crate.

use tantivy::tokenizer::{TextAnalyzer, Token, TokenStream, Tokenizer};

/// Drain a tokenizer (or a whole filter chain) into a vector of tokens.
pub fn tokens<T: Tokenizer>(mut tokenizer: T, text: &str) -> Vec<Token> {
    let mut out = Vec::new();
    let mut stream = tokenizer.token_stream(text);
    while stream.advance() {
        out.push(stream.token().clone());
    }
    out
}

/// Drain a built analyzer into a vector of tokens.
pub fn analyzer_tokens(analyzer: &TextAnalyzer, text: &str) -> Vec<Token> {
    let mut analyzer = analyzer.clone();
    let mut out = Vec::new();
    let mut stream = analyzer.token_stream(text);
    while stream.advance() {
        out.push(stream.token().clone());
    }
    out
}

/// Just the token texts, for readable assertions.
pub fn texts(tokens: &[Token]) -> Vec<String> {
    tokens.iter().map(|t| t.text.clone()).collect()
}
