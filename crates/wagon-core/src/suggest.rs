//! "Did you mean": terms an index holds that are close to one a user typed.
//!
//! A suggestion is made of two halves so that it can be made of several nodes.
//! Each node reports the terms its own shards hold near each word, with how
//! many documents hold them ([`Candidates`]); [`choose`] adds those up and only
//! then decides anything. Deciding on each node would be wrong in a way that is
//! hard to see: a word spelled correctly on one shard and missing from another
//! would be "corrected", and a common term would be ranked by whichever slice
//! of it a node happened to have.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

/// Words shorter than this are not corrected. Almost every three-letter word
/// is two edits from almost every other.
pub const DEFAULT_MIN_WORD_LENGTH: usize = 4;

/// How many near terms a node reports for one word, closest and commonest
/// first. Enough that the cut falls among terms nobody would be shown.
pub const MAX_CANDIDATES: usize = 1_000;

/// When a word is worth correcting.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SuggestMode {
    /// Only when no document holds it.
    #[default]
    Missing,
    /// Only by terms more documents hold than hold it.
    Popular,
    /// By anything close enough.
    Always,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SuggestSort {
    /// Closest first, then the more frequent.
    #[default]
    Score,
    /// Most frequent first, then the closer.
    Frequency,
}

/// Correct each word of `text` against the terms of `field`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TermSuggest {
    pub field: String,
    pub text: String,
    /// Suggestions per word.
    #[serde(default = "default_size")]
    pub size: usize,
    #[serde(default)]
    pub mode: SuggestMode,
    #[serde(default)]
    pub sort: SuggestSort,
    /// Edits a suggestion may be away, 1 or 2. Swapping two neighbouring
    /// letters is one.
    #[serde(default = "default_max_edits")]
    pub max_edits: u8,
    /// Leading characters that must match exactly. People rarely mistype the
    /// first letter, and requiring it is most of what makes this cheap.
    #[serde(default = "default_prefix_length")]
    pub prefix_length: usize,
    #[serde(default = "default_min_word_length")]
    pub min_word_length: usize,
    /// The lowest score a suggestion may have.
    #[serde(default = "default_accuracy")]
    pub accuracy: f64,
}

fn default_size() -> usize {
    5
}
fn default_max_edits() -> u8 {
    2
}
fn default_prefix_length() -> usize {
    1
}
fn default_min_word_length() -> usize {
    DEFAULT_MIN_WORD_LENGTH
}
fn default_accuracy() -> f64 {
    0.5
}

impl TermSuggest {
    pub fn new(field: impl Into<String>, text: impl Into<String>) -> Self {
        TermSuggest {
            field: field.into(),
            text: text.into(),
            size: default_size(),
            mode: SuggestMode::default(),
            sort: SuggestSort::default(),
            max_edits: default_max_edits(),
            prefix_length: default_prefix_length(),
            min_word_length: default_min_word_length(),
            accuracy: default_accuracy(),
        }
    }
}

/// The near terms found for one word, before anything is decided about them.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Candidates {
    /// The word as the field's analyzer left it.
    pub term: String,
    /// Where it is in the text, in bytes.
    pub start: usize,
    pub end: usize,
    /// Documents holding the word itself.
    pub freq: u64,
    pub near: BTreeMap<String, Near>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Near {
    pub edits: u8,
    pub freq: u64,
}

impl Candidates {
    /// Keep the [`MAX_CANDIDATES`] closest, commonest first among equals.
    pub fn trim(&mut self) {
        if self.near.len() <= MAX_CANDIDATES {
            return;
        }
        let mut all: Vec<(String, Near)> = std::mem::take(&mut self.near).into_iter().collect();
        all.sort_by(|a, b| {
            (a.1.edits, std::cmp::Reverse(a.1.freq), &a.0).cmp(&(
                b.1.edits,
                std::cmp::Reverse(b.1.freq),
                &b.0,
            ))
        });
        all.truncate(MAX_CANDIDATES);
        self.near = all.into_iter().collect();
    }
}

/// One word and what it might have been.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Suggested {
    pub text: String,
    pub start_offset: usize,
    pub end_offset: usize,
    pub options: Vec<Suggestion>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Suggestion {
    pub text: String,
    /// One for the word itself, falling with each edit, faster for short ones.
    pub score: f64,
    /// Documents holding it.
    pub freq: u64,
}

/// Add up what every node found and pick.
///
/// Each part lists the same words in the same order, because each was cut from
/// the same text by the same analyzer.
pub fn choose(spec: &TermSuggest, parts: Vec<Vec<Candidates>>) -> Vec<Suggested> {
    let mut words: Vec<Candidates> = Vec::new();
    for part in parts {
        for (i, found) in part.into_iter().enumerate() {
            let Some(word) = words.get_mut(i) else {
                words.push(found);
                continue;
            };
            word.freq += found.freq;
            for (term, near) in found.near {
                word.near
                    .entry(term)
                    .and_modify(|n| n.freq += near.freq)
                    .or_insert(near);
            }
        }
    }
    words
        .into_iter()
        .map(|word| Suggested {
            options: options(spec, &word),
            text: word.term,
            start_offset: word.start,
            end_offset: word.end,
        })
        .collect()
}

fn options(spec: &TermSuggest, word: &Candidates) -> Vec<Suggestion> {
    if spec.mode == SuggestMode::Missing && word.freq > 0 {
        return Vec::new();
    }
    let length = word.term.chars().count();
    let mut out: Vec<Suggestion> = word
        .near
        .iter()
        .filter(|(_, n)| spec.mode != SuggestMode::Popular || n.freq > word.freq)
        .map(|(term, n)| Suggestion {
            // Lucene's: the share of the shorter word left alone.
            score: 1.0 - f64::from(n.edits) / length.min(term.chars().count()).max(1) as f64,
            text: term.clone(),
            freq: n.freq,
        })
        .filter(|s| s.score >= spec.accuracy)
        .collect();
    out.sort_by(|a, b| {
        let closer = b.score.total_cmp(&a.score);
        let commoner = b.freq.cmp(&a.freq);
        match spec.sort {
            SuggestSort::Score => closer.then(commoner),
            SuggestSort::Frequency => commoner.then(closer),
        }
        // Two runs over the same data have to agree.
        .then_with(|| a.text.cmp(&b.text))
    });
    out.truncate(spec.size);
    out
}

/// Edits between two words, where swapping neighbours is one.
///
/// The reference for the automaton the real engine uses, and what the
/// in-memory one uses outright.
pub fn edits(a: &str, b: &str) -> usize {
    let a: Vec<char> = a.chars().collect();
    let b: Vec<char> = b.chars().collect();
    let mut rows = vec![vec![0usize; b.len() + 1]; a.len() + 1];
    for (i, row) in rows.iter_mut().enumerate() {
        row[0] = i;
    }
    for (j, cell) in rows[0].iter_mut().enumerate() {
        *cell = j;
    }
    for i in 1..=a.len() {
        for j in 1..=b.len() {
            let differs = usize::from(a[i - 1] != b[j - 1]);
            let mut best = (rows[i - 1][j] + 1)
                .min(rows[i][j - 1] + 1)
                .min(rows[i - 1][j - 1] + differs);
            if i > 1 && j > 1 && a[i - 1] == b[j - 2] && a[i - 2] == b[j - 1] {
                best = best.min(rows[i - 2][j - 2] + 1);
            }
            rows[i][j] = best;
        }
    }
    rows[a.len()][b.len()]
}

#[cfg(test)]
mod tests {
    use super::*;

    fn word(freq: u64, near: &[(&str, u8, u64)]) -> Vec<Candidates> {
        vec![Candidates {
            term: "serach".into(),
            start: 0,
            end: 6,
            freq,
            near: near
                .iter()
                .map(|(t, edits, freq)| {
                    (
                        t.to_string(),
                        Near {
                            edits: *edits,
                            freq: *freq,
                        },
                    )
                })
                .collect(),
        }]
    }

    fn texts(spec: &TermSuggest, parts: Vec<Vec<Candidates>>) -> Vec<String> {
        choose(spec, parts)
            .remove(0)
            .options
            .into_iter()
            .map(|o| o.text)
            .collect()
    }

    #[test]
    fn a_word_one_node_holds_is_not_missing() {
        let spec = TermSuggest::new("title", "serach");
        let near = [("search", 1, 9)];
        assert_eq!(
            texts(&spec, vec![word(0, &near), word(0, &near)]),
            ["search"]
        );
        assert!(texts(&spec, vec![word(0, &near), word(1, &near)]).is_empty());
    }

    #[test]
    fn popularity_is_counted_over_every_node() {
        let mut spec = TermSuggest::new("title", "serach");
        spec.mode = SuggestMode::Popular;
        // Three on each node is fewer than four, and six is more.
        let one = || word(2, &[("search", 1, 1)]);
        assert!(texts(&spec, vec![one(), one()]).is_empty());
        let two = || word(2, &[("search", 1, 3)]);
        assert_eq!(texts(&spec, vec![two(), two()]), ["search"]);
    }

    #[test]
    fn closeness_or_frequency_decides_the_order() {
        let mut spec = TermSuggest::new("title", "serach");
        let near = [("search", 1, 2), ("sketch", 2, 50), ("seracs", 1, 1)];
        assert_eq!(
            texts(&spec, vec![word(0, &near)]),
            ["search", "seracs", "sketch"]
        );
        spec.sort = SuggestSort::Frequency;
        assert_eq!(texts(&spec, vec![word(0, &near)])[0], "sketch");
        spec.size = 1;
        assert_eq!(texts(&spec, vec![word(0, &near)]).len(), 1);
    }

    #[test]
    fn swapping_neighbours_is_one_edit() {
        assert_eq!(edits("search", "serach"), 1);
        assert_eq!(edits("kitten", "sitting"), 3);
        assert_eq!(edits("", "abc"), 3);
    }
}
