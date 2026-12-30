//! Index schema. Declared up front: Wagon has no dynamic mapping, because a field
//! whose type depends on the first document that happened to arrive is a long-term
//! operational hazard.

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum FieldType {
    /// Analysed full text. `analyzer` names an analyzer in the registry.
    Text {
        #[serde(default = "default_analyzer")]
        analyzer: String,
        /// Index 2- and 3-gram shingles plus an edge-ngram field, enabling
        /// search-as-you-type on this field.
        #[serde(default)]
        search_as_you_type: bool,
        /// Record term positions, required for phrase and phrase-prefix queries.
        #[serde(default = "default_true")]
        positions: bool,
    },
    /// Verbatim string. `lowercase` additionally indexes a folded form so
    /// case-insensitive term, prefix and regexp queries are possible.
    Keyword {
        #[serde(default)]
        lowercase: bool,
    },
    I64,
    U64,
    F64,
    Bool,
    /// Epoch milliseconds.
    Date,
    /// Stored, not indexed.
    Json,
    /// A fixed-length vector of `f32`, for similarity search.
    ///
    /// Held as a multi-valued fast field, so it persists, snapshots and
    /// recovers through the machinery every other fast field uses. See
    /// `docs/adr/0004-vector-search.md`, including the reasoning that record
    /// retracts.
    DenseVector {
        /// Length. Every document's vector must have exactly this many
        /// values, and a query's must too -- a similarity between vectors of
        /// different lengths is not a weaker answer, it is a different
        /// question.
        dims: usize,
        #[serde(default)]
        similarity: Similarity,
    },
}

/// How close two vectors are.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Similarity {
    /// Angle only, ignoring length. The usual choice for text embeddings,
    /// and the default for that reason.
    #[default]
    Cosine,
    /// Straight dot product. Right when the vectors are already normalised
    /// and the caller wants length to count.
    DotProduct,
    /// Straight-line distance, turned into a score so that nearer is higher.
    L2,
}

impl Similarity {
    /// Higher is nearer, for every variant, because that is what a score has
    /// to mean when it is combined with other scores.
    pub fn score(self, a: &[f32], b: &[f32]) -> f32 {
        match self {
            Similarity::Cosine => {
                let (mut dot, mut na, mut nb) = (0.0f32, 0.0f32, 0.0f32);
                for (x, y) in a.iter().zip(b) {
                    dot += x * y;
                    na += x * x;
                    nb += y * y;
                }
                let denom = na.sqrt() * nb.sqrt();
                if denom == 0.0 {
                    // A zero vector has no direction, so it has no angle to
                    // anything. Zero rather than NaN: a NaN would poison any
                    // expression that multiplied by it.
                    return 0.0;
                }
                // Shifted into 0..1, as Elasticsearch reports it, so a score
                // is never negative and never reorders a `script_score` that
                // multiplies by it.
                (1.0 + dot / denom) / 2.0
            }
            Similarity::DotProduct => a.iter().zip(b).map(|(x, y)| x * y).sum(),
            Similarity::L2 => {
                let d2: f32 = a.iter().zip(b).map(|(x, y)| (x - y) * (x - y)).sum();
                // Nearer must score higher, and the reciprocal keeps it
                // positive and finite: identical vectors score 1.
                1.0 / (1.0 + d2.sqrt())
            }
        }
    }
}

fn default_analyzer() -> String {
    "standard".to_string()
}
fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
// No `deny_unknown_fields` here, unlike its neighbours: the field type is
// `#[serde(flatten)]`, and serde cannot combine the two. The flattened
// keys arrive as unknown ones and `{"type": "text"}` stops parsing.
pub struct FieldDef {
    pub name: String,
    #[serde(flatten)]
    pub ftype: FieldType,
    /// Returned in `_source`. Defaults to true.
    ///
    /// `false` keeps the field searchable and keeps it out of every
    /// response: the shape for a column that exists to be matched on and
    /// never to be shown.
    ///
    /// It survives `_update`, as of 1.7.0. Until then a partial update
    /// rebuilt the document from the fields the *index* stores, so an
    /// unstored field was not there to be rebuilt and was dropped: the
    /// update returned 200 and the field stopped matching. The update reads
    /// the document store's whole body now, which is why the store keeps
    /// one.
    #[serde(default = "default_true")]
    pub stored: bool,
    /// Searchable.
    #[serde(default = "default_true")]
    pub indexed: bool,
    /// Available as a columnar fast field: required for sorting, aggregating,
    /// and for reading the field inside a ranking expression.
    #[serde(default)]
    pub fast: bool,
    /// May hold several values per document.
    #[serde(default)]
    pub multi: bool,
}

/// A counter field lives outside the inverted index, in a column updated in place.
/// This is the engine's central performance idea: a like or a view must not cost a
/// document reindex.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CounterDef {
    pub name: String,
    #[serde(rename = "type")]
    pub ctype: CounterType,
    #[serde(default)]
    pub default: Option<f64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CounterType {
    I64,
    F64,
    /// A bounded set of i64, supporting append-if-absent and remove. Intended for
    /// small sets (viewer ids, recent timestamps), not unbounded growth.
    I64Set,
}

impl FieldDef {
    /// Whether this field may hold several values per document.
    ///
    /// A `dense_vector` always may: it *is* a row of numbers, and asking a
    /// mapping to say `multi: true` beside `dims: 768` would be asking it to
    /// repeat itself and to be wrong in one place when somebody forgets.
    pub fn is_multi(&self) -> bool {
        self.multi || matches!(self.ftype, FieldType::DenseVector { .. })
    }
}

/// An analyzer this index defines, built on one that already exists.
///
/// A field names this by name exactly as it would name a built-in, and the
/// index writes with `base`, less any stop words. The synonyms are added only to the chain used
/// to compile a query, so the list can be changed by updating the mapping
/// and the documents never have to be rewritten.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AnalyzerDef {
    /// What fields call it.
    pub name: String,
    /// The analyzer it is built from: `standard`, `english`, and so on.
    #[serde(default = "default_analyzer")]
    pub base: String,
    /// Groups of interchangeable terms. Every term in a group matches every
    /// other. Groups that share a term are merged, so the order rules are
    /// written in cannot change what a query expands to.
    ///
    /// Single words only. A term with a space in it is refused when the
    /// index is created, because the filter emits one token per token and
    /// cannot make one token occupy the several positions a phrase occupies.
    #[serde(default)]
    pub synonyms: Vec<Vec<String>>,
    /// Words this analyzer drops, when writing and when searching: single
    /// words, or a whole list by name, `_english_`.
    ///
    /// Opt-in, because dropping a word somebody typed is hard to see from the
    /// outside, and unlike the synonyms it is part of the index: changing the
    /// list means reindexing.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub stopwords: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct IndexSchema {
    pub name: String,
    /// Field holding the document id. Must be a `Keyword`.
    #[serde(default = "default_id_field")]
    pub id_field: String,
    pub fields: Vec<FieldDef>,
    #[serde(default)]
    pub counters: Vec<CounterDef>,
    /// Analyzers this index defines for itself, over the built-in ones.
    ///
    /// One can add stop words, which are dropped on both sides, and synonyms,
    /// which are applied when searching and not when indexing. See
    /// [ADR 0005](../../../docs/adr/0005-synonyms.md): expanding at index
    /// time would make the list unchangeable without a reindex, and would
    /// skew IDF so that the rarest member of a group scored like the
    /// commonest.
    #[serde(default)]
    pub analyzers: Vec<AnalyzerDef>,
    /// Names the field a streaming index is sliced by, turning off the
    /// inverted index for everything else.
    ///
    /// An inverted index is built on write and paid for on write. That is the
    /// right trade when many queries read the same corpus, and the wrong one
    /// when every query reads one person's documents -- a mailbox, a private
    /// archive, a per-tenant log -- because the index is being built for
    /// queries that never come.
    ///
    /// With this set, only this field and the id field are inverted. Every
    /// other field is stored and, where asked for, fast, but has no postings.
    /// A query must carry a filter on this field; the engine looks that slice
    /// up through the one posting list it kept, then evaluates the rest of
    /// the query against each document in it.
    ///
    /// # What this costs
    ///
    /// **Relevance.** There are no postings for the text, so there is no
    /// document frequency, so there is no BM25. A matching document scores
    /// 1.0. Sorting by a fast field, ranking by an expression and
    /// aggregating all work exactly as they do on a normal index -- it is
    /// relevance, and only relevance, that goes.
    ///
    /// **Read time.** The cost moves from write to read, which is the point,
    /// and is also how to get it badly wrong: a slice of a hundred documents
    /// is nothing and a slice of a million is a scan.
    ///
    /// **The curves do not cross.** Measured on this engine, streaming buys
    /// about 10% on writes and costs 20x to 200x on reads, at every size
    /// tried -- because inverting the text is not where the write budget
    /// goes; the document store, the write-ahead log and the commit are.
    /// `docs/streaming.md` has the table. Do not reach for this without
    /// running that measurement against your own corpus first.
    #[serde(default)]
    pub streaming: Option<String>,
    /// Commit cadence in milliseconds. Readers see writes after the next commit.
    #[serde(default = "default_commit_ms")]
    pub commit_interval_ms: u64,
    /// How many shards this index is split into. One, the default, is the
    /// unsharded engine exactly as it was: one Tantivy index, one set of write
    /// streams, one directory, byte for byte.
    ///
    /// Above one, the index becomes N independent Tantivy indices under one
    /// name, and a document's shard is decided by hashing its routing key. This
    /// is part of the on-disk layout, not a tuning knob: changing it means
    /// reindexing, because it decides where every document lives. Opening an
    /// index under a different shard count is refused rather than guessed at.
    #[serde(default = "default_shards")]
    pub shards: usize,
    /// The field whose value decides a document's shard. `None` -- the default
    /// -- routes on the document id, which is what makes a get-by-id able to go
    /// straight to one shard without being told where to look.
    ///
    /// Naming a field instead groups documents that share its value onto one
    /// shard, which is the whole point: a query that carries the same value
    /// reaches one shard rather than all of them. The cost is that the id alone
    /// no longer says where a document is, so a get-by-id without a routing
    /// value has to ask every shard -- the same trade OpenSearch's `_routing`
    /// makes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub routing_field: Option<String>,
    /// Which node holds each shard: one node id per shard, in shard order.
    ///
    /// `None` -- the default -- means every shard is held by whichever node
    /// opens the index, which is the single-machine engine exactly as it was.
    ///
    /// Naming nodes spreads the index across machines. It lives in the schema
    /// rather than in each node's configuration on purpose: every node reads
    /// the same placement, so they agree on where a document belongs without
    /// having to be told separately and without a protocol for disagreeing.
    /// A node opens the shards whose id matches its own `--node-id` and
    /// forwards anything else to the node named here.
    ///
    /// Like `shards`, this decides where documents live, so changing it means
    /// moving data rather than editing a field.
    ///
    /// Either one node per shard, or a list of copies per shard with the
    /// preferred primary first. See [`ShardNodes`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub shard_nodes: Option<ShardNodes>,
    /// How many times the placement has changed since the index was made.
    ///
    /// Two nodes that disagree about who leads a shard have to agree on which
    /// of them is out of date. One that was down while another took over comes
    /// back with the placement it went down with, and nothing in the placement
    /// itself says that it is the older one.
    #[serde(default, skip_serializing_if = "is_unchanged")]
    pub placement_version: u64,
}

fn is_unchanged(version: &u64) -> bool {
    *version == 0
}

/// FNV-1a, 64-bit. Small, stable, and specified by something other than the
/// standard library's discretion.
fn fnv1a(bytes: &[u8]) -> u64 {
    bytes.iter().fold(0xcbf2_9ce4_8422_2325, |hash, b| {
        (hash ^ u64::from(*b)).wrapping_mul(0x1000_0000_01b3)
    })
}

impl IndexSchema {
    /// Whether this placement replaces `other`, which some other node has.
    ///
    /// Two nodes that changed the same placement without hearing from each
    /// other arrive at one version. Either will do, as long as every node
    /// picks the same one.
    pub fn placement_supersedes(&self, other: &IndexSchema) -> bool {
        if self.placement_version == 0 {
            return false;
        }
        let rank = |s: &IndexSchema| {
            (
                s.placement_version,
                serde_json::to_string(&s.shard_nodes).unwrap_or_default(),
            )
        };
        rank(self) > rank(other)
    }
}

/// Where each shard lives.
///
/// Two shapes, because replication arrived after placement did and an index
/// written before it must keep working unchanged. `["a", "b"]` is one node
/// per shard with no second copy; `[["a", "b"], ["b", "a"]]` puts two copies
/// of each shard on two nodes.
///
/// The order within a shard's list is not decoration. The first node is the
/// shard's primary: the one that applies a write and hands it to the others.
/// Every node reads the same schema, so they agree on which that is without
/// a protocol for deciding it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum ShardNodes {
    /// One node per shard. No replication: lose the node, lose the shard.
    Single(Vec<String>),
    /// Every copy of each shard, the primary first.
    Replicated(Vec<Vec<String>>),
}

impl ShardNodes {
    /// How many shards this placement describes.
    #[must_use]
    pub fn len(&self) -> usize {
        match self {
            ShardNodes::Single(v) => v.len(),
            ShardNodes::Replicated(v) => v.len(),
        }
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Every node holding a copy of this shard, the primary first. Empty if
    /// the shard is out of range.
    #[must_use]
    pub fn copies(&self, shard: usize) -> &[String] {
        match self {
            ShardNodes::Single(v) => v.get(shard).map(std::slice::from_ref).unwrap_or(&[]),
            ShardNodes::Replicated(v) => v.get(shard).map(Vec::as_slice).unwrap_or(&[]),
        }
    }

    /// The node that applies writes for this shard.
    #[must_use]
    pub fn primary(&self, shard: usize) -> Option<&str> {
        self.copies(shard).first().map(String::as_str)
    }

    /// The most copies any one shard has. 1 means no replication.
    #[must_use]
    pub fn copies_per_shard(&self) -> usize {
        (0..self.len())
            .map(|i| self.copies(i).len())
            .max()
            .unwrap_or(0)
    }

    /// Every (shard, copies) pair, in shard order.
    pub fn shards(&self) -> impl Iterator<Item = (usize, &[String])> {
        (0..self.len()).map(move |i| (i, self.copies(i)))
    }
}

fn default_id_field() -> String {
    "id".to_string()
}
fn default_commit_ms() -> u64 {
    1000
}
fn default_shards() -> usize {
    1
}

impl IndexSchema {
    /// Turn off the inverted index for every field a streaming index does not
    /// need it for.
    ///
    /// Done here rather than at the Tantivy layer so that what the engine
    /// builds is exactly what `GET /index` hands back: a schema that claims a
    /// field is indexed when no postings exist for it would make every
    /// explanation of a later surprise wrong.
    pub fn apply_streaming(&mut self) {
        let Some(key) = self.streaming.clone() else {
            return;
        };
        let id = self.id_field.clone();
        for field in &mut self.fields {
            if field.name != key && field.name != id {
                field.indexed = false;
            }
        }
    }

    /// The streaming key, if this index has one.
    pub fn streaming_key(&self) -> Option<&str> {
        self.streaming.as_deref()
    }

    /// Whether this index is split at all. One shard is not a degenerate
    /// sharded index; it is the unsharded path, and nothing routes or merges.
    #[must_use]
    pub fn is_sharded(&self) -> bool {
        self.shards > 1
    }

    /// Which field a document's shard is read from: the routing field if one
    /// was named, otherwise the id field.
    #[must_use]
    pub fn routing_key_field(&self) -> &str {
        self.routing_field.as_deref().unwrap_or(&self.id_field)
    }

    /// The shard a routing key belongs to.
    ///
    /// Deliberately a stable hash written out here rather than `DefaultHasher`:
    /// this decides where a document lives on disk, so it has to give the same
    /// answer in every process and every release. `DefaultHasher`'s output is
    /// explicitly not guaranteed across versions, and a change to it would
    /// silently send a document's updates to a different shard from the one
    /// holding it.
    #[must_use]
    pub fn shard_of(&self, routing_key: &str) -> usize {
        if self.shards <= 1 {
            return 0;
        }
        (fnv1a(routing_key.as_bytes()) % self.shards as u64) as usize
    }

    /// The fields, in a few characters. Two nodes with the same schema, order
    /// included, have the same.
    #[must_use]
    pub fn fields_digest(&self) -> String {
        let text = serde_json::to_vec(&self.fields).unwrap_or_default();
        format!("{:016x}", fnv1a(&text))
    }

    /// Whether every one of these fields is here as it is there. A document
    /// that fits an index with those fields fits this one.
    #[must_use]
    pub fn has_fields(&self, theirs: &[FieldDef]) -> bool {
        theirs.iter().all(|f| self.fields.contains(f))
    }

    /// Whether this index is spread across machines at all.
    #[must_use]
    pub fn is_distributed(&self) -> bool {
        self.shard_nodes.is_some()
    }

    /// The node that applies writes for a shard, or `None` when the index
    /// names no nodes and every shard belongs to whoever opens it.
    #[must_use]
    pub fn node_of(&self, shard: usize) -> Option<&str> {
        self.shard_nodes.as_ref()?.primary(shard)
    }

    /// Every node holding a copy of a shard, the primary first.
    #[must_use]
    pub fn copies_of(&self, shard: usize) -> &[String] {
        match &self.shard_nodes {
            Some(nodes) => nodes.copies(shard),
            None => &[],
        }
    }

    /// Whether any shard of this index has more than one copy.
    #[must_use]
    pub fn is_replicated(&self) -> bool {
        self.shard_nodes
            .as_ref()
            .is_some_and(|n| n.copies_per_shard() > 1)
    }

    /// Every distinct node this index is spread over, in first-use order.
    #[must_use]
    pub fn nodes(&self) -> Vec<&str> {
        let mut seen: Vec<&str> = Vec::new();
        let Some(nodes) = &self.shard_nodes else {
            return seen;
        };
        for (_, copies) in nodes.shards() {
            for node in copies {
                if !seen.contains(&node.as_str()) {
                    seen.push(node);
                }
            }
        }
        seen
    }

    pub fn field(&self, name: &str) -> Option<&FieldDef> {
        self.fields.iter().find(|f| f.name == name)
    }
    pub fn counter(&self, name: &str) -> Option<&CounterDef> {
        self.counters.iter().find(|c| c.name == name)
    }
}

#[cfg(test)]
mod routing_tests {
    use super::*;

    fn schema(shards: usize, routing_field: Option<&str>) -> IndexSchema {
        IndexSchema {
            streaming: None,
            analyzers: Vec::new(),
            name: "t".into(),
            id_field: "id".into(),
            fields: Vec::new(),
            counters: Vec::new(),
            commit_interval_ms: 1000,
            shards,
            routing_field: routing_field.map(ToString::to_string),
            shard_nodes: None,
            placement_version: 0,
        }
    }

    #[test]
    fn one_shard_is_not_a_sharded_index() {
        let s = schema(1, None);
        assert!(!s.is_sharded());
        // Everything lands on shard 0, whatever the key, with no hashing.
        for k in ["a", "b", "zzzzz", ""] {
            assert_eq!(s.shard_of(k), 0);
        }
    }

    #[test]
    fn a_shard_is_always_in_range() {
        for shards in [2usize, 3, 4, 7, 16, 64] {
            let s = schema(shards, None);
            assert!(s.is_sharded());
            for i in 0..2_000 {
                let got = s.shard_of(&format!("doc-{i}"));
                assert!(got < shards, "{got} out of range for {shards} shards");
            }
        }
    }

    /// The hash decides which shard holds a document, so it is part of the
    /// on-disk format. If it ever changes, every existing index silently starts
    /// looking for its documents in the wrong place: updates would land beside
    /// the originals rather than replacing them, and a get-by-id would miss.
    ///
    /// These values are therefore frozen. A failure here is not a test to
    /// update -- it means the change under test would corrupt every sharded
    /// index in existence, and needs a migration rather than a new golden file.
    #[test]
    fn the_hash_never_changes() {
        let s = schema(16, None);
        for (key, expected) in [
            ("doc-0", 8usize),
            ("doc-1", 11),
            ("doc-2", 14),
            ("user-42", 11),
            ("", 5),
            ("a", 12),
        ] {
            assert_eq!(
                s.shard_of(key),
                expected,
                "shard_of({key:?}) moved: every sharded index on disk expects {expected}"
            );
        }
    }

    #[test]
    fn keys_spread_across_shards() {
        let shards = 8;
        let s = schema(shards, None);
        let mut counts = vec![0usize; shards];
        for i in 0..8_000 {
            counts[s.shard_of(&format!("doc-{i}"))] += 1;
        }
        // Not a statistical test, just a check that the hash is not degenerate:
        // a constant or low-order-bits hash would pile everything up.
        let (min, max) = (
            *counts.iter().min().expect("shards"),
            *counts.iter().max().expect("shards"),
        );
        assert!(
            min > 800 && max < 1_200,
            "8000 keys over {shards} shards spread {min}..{max}, which is not a spread"
        );
    }

    #[test]
    fn routing_falls_back_to_the_id_field() {
        assert_eq!(schema(4, None).routing_key_field(), "id");
        assert_eq!(schema(4, Some("tenant")).routing_key_field(), "tenant");
    }

    /// Two documents sharing a routing value must land together -- that is the
    /// entire purpose of naming a routing field.
    #[test]
    fn one_routing_value_means_one_shard() {
        let s = schema(16, Some("tenant"));
        let first = s.shard_of("acme");
        for _ in 0..100 {
            assert_eq!(s.shard_of("acme"), first);
        }
    }
}
