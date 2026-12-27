//! The terms an index holds near a word: the half of a suggestion that reads
//! segments. [`wagon_core::suggest`] has the other half, which decides.

use std::sync::LazyLock;

use levenshtein_automata::{Distance, LevenshteinAutomatonBuilder, DFA, SINK_STATE};
use tantivy::tokenizer::TokenStream;
use tantivy::{Searcher, Term};
use tantivy_fst::Automaton;
use wagon_core::suggest::{Candidates, Near, TermSuggest};
use wagon_core::{FieldType, Result, WagonError};

use crate::ctx::QueryCtx;

/// The longest word worth correcting. The automaton grows with the word, and
/// nothing this long was mistyped by hand.
const MAX_WORD: usize = 64;

/// Building the tables an automaton is cut from takes longer than most
/// searches, and there are two of them for the life of the process.
static WITHIN: LazyLock<[LevenshteinAutomatonBuilder; 2]> =
    LazyLock::new(|| [1, 2].map(|edits| LevenshteinAutomatonBuilder::new(edits, true)));

/// Tantivy walks its dictionary with one of these and does not export its own.
struct Within(DFA);

impl Automaton for Within {
    type State = u32;

    fn start(&self) -> u32 {
        self.0.initial_state()
    }

    fn is_match(&self, state: &u32) -> bool {
        matches!(self.0.distance(*state), Distance::Exact(_))
    }

    fn can_match(&self, state: &u32) -> bool {
        *state != SINK_STATE
    }

    fn accept(&self, state: &u32, byte: u8) -> u32 {
        self.0.transition(*state, byte)
    }
}

/// What these searchers hold near each word of the text.
///
/// A document deleted and not yet merged away still counts, as it does towards
/// a score: both read the frequency the segment was written with.
pub fn candidates(
    ctx: &QueryCtx,
    searchers: &[Searcher],
    spec: &TermSuggest,
) -> Result<Vec<Candidates>> {
    let (field, _) = ctx.resolve(&spec.field)?;
    let internal = |e: &dyn std::fmt::Display| {
        WagonError::Internal(format!("reading the terms of {}: {e}", spec.field))
    };

    let mut words = words(ctx, spec)?;
    for word in &mut words {
        let term = Term::from_field_text(field, &word.term);
        for searcher in searchers {
            word.freq += searcher.doc_freq(&term).map_err(|e| internal(&e))?;
        }
        let length = word.term.chars().count();
        if length < spec.min_word_length || length > MAX_WORD {
            continue;
        }

        let builder = &WITHIN[usize::from(spec.max_edits.clamp(1, 2)) - 1];
        let dfa = builder.build_dfa(&word.term);
        let prefix: String = word.term.chars().take(spec.prefix_length).collect();
        for segment in searchers.iter().flat_map(Searcher::segment_readers) {
            let inverted = segment.inverted_index(field).map_err(|e| internal(&e))?;
            let mut terms = inverted
                .terms()
                .search(Within(builder.build_dfa(&word.term)))
                .ge(&prefix)
                .into_stream()
                .map_err(|e| internal(&e))?;
            while terms.advance() {
                let key = terms.key();
                if !key.starts_with(prefix.as_bytes()) {
                    break;
                }
                if key == word.term.as_bytes() {
                    continue;
                }
                let (Distance::Exact(edits), Ok(text)) = (dfa.eval(key), std::str::from_utf8(key))
                else {
                    continue;
                };
                let freq = u64::from(terms.value().doc_freq);
                word.near
                    .entry(text.to_string())
                    .and_modify(|n| n.freq += freq)
                    .or_insert(Near { edits, freq });
            }
        }
        word.trim();
    }
    Ok(words)
}

/// The text as the field was indexed, a word at a time.
///
/// The field's own chain and not its search variant: a synonym is a second
/// word at one position, and nobody typed it.
fn words(ctx: &QueryCtx, spec: &TermSuggest) -> Result<Vec<Candidates>> {
    let (_, def) = ctx.resolve(&spec.field)?;
    let analyzer = match &def.ftype {
        FieldType::Text { analyzer, .. } => analyzer.as_str(),
        FieldType::Keyword { lowercase: true } => wagon_analysis::KEYWORD_LOWER,
        FieldType::Keyword { lowercase: false } => wagon_analysis::KEYWORD,
        other => {
            return Err(WagonError::Query(format!(
                "field {} is {other:?}; suggestions need a text or keyword field",
                spec.field
            )))
        }
    };
    let mut chain = ctx.tokenizers.get(analyzer).ok_or_else(|| {
        WagonError::Query(format!(
            "analyzer {analyzer:?} is not registered for field {}",
            spec.field
        ))
    })?;
    let mut out = Vec::new();
    let mut stream = chain.token_stream(&spec.text);
    while stream.advance() {
        let token = stream.token();
        out.push(Candidates {
            term: token.text.clone(),
            start: token.offset_from,
            end: token.offset_to,
            freq: 0,
            near: Default::default(),
        });
    }
    Ok(out)
}
