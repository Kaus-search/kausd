//! Query-time synonym expansion.
//!
//! A [`SynonymFilter`] emits, for every token it is given, that token followed
//! by every other member of its group -- all at the same position, so a phrase
//! query treats them as alternatives at one spot rather than as a run of
//! consecutive words.
//!
//! **This filter belongs in a field's `search_analyzer` and not in its
//! `analyzer`.** An analyzer carrying synonyms that is used to *write* the
//! index is index-time expansion, which cannot be changed without reindexing
//! and which skews IDF: a term expanded into five makes all five look five
//! times commoner than they are. [ADR 0005](../../../docs/adr/0005-synonyms.md)
//! records why Wagon does this at query time only.
//!
//! Multi-word synonyms are not supported and are refused when a set is built,
//! because Tantivy's filters are a sequence in and a sequence out: there is no
//! position graph, so a single token cannot be made to occupy the two
//! positions that `new york` occupies, and a phrase query over an expansion
//! that pretended otherwise would match text that is not there.

use std::collections::HashMap;
use std::sync::Arc;

use tantivy::tokenizer::{Token, TokenFilter, TokenStream, Tokenizer};

/// What is wrong with a synonym rule, in the words the user needs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SynonymError {
    /// A term in the rule contains whitespace.
    MultiWord { rule: String, term: String },
    /// A rule names fewer than two terms, so it says nothing.
    TooFewTerms { rule: String },
    /// A term is empty.
    Empty { rule: String },
}

impl std::fmt::Display for SynonymError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            SynonymError::MultiWord { rule, term } => write!(
                f,
                "synonym rule `{rule}` has the multi-word term `{term}`. Wagon expands \
                 synonyms at query time through a token filter, which emits one token \
                 per token and cannot make `{term}` occupy the several positions its \
                 words occupy, so a phrase query across it would match text that is \
                 not there. Single-word terms only"
            ),
            SynonymError::TooFewTerms { rule } => write!(
                f,
                "synonym rule `{rule}` names fewer than two terms, so it makes nothing \
                 equivalent to anything"
            ),
            SynonymError::Empty { rule } => {
                write!(f, "synonym rule `{rule}` has an empty term")
            }
        }
    }
}

impl std::error::Error for SynonymError {}

/// A set of equivalence groups, ready to expand tokens.
///
/// Built once per analyzer and shared: expansion is a hash lookup per token,
/// and the groups behind it never change for the life of the analyzer.
#[derive(Debug, Clone, Default)]
pub struct SynonymSet {
    /// Lowercased term -> every term of its group, the term itself included.
    by_term: Arc<HashMap<String, Arc<Vec<String>>>>,
}

impl SynonymSet {
    /// Build from rules, each a group of equivalent terms.
    ///
    /// Groups that share a term are merged, so `a, b` and `b, c` make one
    /// group of three rather than two that disagree about `b`. Without the
    /// merge, which of the two a query got would depend on rule order, which
    /// is not something anybody should have to think about.
    pub fn new<I, T>(rules: I) -> Result<Self, SynonymError>
    where
        I: IntoIterator<Item = T>,
        T: AsRef<[String]>,
    {
        // Union-find over terms would be tidier; there are tens of rules in a
        // realistic file and merging by walking is clearer to read.
        let mut groups: Vec<Vec<String>> = Vec::new();

        for rule in rules {
            let terms = rule.as_ref();
            let printable = terms.join(", ");
            if terms.len() < 2 {
                return Err(SynonymError::TooFewTerms { rule: printable });
            }
            let mut normalised = Vec::with_capacity(terms.len());
            for term in terms {
                let t = term.trim();
                if t.is_empty() {
                    return Err(SynonymError::Empty { rule: printable });
                }
                if t.chars().any(char::is_whitespace) {
                    return Err(SynonymError::MultiWord {
                        rule: printable,
                        term: t.to_string(),
                    });
                }
                let t = t.to_lowercase();
                if !normalised.contains(&t) {
                    normalised.push(t);
                }
            }

            // Fold into any existing group sharing a term.
            let mut hit: Option<usize> = None;
            let mut merged_away: Vec<usize> = Vec::new();
            for (i, group) in groups.iter().enumerate() {
                if group.iter().any(|g| normalised.contains(g)) {
                    match hit {
                        None => hit = Some(i),
                        Some(_) => merged_away.push(i),
                    }
                }
            }
            match hit {
                None => groups.push(normalised),
                Some(i) => {
                    for t in normalised {
                        if !groups[i].contains(&t) {
                            groups[i].push(t);
                        }
                    }
                    // Two existing groups joined by this rule become one.
                    for &j in merged_away.iter().rev() {
                        let gone = groups.remove(j);
                        for t in gone {
                            if !groups[i].contains(&t) {
                                groups[i].push(t);
                            }
                        }
                    }
                }
            }
        }

        let mut by_term: HashMap<String, Arc<Vec<String>>> = HashMap::new();
        for group in groups {
            let shared = Arc::new(group.clone());
            for term in group {
                by_term.insert(term, Arc::clone(&shared));
            }
        }
        Ok(SynonymSet {
            by_term: Arc::new(by_term),
        })
    }

    /// Whether anything is defined at all.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.by_term.is_empty()
    }

    /// How many terms have a group, for reporting.
    #[must_use]
    pub fn len(&self) -> usize {
        self.by_term.len()
    }

    /// The group a term belongs to, if any.
    #[must_use]
    pub fn group_of(&self, term: &str) -> Option<&[String]> {
        self.by_term.get(term).map(|g| g.as_slice())
    }
}

/// Expands each token into its synonym group, at one position.
#[derive(Clone, Debug)]
pub struct SynonymFilter {
    set: SynonymSet,
}

impl SynonymFilter {
    #[must_use]
    pub fn new(set: SynonymSet) -> Self {
        SynonymFilter { set }
    }
}

impl TokenFilter for SynonymFilter {
    type Tokenizer<T: Tokenizer> = SynonymTokenizer<T>;

    fn transform<T: Tokenizer>(self, tokenizer: T) -> Self::Tokenizer<T> {
        SynonymTokenizer {
            inner: tokenizer,
            set: self.set,
        }
    }
}

#[derive(Clone, Debug)]
pub struct SynonymTokenizer<T> {
    inner: T,
    set: SynonymSet,
}

impl<T: Tokenizer> Tokenizer for SynonymTokenizer<T> {
    type TokenStream<'a> = SynonymTokenStream;

    fn token_stream<'a>(&'a mut self, text: &'a str) -> Self::TokenStream<'a> {
        let mut out: Vec<Token> = Vec::new();
        let mut stream = self.inner.token_stream(text);
        while stream.advance() {
            let token = stream.token().clone();
            match self.set.group_of(&token.text) {
                None => out.push(token),
                Some(group) => {
                    // The token itself first, so a search that matches the
                    // word the user typed is scored by that word.
                    out.push(token.clone());
                    for other in group {
                        if *other == token.text {
                            continue;
                        }
                        // Same position and same offsets: an alternative at
                        // this spot, not a word after it. Offsets point at
                        // the text the user actually wrote, which is what a
                        // highlighter needs to mark.
                        out.push(Token {
                            offset_from: token.offset_from,
                            offset_to: token.offset_to,
                            position: token.position,
                            text: other.clone(),
                            position_length: token.position_length,
                        });
                    }
                }
            }
        }
        SynonymTokenStream {
            out: out.into_iter(),
            token: Token::default(),
        }
    }
}

pub struct SynonymTokenStream {
    out: std::vec::IntoIter<Token>,
    token: Token,
}

impl TokenStream for SynonymTokenStream {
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
    use crate::testutil::tokens;
    use crate::tokenizer::UnicodeWordTokenizer;
    use tantivy::tokenizer::LowerCaser;

    fn set(rules: &[&[&str]]) -> SynonymSet {
        let owned: Vec<Vec<String>> = rules
            .iter()
            .map(|r| r.iter().map(|s| (*s).to_string()).collect())
            .collect();
        SynonymSet::new(owned).expect("a valid set")
    }

    /// Every token's text, with its position, so "same position" is testable.
    fn expand(set: SynonymSet, text: &str) -> Vec<(String, usize)> {
        let chain =
            SynonymFilter::new(set).transform(LowerCaser.transform(UnicodeWordTokenizer::new()));
        tokens(chain, text)
            .into_iter()
            .map(|t| (t.text, t.position))
            .collect()
    }

    #[test]
    fn a_term_brings_its_group_with_it() {
        let got = expand(set(&[&["laptop", "notebook", "ultrabook"]]), "laptop");
        let words: Vec<&str> = got.iter().map(|(t, _)| t.as_str()).collect();
        assert_eq!(words, ["laptop", "notebook", "ultrabook"]);
    }

    #[test]
    fn the_word_that_was_typed_comes_first() {
        // Not cosmetic: the first token at a position is the one a scorer
        // and a highlighter reach for, and it should be the user's word.
        for typed in ["notebook", "ultrabook"] {
            let got = expand(set(&[&["laptop", "notebook", "ultrabook"]]), typed);
            assert_eq!(got[0].0, typed, "{typed} should lead its own expansion");
            assert_eq!(got.len(), 3);
        }
    }

    #[test]
    fn every_alternative_sits_at_one_position() {
        // The property the whole design rests on. If the alternatives
        // advanced the position, `"laptop case"` would become a phrase
        // query for four consecutive words and match nothing.
        let got = expand(set(&[&["laptop", "notebook"]]), "laptop case");
        assert_eq!(
            got,
            vec![
                ("laptop".into(), 0),
                ("notebook".into(), 0),
                ("case".into(), 1),
            ]
        );
    }

    #[test]
    fn a_word_with_no_group_is_untouched() {
        let got = expand(set(&[&["laptop", "notebook"]]), "quick brown fox");
        let words: Vec<&str> = got.iter().map(|(t, _)| t.as_str()).collect();
        assert_eq!(words, ["quick", "brown", "fox"]);
    }

    #[test]
    fn groups_sharing_a_term_become_one() {
        // `a,b` and `b,c` must not leave two groups that disagree about `b`,
        // because then what a query for `b` expanded to would depend on the
        // order the rules were written in.
        let s = set(&[&["car", "automobile"], &["automobile", "motorcar"]]);
        let mut group: Vec<String> = s.group_of("car").expect("a group").to_vec();
        group.sort();
        assert_eq!(group, ["automobile", "car", "motorcar"]);
        // and every member agrees
        for term in ["car", "automobile", "motorcar"] {
            assert_eq!(
                s.group_of(term).map(<[String]>::len),
                Some(3),
                "{term} should see the whole merged group"
            );
        }
    }

    #[test]
    fn three_rules_chained_through_shared_terms_all_merge() {
        let s = set(&[&["a", "b"], &["c", "d"], &["b", "c"]]);
        let mut group: Vec<String> = s.group_of("a").expect("a group").to_vec();
        group.sort();
        assert_eq!(group, ["a", "b", "c", "d"], "the chain should join both");
    }

    #[test]
    fn a_multi_word_term_is_refused_and_says_why() {
        let err = SynonymSet::new(vec![vec!["ny".to_string(), "new york".to_string()]])
            .expect_err("multi-word should be refused");
        let msg = err.to_string();
        assert!(msg.contains("new york"), "{msg}");
        assert!(
            msg.contains("phrase query"),
            "the refusal should say what would break: {msg}"
        );
    }

    #[test]
    fn a_rule_that_says_nothing_is_refused() {
        let err = SynonymSet::new(vec![vec!["lonely".to_string()]])
            .expect_err("one term is not a synonym");
        assert!(err.to_string().contains("fewer than two"), "{err}");
    }

    #[test]
    fn terms_are_matched_case_insensitively() {
        // The filter sits after a lowercaser, so the set must be lowercased
        // too or an uppercase rule would silently never fire.
        let got = expand(set(&[&["Laptop", "NOTEBOOK"]]), "LAPTOP");
        let words: Vec<&str> = got.iter().map(|(t, _)| t.as_str()).collect();
        assert_eq!(words, ["laptop", "notebook"]);
    }

    #[test]
    fn offsets_point_at_the_text_that_was_typed() {
        // A highlighter marks by offset. An alternative that carried its own
        // offsets would mark the wrong span, or no span at all.
        let chain = SynonymFilter::new(set(&[&["laptop", "notebook"]]))
            .transform(LowerCaser.transform(UnicodeWordTokenizer::new()));
        let got = tokens(chain, "a laptop");
        let expanded: Vec<_> = got.iter().filter(|t| t.position == 1).collect();
        assert_eq!(expanded.len(), 2);
        for t in expanded {
            assert_eq!((t.offset_from, t.offset_to), (2, 8), "{}", t.text);
        }
    }

    #[test]
    fn an_empty_set_changes_nothing() {
        let s = SynonymSet::new(Vec::<Vec<String>>::new()).expect("empty is fine");
        assert!(s.is_empty());
        let got = expand(s, "nothing here is special");
        assert_eq!(got.len(), 4);
    }
}
