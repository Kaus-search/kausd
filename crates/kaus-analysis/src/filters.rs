//! Token filters: lowercasing, edge-ngrams and shingles.
//!
//! All three are Tantivy [`TokenFilter`]s, so they compose with
//! `TextAnalyzer::builder(..).filter(..)` and can be registered in a
//! [`tantivy::tokenizer::TokenizerManager`] like any built-in filter.

use tantivy::tokenizer::{Token, TokenFilter, TokenStream, Tokenizer};

/// Separator placed between the terms of a shingle.
///
/// A shingle term is one indexed term, so the separator only has to be something the
/// tokeniser can never produce inside a token. A space is exactly that: the tokeniser
/// splits on it. kaus-query must join query terms with this same constant when it
/// builds a term query against a `._2gram` / `._3gram` field.
pub const SHINGLE_SEPARATOR: &str = " ";

// ---------------------------------------------------------------------------
// LowerCaser
// ---------------------------------------------------------------------------

/// Lowercases every token, Unicode-aware.
///
/// Uses `char::to_lowercase`, so it follows the Unicode simple+special lowercase
/// mapping (`İ` -> `i̇`, `SS` stays `ss`, Greek `Σ` folds to `σ` in every position).
/// Scripts without case - every Indic script - pass through untouched, which is why
/// it is safe to put this filter in the default chain.
///
/// Offsets and positions are never modified.
#[derive(Clone, Copy, Debug, Default)]
pub struct LowerCaser;

impl TokenFilter for LowerCaser {
    type Tokenizer<T: Tokenizer> = LowerCaserFilter<T>;

    fn transform<T: Tokenizer>(self, tokenizer: T) -> Self::Tokenizer<T> {
        LowerCaserFilter {
            inner: tokenizer,
            buffer: String::new(),
        }
    }
}

#[derive(Clone, Debug)]
pub struct LowerCaserFilter<T> {
    inner: T,
    buffer: String,
}

impl<T: Tokenizer> Tokenizer for LowerCaserFilter<T> {
    type TokenStream<'a> = LowerCaserTokenStream<'a, T::TokenStream<'a>>;

    fn token_stream<'a>(&'a mut self, text: &'a str) -> Self::TokenStream<'a> {
        self.buffer.clear();
        LowerCaserTokenStream {
            tail: self.inner.token_stream(text),
            buffer: &mut self.buffer,
        }
    }
}

pub struct LowerCaserTokenStream<'a, T> {
    tail: T,
    buffer: &'a mut String,
}

impl<T: TokenStream> TokenStream for LowerCaserTokenStream<'_, T> {
    fn advance(&mut self) -> bool {
        if !self.tail.advance() {
            return false;
        }
        let token = self.tail.token_mut();
        if token.text.is_ascii() {
            token.text.make_ascii_lowercase();
        } else {
            self.buffer.clear();
            for c in token.text.chars() {
                self.buffer.extend(c.to_lowercase());
            }
            std::mem::swap(&mut token.text, self.buffer);
        }
        true
    }

    fn token(&self) -> &Token {
        self.tail.token()
    }

    fn token_mut(&mut self) -> &mut Token {
        self.tail.token_mut()
    }
}

// ---------------------------------------------------------------------------
// EdgeNgramFilter
// ---------------------------------------------------------------------------

/// Emits prefixes of every token, so a prefix query becomes a term lookup.
///
/// This is how search-as-you-type matches the *last*, half-typed word without paying
/// for a term-dictionary scan: index `తె`, `తెల`, `తెలు`, ... and the incomplete word
/// the user is typing is just another term.
///
/// Lengths are counted in **characters (code points), not bytes**. `తెలుగు` is 18
/// bytes and 6 characters; byte-sliced prefixes would cut mid-character and produce
/// invalid UTF-8. Every emitted term keeps the source token's position and offsets,
/// matching Lucene's `EdgeNGramTokenFilter`.
///
/// Code points, not grapheme clusters: a prefix may end between a consonant and its
/// vowel sign (`తెలుగు` yields `త` as well as `తె`). That looks like a mistake and is
/// not one. An Indic keyboard emits the consonant on one keypress and the matra on
/// the next, so `త` is a state the user's query really passes through, and indexing
/// it is what makes the suggestion list narrow on that keystroke instead of the one
/// after. Grapheme-cluster prefixes would simply miss.
///
/// Rules:
/// - prefixes of length `min..=min(max, token_length)` are emitted, shortest first;
/// - a token shorter than `min` produces no prefix at all;
/// - with `prefix_only: false` the untouched token is emitted as well whenever it was
///   not already produced as a prefix (that is, when its length is outside
///   `min..=max`), which keeps long tokens exactly matchable. With
///   `prefix_only: true` - the search-as-you-type setting - only prefixes are emitted.
#[derive(Clone, Copy, Debug)]
pub struct EdgeNgramFilter {
    pub min: usize,
    pub max: usize,
    pub prefix_only: bool,
}

impl Default for EdgeNgramFilter {
    fn default() -> Self {
        EdgeNgramFilter {
            min: 1,
            max: 20,
            prefix_only: true,
        }
    }
}

impl EdgeNgramFilter {
    /// `min` is clamped to at least 1 and `max` to at least `min`, so a nonsense
    /// configuration degrades to a sane one instead of emitting nothing.
    pub fn new(min: usize, max: usize, prefix_only: bool) -> Self {
        let min = min.max(1);
        EdgeNgramFilter {
            min,
            max: max.max(min),
            prefix_only,
        }
    }
}

impl TokenFilter for EdgeNgramFilter {
    type Tokenizer<T: Tokenizer> = EdgeNgramTokenizer<T>;

    fn transform<T: Tokenizer>(self, tokenizer: T) -> Self::Tokenizer<T> {
        EdgeNgramTokenizer {
            inner: tokenizer,
            cfg: EdgeNgramFilter::new(self.min, self.max, self.prefix_only),
        }
    }
}

#[derive(Clone, Debug)]
pub struct EdgeNgramTokenizer<T> {
    inner: T,
    cfg: EdgeNgramFilter,
}

impl<T: Tokenizer> Tokenizer for EdgeNgramTokenizer<T> {
    type TokenStream<'a> = EdgeNgramTokenStream<T::TokenStream<'a>>;

    fn token_stream<'a>(&'a mut self, text: &'a str) -> Self::TokenStream<'a> {
        EdgeNgramTokenStream {
            tail: self.inner.token_stream(text),
            cfg: self.cfg,
            token: Token::default(),
            source: String::new(),
            boundaries: Vec::new(),
            next_n: 1,
            limit: 0,
            pending_full: false,
        }
    }
}

pub struct EdgeNgramTokenStream<T> {
    tail: T,
    cfg: EdgeNgramFilter,
    token: Token,
    /// Text of the token currently being expanded.
    source: String,
    /// Byte offset of every character boundary in `source`, plus `source.len()`.
    boundaries: Vec<usize>,
    /// Next prefix length (in characters) to emit.
    next_n: usize,
    /// Largest prefix length to emit for the current token.
    limit: usize,
    /// Whether the untouched token still has to be emitted.
    pending_full: bool,
}

impl<T: TokenStream> EdgeNgramTokenStream<T> {
    fn load_next_source(&mut self) -> bool {
        if !self.tail.advance() {
            return false;
        }
        let src = self.tail.token();
        self.source.clear();
        self.source.push_str(&src.text);
        self.token.position = src.position;
        self.token.offset_from = src.offset_from;
        self.token.offset_to = src.offset_to;
        self.token.position_length = 1;

        self.boundaries.clear();
        self.boundaries
            .extend(self.source.char_indices().map(|(i, _)| i));
        self.boundaries.push(self.source.len());

        let len_chars = self.boundaries.len() - 1;
        self.next_n = self.cfg.min;
        self.limit = self.cfg.max.min(len_chars);
        // The whole token is already covered when its length falls inside the
        // emitted range.
        self.pending_full =
            !self.cfg.prefix_only && !(self.cfg.min..=self.cfg.max).contains(&len_chars);
        true
    }
}

impl<T: TokenStream> TokenStream for EdgeNgramTokenStream<T> {
    fn advance(&mut self) -> bool {
        loop {
            if self.next_n <= self.limit {
                let end = self.boundaries[self.next_n];
                self.token.text.clear();
                self.token.text.push_str(&self.source[..end]);
                self.next_n += 1;
                return true;
            }
            if self.pending_full {
                self.pending_full = false;
                self.token.text.clear();
                self.token.text.push_str(&self.source);
                return true;
            }
            if !self.load_next_source() {
                return false;
            }
        }
    }

    fn token(&self) -> &Token {
        &self.token
    }

    fn token_mut(&mut self) -> &mut Token {
        &mut self.token
    }
}

// ---------------------------------------------------------------------------
// ShingleFilter
// ---------------------------------------------------------------------------

/// Joins adjacent tokens into n-grams, so a multi-word phrase becomes one term.
///
/// `"praja video studio"` with `min_gram = 2, max_gram = 2` becomes
/// `["praja video", "video studio"]`. Indexing those into the `._2gram` and
/// `._3gram` subfields turns a phrase-prefix query - the search-as-you-type shape,
/// where every token must match and the last is a prefix - into a couple of cheap
/// term lookups instead of a positional intersection.
///
/// Rules, chosen to match the Elasticsearch `search_as_you_type` subfields so a
/// migrated index returns the same hits:
/// - unigrams are **not** emitted (`output_unigrams: false` in Elasticsearch terms);
/// - a field with fewer tokens than `min_gram` produces **no** terms at all, so
///   kaus-query must send a query shorter than the shingle size to the root field
///   instead of the shingle subfield;
/// - the shingle starting at token *i* takes token *i*'s position, the first token's
///   `offset_from` and the last token's `offset_to`, and a `position_length` equal to
///   the number of tokens it spans;
/// - for one start position, shorter shingles are emitted before longer ones.
#[derive(Clone, Copy, Debug)]
pub struct ShingleFilter {
    pub min_gram: usize,
    pub max_gram: usize,
}

impl Default for ShingleFilter {
    fn default() -> Self {
        ShingleFilter {
            min_gram: 2,
            max_gram: 3,
        }
    }
}

impl ShingleFilter {
    /// `min_gram` is clamped to at least 2 (a 1-gram is the token itself, which the
    /// root field already holds) and `max_gram` to at least `min_gram`.
    pub fn new(min_gram: usize, max_gram: usize) -> Self {
        let min_gram = min_gram.max(2);
        ShingleFilter {
            min_gram,
            max_gram: max_gram.max(min_gram),
        }
    }
}

impl TokenFilter for ShingleFilter {
    type Tokenizer<T: Tokenizer> = ShingleTokenizer<T>;

    fn transform<T: Tokenizer>(self, tokenizer: T) -> Self::Tokenizer<T> {
        ShingleTokenizer {
            inner: tokenizer,
            cfg: ShingleFilter::new(self.min_gram, self.max_gram),
        }
    }
}

#[derive(Clone, Debug)]
pub struct ShingleTokenizer<T> {
    inner: T,
    cfg: ShingleFilter,
}

impl<T: Tokenizer> Tokenizer for ShingleTokenizer<T> {
    type TokenStream<'a> = ShingleTokenStream;

    /// Shingling needs a lookahead of `max_gram` tokens, so the input stream is
    /// drained up front. Field values are small; the simplicity is worth the
    /// allocation.
    fn token_stream<'a>(&'a mut self, text: &'a str) -> Self::TokenStream<'a> {
        let mut input = Vec::new();
        {
            let mut stream = self.inner.token_stream(text);
            while stream.advance() {
                input.push(stream.token().clone());
            }
        }
        ShingleTokenStream {
            out: shingles(&input, self.cfg).into_iter(),
            token: Token::default(),
        }
    }
}

fn shingles(input: &[Token], cfg: ShingleFilter) -> Vec<Token> {
    let n = input.len();
    let mut out = Vec::new();
    for start in 0..n {
        for size in cfg.min_gram..=cfg.max_gram {
            let end = start + size;
            if end > n {
                break;
            }
            let mut text = String::new();
            for (i, tok) in input[start..end].iter().enumerate() {
                if i > 0 {
                    text.push_str(SHINGLE_SEPARATOR);
                }
                text.push_str(&tok.text);
            }
            out.push(Token {
                text,
                position: input[start].position,
                position_length: size,
                offset_from: input[start].offset_from,
                offset_to: input[end - 1].offset_to,
            });
        }
    }
    out
}

pub struct ShingleTokenStream {
    out: std::vec::IntoIter<Token>,
    token: Token,
}

impl TokenStream for ShingleTokenStream {
    fn advance(&mut self) -> bool {
        match self.out.next() {
            Some(t) => {
                self.token = t;
                true
            }
            None => false,
        }
    }

    fn token(&self) -> &Token {
        &self.token
    }

    fn token_mut(&mut self) -> &mut Token {
        &mut self.token
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::{texts, tokens};
    use crate::tokenizer::UnicodeWordTokenizer;
    use tantivy::tokenizer::RawTokenizer;

    fn lowered(text: &str) -> Vec<String> {
        texts(&tokens(
            LowerCaser.transform(UnicodeWordTokenizer::new()),
            text,
        ))
    }

    fn edged(min: usize, max: usize, prefix_only: bool, text: &str) -> Vec<String> {
        let chain = EdgeNgramFilter::new(min, max, prefix_only)
            .transform(LowerCaser.transform(UnicodeWordTokenizer::new()));
        texts(&tokens(chain, text))
    }

    fn shingled(min: usize, max: usize, text: &str) -> Vec<String> {
        let chain = ShingleFilter::new(min, max)
            .transform(LowerCaser.transform(UnicodeWordTokenizer::new()));
        texts(&tokens(chain, text))
    }

    // --- LowerCaser -------------------------------------------------------------

    #[test]
    fn lowercases_ascii() {
        assert_eq!(lowered("Hello WORLD MiXeD"), ["hello", "world", "mixed"]);
    }

    #[test]
    fn lowercases_non_ascii() {
        assert_eq!(lowered("ÄPFEL Ärger ΣΟΦΙΑ"), ["äpfel", "ärger", "σοφια"]);
    }

    #[test]
    fn leaves_caseless_scripts_alone() {
        assert_eq!(lowered("తెలుగు ಕನ್ನಡ हिन्दी"), ["తెలుగు", "ಕನ್ನಡ", "हिन्दी"]);
    }

    #[test]
    fn lowercasing_keeps_offsets_and_positions() {
        let toks = tokens(
            LowerCaser.transform(UnicodeWordTokenizer::new()),
            "Hello WORLD",
        );
        assert_eq!(toks[0].position, 0);
        assert_eq!((toks[0].offset_from, toks[0].offset_to), (0, 5));
        assert_eq!(toks[1].position, 1);
        assert_eq!((toks[1].offset_from, toks[1].offset_to), (6, 11));
    }

    #[test]
    fn lowercases_an_unsplit_keyword() {
        let toks = tokens(
            LowerCaser.transform(RawTokenizer::default()),
            "New Delhi, India",
        );
        assert_eq!(texts(&toks), ["new delhi, india"]);
    }

    // --- EdgeNgramFilter --------------------------------------------------------

    #[test]
    fn edge_ngrams_are_prefixes_shortest_first() {
        assert_eq!(edged(1, 4, true, "Shoe"), ["s", "sh", "sho", "shoe"]);
    }

    #[test]
    fn edge_ngrams_stop_at_max() {
        assert_eq!(edged(2, 3, true, "shoes"), ["sh", "sho"]);
    }

    #[test]
    fn edge_ngrams_skip_tokens_shorter_than_min() {
        assert_eq!(edged(3, 5, true, "ab abcd"), ["abc", "abcd"]);
    }

    #[test]
    fn edge_ngrams_without_prefix_only_keep_the_whole_token() {
        // "ab" is shorter than min and "shoes" longer than max: both are emitted
        // whole in addition to any prefixes.
        assert_eq!(
            edged(3, 4, false, "ab shoes"),
            ["ab", "sho", "shoe", "shoes"]
        );
    }

    #[test]
    fn edge_ngrams_cut_on_character_boundaries_not_bytes() {
        // "తెలుగు" is 18 bytes and 6 characters: త ె ల ు గ ు. Byte slicing would
        // panic or emit invalid UTF-8; character slicing gives six prefixes.
        // The first one is the bare consonant త, without its vowel sign - that is
        // deliberate, see `edge_ngrams_let_a_half_typed_indic_word_match`.
        assert_eq!(
            edged(1, 6, true, "తెలుగు"),
            ["త", "తె", "తెల", "తెలు", "తెలుగ", "తెలుగు"]
        );
    }

    #[test]
    fn edge_ngrams_let_a_half_typed_indic_word_match() {
        // Prefixes are cut per code point, not per grapheme cluster. A grapheme
        // cluster keeps a consonant and its vowel sign together, which sounds more
        // correct but is wrong for autocomplete: an Indic keyboard emits the
        // consonant first and the matra on the next keypress, so the user really has
        // typed "త" for a moment. Cutting per code point indexes that state, so the
        // suggestion list is already filtered before the vowel sign arrives.
        let terms = edged(1, 20, true, "తెలుగు");
        assert!(terms.contains(&"త".to_string()));
        assert!(terms.contains(&"తె".to_string()));
        // Same for a conjunct: the virama is its own code point.
        let terms = edged(1, 20, true, "కన్నడ");
        for typed in ["క", "కన", "కన్", "కన్న", "కన్నడ"] {
            assert!(terms.contains(&typed.to_string()), "missing {typed}");
        }
    }

    #[test]
    fn edge_ngrams_of_each_word_share_the_source_offsets() {
        let chain = EdgeNgramFilter::new(1, 2, true).transform(UnicodeWordTokenizer::new());
        let toks = tokens(chain, "ab cd");
        assert_eq!(texts(&toks), ["a", "ab", "c", "cd"]);
        assert_eq!(toks[0].position, 0);
        assert_eq!(toks[1].position, 0);
        assert_eq!(toks[2].position, 1);
        assert_eq!((toks[2].offset_from, toks[2].offset_to), (3, 5));
        assert_eq!((toks[3].offset_from, toks[3].offset_to), (3, 5));
    }

    #[test]
    fn edge_ngrams_of_empty_input() {
        assert_eq!(edged(1, 5, true, ""), Vec::<String>::new());
    }

    // --- ShingleFilter ----------------------------------------------------------

    #[test]
    fn two_grams() {
        assert_eq!(
            shingled(2, 2, "quick brown fox jumps"),
            ["quick brown", "brown fox", "fox jumps"]
        );
    }

    #[test]
    fn three_grams() {
        assert_eq!(
            shingled(3, 3, "quick brown fox jumps"),
            ["quick brown fox", "brown fox jumps"]
        );
    }

    #[test]
    fn two_and_three_grams_together() {
        assert_eq!(
            shingled(2, 3, "a b c d"),
            ["a b", "a b c", "b c", "b c d", "c d"]
        );
    }

    #[test]
    fn shingles_over_indic_text() {
        assert_eq!(shingled(2, 2, "తెలుగు భాష నేర్చుకో"), ["తెలుగు భాష", "భాష నేర్చుకో"]);
    }

    #[test]
    fn too_few_tokens_yields_no_shingles() {
        assert_eq!(shingled(2, 3, "lonely"), Vec::<String>::new());
        assert_eq!(shingled(3, 3, "two words"), Vec::<String>::new());
        assert_eq!(shingled(2, 3, ""), Vec::<String>::new());
    }

    #[test]
    fn shingle_positions_and_offsets() {
        let chain = ShingleFilter::new(2, 2).transform(UnicodeWordTokenizer::new());
        let toks = tokens(chain, "quick brown fox");
        assert_eq!(toks.len(), 2);
        assert_eq!(toks[0].position, 0);
        assert_eq!(toks[0].position_length, 2);
        assert_eq!((toks[0].offset_from, toks[0].offset_to), (0, 11));
        assert_eq!(toks[1].position, 1);
        assert_eq!((toks[1].offset_from, toks[1].offset_to), (6, 15));
    }

    #[test]
    fn shingle_min_gram_is_clamped_to_two() {
        // A 1-gram is the token itself; the root field already holds it.
        assert_eq!(ShingleFilter::new(0, 0).min_gram, 2);
        assert_eq!(ShingleFilter::new(0, 0).max_gram, 2);
        assert_eq!(shingled(1, 2, "a b"), ["a b"]);
    }
}
