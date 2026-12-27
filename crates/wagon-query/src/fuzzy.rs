//! A term within some edits of another, with its first letters fixed.

use std::sync::OnceLock;

use levenshtein_automata::{Distance, LevenshteinAutomatonBuilder, DFA, SINK_STATE};
use tantivy::query::{AutomatonWeight, EnableScoring, FuzzyTermQuery, Query, TermQuery, Weight};
use tantivy::schema::{Field, IndexRecordOption, Term};
use tantivy_fst::Automaton;

/// Every term within `distance` edits of `text` that starts with its first
/// `prefix_length` characters.
///
/// `distance` is 1 or 2.
pub(crate) fn fuzzy_term(
    field: Field,
    text: &str,
    distance: u8,
    transpositions: bool,
    prefix_length: u32,
) -> Box<dyn Query> {
    let term = Term::from_field_text(field, text);
    if prefix_length == 0 {
        return Box::new(FuzzyTermQuery::new(term, distance, transpositions));
    }
    match text.char_indices().nth(prefix_length as usize) {
        Some((at, _)) => Box::new(PrefixedFuzzyQuery {
            field,
            prefix: text[..at].to_string(),
            rest: text[at..].to_string(),
            distance,
            transpositions,
        }),
        // All of it is fixed, so nothing is left to misspell.
        None => Box::new(TermQuery::new(term, IndexRecordOption::WithFreqs)),
    }
}

#[derive(Debug, Clone)]
struct PrefixedFuzzyQuery {
    field: Field,
    prefix: String,
    rest: String,
    distance: u8,
    transpositions: bool,
}

impl Query for PrefixedFuzzyQuery {
    fn weight(&self, _: EnableScoring<'_>) -> tantivy::Result<Box<dyn Weight>> {
        Ok(Box::new(AutomatonWeight::new(
            self.field,
            PrefixThenFuzzy {
                prefix: self.prefix.clone().into_bytes(),
                rest: builder(self.distance, self.transpositions).build_dfa(&self.rest),
            },
        )))
    }
}

/// Building one of these takes milliseconds and does not depend on the term.
fn builder(distance: u8, transpositions: bool) -> &'static LevenshteinAutomatonBuilder {
    static BUILDERS: [[OnceLock<LevenshteinAutomatonBuilder>; 2]; 2] = [
        [OnceLock::new(), OnceLock::new()],
        [OnceLock::new(), OnceLock::new()],
    ];
    let distance = distance.clamp(1, 2);
    BUILDERS[usize::from(distance - 1)][usize::from(transpositions)]
        .get_or_init(|| LevenshteinAutomatonBuilder::new(distance, transpositions))
}

struct PrefixThenFuzzy {
    prefix: Vec<u8>,
    rest: DFA,
}

#[derive(Clone, Copy)]
enum State {
    /// This many bytes of the prefix have been read.
    Prefix(usize),
    Rest(u32),
    Dead,
}

impl PrefixThenFuzzy {
    fn after(&self, matched: usize) -> State {
        if matched == self.prefix.len() {
            State::Rest(self.rest.initial_state())
        } else {
            State::Prefix(matched)
        }
    }
}

impl Automaton for PrefixThenFuzzy {
    type State = State;

    fn start(&self) -> State {
        self.after(0)
    }

    fn is_match(&self, state: &State) -> bool {
        matches!(state, State::Rest(s) if matches!(self.rest.distance(*s), Distance::Exact(_)))
    }

    fn can_match(&self, state: &State) -> bool {
        match state {
            State::Prefix(_) => true,
            State::Rest(s) => *s != SINK_STATE,
            State::Dead => false,
        }
    }

    fn accept(&self, state: &State, byte: u8) -> State {
        match state {
            State::Prefix(n) if self.prefix[*n] == byte => self.after(n + 1),
            State::Rest(s) => State::Rest(self.rest.transition(*s, byte)),
            _ => State::Dead,
        }
    }
}
