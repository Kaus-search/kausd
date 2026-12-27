//! Tokenisers.
//!
//! The only tokeniser Wagon indexes text with is [`UnicodeWordTokenizer`]. The reason
//! this crate exists is in its doc comment: a tokeniser that splits on "non
//! alphanumeric" characters silently destroys Indic search quality, and the damage is
//! invisible in tests written in English.

use tantivy::tokenizer::{Token, TokenStream, Tokenizer};
use unicode_segmentation::{UnicodeSegmentation, UnicodeWordIndices};

/// Splits text into words at [UAX #29](https://unicode.org/reports/tr29/) word
/// boundaries.
///
/// Why not split on "anything that is not a letter or digit"? Because in Telugu,
/// Tamil, Kannada, Malayalam, Hindi and the rest of the Brahmic family, a word is
/// spelled with letters *plus* combining marks: vowel signs (matras) and the virama
/// that forms conjuncts. Those marks are `Mn`/`Mc`, not letters, so a naive splitter
/// cuts them out and turns one word into a handful of consonant fragments:
///
/// ```text
/// కన్నడ  ->  క | న | నడ      (naive)
/// కన్నడ  ->  కన్నడ            (UAX #29)
/// ```
///
/// Nothing fails loudly when that happens. The index builds, queries run, and recall
/// is quietly wrong for every non-Latin script. UAX #29 treats the marks as `Extend`,
/// so they stay attached to the base letter and the word survives intact.
///
/// `unicode_word_indices` additionally drops boundary segments that contain no
/// alphanumeric character, so punctuation, whitespace, emoji and symbols act as
/// separators and never become terms of their own.
#[derive(Clone, Default, Debug)]
pub struct UnicodeWordTokenizer {
    token: Token,
}

impl UnicodeWordTokenizer {
    pub fn new() -> Self {
        Self::default()
    }
}

pub struct UnicodeWordTokenStream<'a> {
    words: UnicodeWordIndices<'a>,
    token: &'a mut Token,
}

impl Tokenizer for UnicodeWordTokenizer {
    type TokenStream<'a> = UnicodeWordTokenStream<'a>;

    fn token_stream<'a>(&'a mut self, text: &'a str) -> Self::TokenStream<'a> {
        self.token.reset();
        UnicodeWordTokenStream {
            words: text.unicode_word_indices(),
            token: &mut self.token,
        }
    }
}

impl TokenStream for UnicodeWordTokenStream<'_> {
    fn advance(&mut self) -> bool {
        let Some((offset, word)) = self.words.next() else {
            return false;
        };
        // `reset` leaves position at usize::MAX, so the first token lands on 0.
        self.token.position = self.token.position.wrapping_add(1);
        self.token.offset_from = offset;
        self.token.offset_to = offset + word.len();
        self.token.position_length = 1;
        self.token.text.clear();
        self.token.text.push_str(word);
        true
    }

    fn token(&self) -> &Token {
        self.token
    }

    fn token_mut(&mut self) -> &mut Token {
        self.token
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::{texts, tokens};

    fn words(text: &str) -> Vec<String> {
        texts(&tokens(UnicodeWordTokenizer::new(), text))
    }

    // --- Indic scripts ----------------------------------------------------------
    //
    // Every assertion below is a word that a "split on non-alphanumeric" tokeniser
    // gets wrong. The expected output is the whole word, never a fragment.

    #[test]
    fn telugu_words_stay_whole() {
        // "telugu bhasha" - the Telugu language. Vowel signs U+0C41 and U+0C41,
        // which a naive splitter treats as separators.
        assert_eq!(words("తెలుగు భాష"), ["తెలుగు", "భాష"]);
    }

    #[test]
    fn tamil_words_stay_whole() {
        // "tamil mozhi". The first word ends in a virama (U+0BCD).
        assert_eq!(words("தமிழ் மொழி"), ["தமிழ்", "மொழி"]);
    }

    #[test]
    fn kannada_conjunct_is_not_split() {
        // "kannada bhashe". The virama in ನ್ನ (U+0CCD) forms a conjunct and must
        // not act as a boundary.
        assert_eq!(words("ಕನ್ನಡ ಭಾಷೆ"), ["ಕನ್ನಡ", "ಭಾಷೆ"]);
    }

    #[test]
    fn malayalam_words_stay_whole() {
        // "malayalam bhasha", including the chillu/anusvara ം (U+0D02).
        assert_eq!(words("മലയാളം ഭാഷ"), ["മലയാളം", "ഭാഷ"]);
    }

    #[test]
    fn devanagari_conjunct_is_not_split() {
        // "hindi bhasha". The virama in न्दी (U+094D) forms न्द.
        assert_eq!(words("हिन्दी भाषा"), ["हिन्दी", "भाषा"]);
    }

    #[test]
    fn indic_words_keep_their_byte_offsets() {
        let text = "తెలుగు భాష";
        let toks = tokens(UnicodeWordTokenizer::new(), text);
        assert_eq!(toks.len(), 2);
        assert_eq!(toks[0].position, 0);
        assert_eq!(&text[toks[0].offset_from..toks[0].offset_to], "తెలుగు");
        assert_eq!(toks[1].position, 1);
        assert_eq!(&text[toks[1].offset_from..toks[1].offset_to], "భాష");
    }

    #[test]
    fn longer_indic_sentence_is_word_per_token() {
        assert_eq!(words("ఇది ఒక పరీక్ష వాక్యం"), ["ఇది", "ఒక", "పరీక్ష", "వాక్యం"]);
    }

    // --- Mixed and Latin --------------------------------------------------------

    #[test]
    fn mixed_script_and_digits() {
        assert_eq!(words("Hello తెలుగు 123"), ["Hello", "తెలుగు", "123"]);
    }

    #[test]
    fn punctuation_and_emoji_are_separators() {
        assert_eq!(words("hello, world! 🎉 ఓకే"), ["hello", "world", "ఓకే"]);
        assert_eq!(words("🎉🎊"), Vec::<String>::new());
    }

    #[test]
    fn latin_words_split_on_punctuation_but_not_inside_contractions() {
        // UAX #29 keeps the apostrophe inside a contraction (WB6/WB7a) and keeps
        // "3.14" together (WB11/WB12); both are deliberate.
        assert_eq!(
            words("don't stop: 3.14 ok"),
            ["don't", "stop", "3.14", "ok"]
        );
    }

    #[test]
    fn empty_and_blank_input() {
        assert_eq!(words(""), Vec::<String>::new());
        assert_eq!(words("   \n\t "), Vec::<String>::new());
    }

    #[test]
    fn case_is_preserved_by_the_tokenizer_itself() {
        assert_eq!(words("MiXeD Case"), ["MiXeD", "Case"]);
    }
}
