# 5. Synonyms, and why they need a second analyzer

**Status:** accepted · **Date:** 2026-12-16

## Context

[Issue #36][36] shipped stemming and deliberately left synonyms, because the
two are not the same kind of thing. Stemming is a function of a word: `running`
stems to `run` wherever it appears, and the rule is in the code. A synonym list
is a statement about *this corpus* — that here, `laptop` and `notebook` mean
the same thing — and somebody maintains it, changes it, and gets it wrong.

That difference is the whole decision.

## The two ways, and what each costs

**Index time.** Expand when writing. Queries stay exactly as cheap as they
were, and nothing in the query path knows synonyms exist.

Two costs. The list becomes part of the index: changing it means reindexing
every document, which for the corpus sizes Kaus targets is hours. And it skews
IDF. A term expanded into five makes all five look five times commoner than
they are, so a search for the rarest member of a synonym group gets the
ranking of the commonest. That is a quiet, permanent distortion of scoring
that nobody looking at the search results would attribute to the synonym file.

**Query time.** Expand when searching. The list stays editable — a text file
and a reload — and IDF is untouched, because the documents still say what they
said.

Two costs. Every query pays for the expansion. And multi-word synonyms
(`ny` → `new york`) need the analyzer chain to emit a *graph* rather than a
sequence, because the single token `ny` has to occupy the same two positions
that `new york` occupies, or a phrase query spanning it matches wrongly.

## Decision

### 1. Query time, and only query time.

Kaus exists to make things changeable without reindexing. Counters are the
central example: a like changes ranking with no commit and no rewrite. A
synonym list that can only be changed by reindexing the corpus would be the
one piece of ranking configuration in the engine that works the opposite way
from everything else in it.

The IDF argument makes this more than a preference. Index-time expansion
changes scores in a way that cannot be undone without a reindex and cannot be
seen without comparing against a corpus that was built differently. Query-time
expansion is a worse-performing, honest default.

### 2. A field gets a second analyzer, not a cleverer one.

A field names one analyzer today, and the writer and the query compiler both
ask for it by name. That shared-analyzer property is not an implementation
detail: it is what makes highlighting mark the right words, because the
document is analysed with the analyzer that indexed it and the query with the
one that matched it, and they agree.

Synonyms must not be added to that shared analyzer, because an analyzer with
synonyms used at index time *is* index-time expansion. So a text field may
name a `search_analyzer` as well, used only when compiling a query.
Elasticsearch has exactly this split and for exactly this reason.

When a field names no `search_analyzer` it uses its `analyzer`, which is
today's behaviour and most fields' behaviour.

### 3. Multi-word synonyms are refused by name.

Tantivy's token filters are a sequence in and a sequence out. There is no
position graph, so there is no way to make `ny` occupy two positions, and a
phrase query over an expansion that pretends otherwise matches text that is
not there.

The options were to build graph support in the analysis chain, to accept the
wrong phrase matches quietly, or to refuse. Refusing is the house rule, and it
is cheap to say: a synonym rule whose replacement contains a space is rejected
when the index is created, naming the rule. Single-token groups —
`laptop, notebook, ultrabook` — are the overwhelming majority of real synonym
files and all of them work.

This is a smaller feature than Elasticsearch's and it does not pretend
otherwise. The alternative was a bigger one that is wrong in a way users would
find in production rather than at index creation.

### 4. Expansion happens before stemming, and the list is not stemmed for you.

A synonym filter placed after a stemmer would have to match stems, so an
`english` field's list would have to be written in stems — `runn`, not
`running` — which nobody can maintain. The filter runs first and its output is
stemmed like anything else, so `notebook, laptop` on an English field works
whichever form the query uses.

## Consequences

- A synonym list can be changed by updating the index's mapping. No reindex.
- Scores are not distorted: the documents are untouched, so IDF is what the
  corpus actually says.
- Highlighting keeps working, because the index analyzer is unchanged and the
  document is still analysed with the thing that indexed it.
- A phrase query cannot span a multi-word synonym, because there are none.
- Query cost rises with the size of the expansion, and a group of twenty terms
  is twenty terms to look up. That is visible, measurable and the user's
  choice, which index-time skew is not.

[36]: https://github.com/Kaus-search/kausd/issues/36
