//! Fast-field access, on top of `wagon-index`'s slot table.
//!
//! `wagon-index` owns the columnar layer: [`FieldMap`] resolves a Wagon field name to
//! a **fast slot** once per request, and [`SegmentFastFields`] opens every declared
//! fast field **once per segment**. Collectors here do exactly that — resolve slots
//! when the request is compiled, open the segment's columns in `for_segment`, read
//! per document — because opening a column means a dictionary load and a few file
//! slices, which must not happen inside the collection loop.
//!
//! What this module adds on top is the handful of reads `SegmentFastFields` does not
//! have because scoring does not need them: iteration over **every** value of a
//! multi-valued field, and a typed [`AggKey`] that an aggregation can group on and a
//! sort can order by.
//!
//! # Dates
//!
//! A date fast field reads back in **milliseconds**. Indexed date *terms* are
//! truncated to seconds by Tantivy, so a `range` query on a date is second-granular
//! while sorting and aggregating on the same field are millisecond-granular. Nothing
//! here rounds: a sort on a date orders by the millisecond the document carries.

use serde::{Deserialize, Serialize};
use std::borrow::Cow;
use std::cmp::Ordering;
use wagon_core::{IndexSchema, Result, Value, WagonError};

pub use wagon_index::{FastColumn, FieldMap, SegmentFastFields};

/// Resolve a Wagon field name to its fast slot, with the error the user needs.
///
/// A schema cannot know what a future query will sort on or aggregate over, so this
/// half of the "must be `fast`" rule is the query layer's to enforce.
/// `wagon_schema::require_fast` produces the message that tells the caller to add
/// `"fast": true` rather than leaving them with empty buckets.
pub fn fast_slot(fields: &FieldMap, schema: &IndexSchema, name: &str) -> Result<usize> {
    // `_id` names the schema's id field here too, so a sort or an aggregation
    // written the way a client writes one resolves to the same column a query
    // on `_id` searches.
    let name = if name == "_id" {
        schema.id_field.as_str()
    } else {
        name
    };
    wagon_schema::require_fast(schema, name)?;
    fields.fast_slot(name).ok_or_else(|| {
        WagonError::Internal(format!(
            "field `{name}` is declared fast but has no fast slot in the index field map"
        ))
    })
}

/// Every value of `doc` for one slot, including each value of a multi-valued field.
pub fn for_each_key(ff: &SegmentFastFields, slot: usize, doc: u32, f: &mut impl FnMut(AggKey)) {
    match ff.column(slot) {
        None | Some(FastColumn::Missing) => {}
        Some(FastColumn::Str(c)) => {
            let mut buf = String::new();
            for ord in c.term_ords(doc) {
                buf.clear();
                if c.ord_to_str(ord, &mut buf).unwrap_or(false) {
                    f(AggKey::Str(buf.clone()));
                }
            }
        }
        Some(FastColumn::I64(c)) => c.values_for_doc(doc).for_each(|v| f(AggKey::I64(v))),
        Some(FastColumn::U64(c)) => c.values_for_doc(doc).for_each(|v| f(AggKey::U64(v))),
        Some(FastColumn::F64(c)) => c.values_for_doc(doc).for_each(|v| f(AggKey::F64(v))),
        Some(FastColumn::Bool(c)) => c.values_for_doc(doc).for_each(|v| f(AggKey::Bool(v))),
        Some(FastColumn::Date(c)) => c
            .values_for_doc(doc)
            .for_each(|v| f(AggKey::I64(v.into_timestamp_millis()))),
    }
}

/// A key as it travels inside one segment.
///
/// Text columns group by term ordinal: an integer compare and a hash of eight bytes,
/// instead of a dictionary lookup, a block decompression and a `String` allocation for
/// every value of every matching document. The catch is that an ordinal only means
/// anything in the segment whose dictionary it indexes, so everything that groups this
/// way has to call [`SegKey::resolve`] before its groups meet another segment's.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum SegKey {
    /// Term ordinal, local to this segment.
    Ord(u64),
    /// A numeric or boolean value, already segment-independent.
    Value(AggKey),
    Missing,
}

impl SegKey {
    /// Turn a segment-local key into one that can be compared and merged globally.
    pub fn resolve(self, ff: &SegmentFastFields, slot: usize) -> Option<AggKey> {
        match self {
            SegKey::Ord(ord) => ord_to_key(ff, slot, ord),
            SegKey::Value(k) => Some(k),
            SegKey::Missing => None,
        }
    }
}

/// Every value of `doc` for one slot, as segment-local keys.
///
/// The same values [`for_each_key`] yields, but without resolving text: see [`SegKey`].
/// Every term ordinal of `doc` for one slot, for a text column.
///
/// The counting path for a terms aggregation over a text field, which is the
/// common case. Going through [`for_each_seg_key`] instead costs a `SegKey` to
/// build, a second closure to call through and a match to take back apart, per
/// value per document -- all to carry a number this function hands over as it
/// is. A slot that is not a text column yields nothing, and the caller keeps
/// its own fallback for that.
#[inline]
pub fn for_each_ord(ff: &SegmentFastFields, slot: usize, doc: u32, f: &mut impl FnMut(u64)) {
    if let Some(FastColumn::Str(c)) = ff.column(slot) {
        c.term_ords(doc).for_each(f);
    }
}

pub fn for_each_seg_key(ff: &SegmentFastFields, slot: usize, doc: u32, f: &mut impl FnMut(SegKey)) {
    match ff.column(slot) {
        Some(FastColumn::Str(c)) => c.term_ords(doc).for_each(|ord| f(SegKey::Ord(ord))),
        _ => for_each_key(ff, slot, doc, &mut |k| f(SegKey::Value(k))),
    }
}

/// The first value of `doc` for one slot: what a sort key and a collapse group use.
pub fn first_key(ff: &SegmentFastFields, slot: usize, doc: u32) -> Option<AggKey> {
    match ff.column(slot)? {
        FastColumn::Missing => None,
        FastColumn::Str(_) => {
            let mut buf = String::new();
            ff.str_into(slot, doc, &mut buf).then_some(AggKey::Str(buf))
        }
        FastColumn::I64(c) => c.first(doc).map(AggKey::I64),
        FastColumn::U64(c) => c.first(doc).map(AggKey::U64),
        FastColumn::F64(c) => c.first(doc).map(AggKey::F64),
        FastColumn::Bool(c) => c.first(doc).map(AggKey::Bool),
        FastColumn::Date(c) => c.first(doc).map(|v| AggKey::I64(v.into_timestamp_millis())),
    }
}

/// Every numeric value of `doc` for one slot. A text column yields nothing, which
/// is what `stats` and `range` over a keyword field should do.
#[inline]
pub fn for_each_num(ff: &SegmentFastFields, slot: usize, doc: u32, f: impl FnMut(f64)) {
    ff.for_each_f64(slot, doc, f);
}

/// How many values `doc` holds for one slot. Counts without materialising.
pub fn count_values(ff: &SegmentFastFields, slot: usize, doc: u32) -> u64 {
    ff.value_count(slot, doc)
}

/// Turn a per-segment term ordinal back into the value it names.
///
/// Term ordinals are only meaningful inside the segment that produced them, so
/// anything that groups by ordinal has to come back through here before its groups
/// can be merged with another segment's.
pub fn ord_to_key(ff: &SegmentFastFields, slot: usize, ord: u64) -> Option<AggKey> {
    let FastColumn::Str(column) = ff.column(slot)? else {
        return None;
    };
    let mut buf = String::new();
    column.ord_to_str(ord, &mut buf).ok()?.then_some(())?;
    Some(AggKey::Str(buf))
}

/// Whether a slot holds a text column, whose term ordinals are usable as a cheap
/// per-segment group key.
pub fn is_str_column(ff: &SegmentFastFields, slot: usize) -> bool {
    matches!(ff.column(slot), Some(FastColumn::Str(_)))
}

/// Every value of `doc` as a Wagon [`Value`], for expression evaluation: the scalar
/// for a single-valued field, a `Value::Arr` for a multi-valued one, `Value::Null`
/// when the document carries none. Allocates; keep it off the scoring path where
/// `SegmentFastFields::f64` will do.
pub fn value_of(ff: &SegmentFastFields, slot: usize, doc: u32) -> Value {
    let mut vals: Vec<Value> = Vec::new();
    for_each_key(ff, slot, doc, &mut |k| vals.push(k.into_value()));
    match vals.len() {
        0 => Value::Null,
        1 => vals.pop().unwrap(),
        _ => Value::Arr(vals),
    }
}

/// A float as its bits. JSON has no infinity and no NaN, and the accumulators
/// that cross between nodes hold both: an empty `min` is infinity.
pub(crate) mod f64_bits {
    use serde::{Deserialize, Deserializer, Serializer};

    pub fn serialize<S: Serializer>(v: &f64, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_u64(v.to_bits())
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<f64, D::Error> {
        u64::deserialize(d).map(f64::from_bits)
    }
}

/// A bucket or group key: one value of a fast field, typed.
///
/// `Ord` is a total order used for deterministic tie-breaking. Numeric variants
/// compare numerically with each other (so `I64(2)` sorts before `U64(3)`), strings
/// compare lexicographically, and the variants themselves are ranked when the types
/// differ — a field whose column type differs between segments still produces one
/// stable order.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum AggKey {
    Bool(bool),
    I64(i64),
    U64(u64),
    F64(#[serde(with = "f64_bits")] f64),
    Str(String),
}

impl AggKey {
    fn rank(&self) -> u8 {
        match self {
            AggKey::Bool(_) => 0,
            AggKey::I64(_) | AggKey::U64(_) | AggKey::F64(_) => 1,
            AggKey::Str(_) => 2,
        }
    }

    pub fn as_f64(&self) -> Option<f64> {
        match self {
            AggKey::Bool(b) => Some(if *b { 1.0 } else { 0.0 }),
            AggKey::I64(v) => Some(*v as f64),
            AggKey::U64(v) => Some(*v as f64),
            AggKey::F64(v) => Some(*v),
            AggKey::Str(_) => None,
        }
    }

    pub fn as_str(&self) -> Option<&str> {
        match self {
            AggKey::Str(s) => Some(s.as_str()),
            _ => None,
        }
    }

    pub fn into_value(self) -> Value {
        match self {
            AggKey::Bool(b) => Value::Bool(b),
            AggKey::I64(v) => Value::I64(v),
            AggKey::U64(v) => Value::U64(v),
            AggKey::F64(v) => Value::F64(v),
            AggKey::Str(s) => Value::Str(s),
        }
    }

    pub fn to_value(&self) -> Value {
        self.clone().into_value()
    }

    /// The JSON form a bucket key takes in `SearchResponse::aggs`.
    pub fn to_json(&self) -> serde_json::Value {
        self.to_value().into()
    }

    /// Build a key from a request-supplied value, so a `term` filter can be compared
    /// against what the column holds.
    pub fn from_value(v: &Value) -> Option<AggKey> {
        match v {
            Value::Bool(b) => Some(AggKey::Bool(*b)),
            Value::I64(i) => Some(AggKey::I64(*i)),
            Value::U64(u) => Some(AggKey::U64(*u)),
            Value::F64(f) => Some(AggKey::F64(*f)),
            Value::Date(d) => Some(AggKey::I64(*d)),
            Value::Str(s) => Some(AggKey::Str(s.clone())),
            Value::Null | Value::Arr(_) | Value::Obj(_) => None,
        }
    }

    /// Canonical bytes for hashing and equality. `-0.0` and `0.0` are one key, every
    /// NaN is one key, and an integer that is exactly representable as a float keys
    /// the same whether it arrived as `I64`, `U64` or `F64` — so a terms aggregation
    /// over a field whose column type differs between segments still merges.
    fn hash_form(&self) -> Cow<'_, [u8]> {
        match self {
            AggKey::Str(s) => Cow::Owned([&[2u8][..], s.as_bytes()].concat()),
            AggKey::Bool(b) => Cow::Owned(vec![0u8, *b as u8]),
            other => {
                let f = other.as_f64().unwrap_or(f64::NAN);
                let bits = if f.is_nan() {
                    f64::NAN.to_bits()
                } else if f == 0.0 {
                    0.0f64.to_bits()
                } else {
                    f.to_bits()
                };
                Cow::Owned([&[1u8][..], &bits.to_be_bytes()[..]].concat())
            }
        }
    }
}

impl PartialEq for AggKey {
    fn eq(&self, other: &Self) -> bool {
        self.hash_form() == other.hash_form()
    }
}
impl Eq for AggKey {}

impl std::hash::Hash for AggKey {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        self.hash_form().hash(state);
    }
}

impl Ord for AggKey {
    fn cmp(&self, other: &Self) -> Ordering {
        match self.rank().cmp(&other.rank()) {
            Ordering::Equal => {}
            other => return other,
        }
        match (self, other) {
            (AggKey::Str(a), AggKey::Str(b)) => a.cmp(b),
            (AggKey::Bool(a), AggKey::Bool(b)) => a.cmp(b),
            _ => {
                let a = self.as_f64().unwrap_or(f64::NAN);
                let b = other.as_f64().unwrap_or(f64::NAN);
                a.total_cmp(&b)
            }
        }
    }
}

impl PartialOrd for AggKey {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

/// Every numeric value in a whole range of documents, without a rank per document.
///
/// The numeric counterpart of [`for_each_ord_in_range`], with the same rule: the
/// caller must have established that every document in the range counts, because a
/// row does not say which document it belongs to. Returns `false`, having read
/// nothing, if the slot holds a column this cannot walk.
pub fn for_each_num_in_range(
    ff: &SegmentFastFields,
    slot: usize,
    docs: std::ops::Range<u32>,
    f: &mut impl FnMut(f64),
) -> bool {
    use tantivy::columnar::ColumnValues;
    macro_rules! walk {
        ($c:expr, $conv:expr) => {{
            let col = $c;
            for row in col.index.docid_range_to_rowids(docs.clone()) {
                #[allow(clippy::redundant_closure_call)]
                f($conv(col.values.get_val(row)));
            }
            true
        }};
    }
    match ff.column(slot) {
        Some(FastColumn::I64(c)) => walk!(c, |v: i64| v as f64),
        Some(FastColumn::U64(c)) => walk!(c, |v: u64| v as f64),
        Some(FastColumn::F64(c)) => walk!(c, |v: f64| v),
        Some(FastColumn::Bool(c)) => walk!(c, |b: bool| if b { 1.0 } else { 0.0 }),
        Some(FastColumn::Date(c)) => {
            walk!(c, |d: tantivy::DateTime| d.into_timestamp_millis() as f64)
        }
        _ => false,
    }
}

/// How many values a whole range of documents holds, without a rank per document.
///
/// The number of values is the length of the row range, which two ranks give
/// directly — there is nothing to walk at all. `None` if the slot holds no column.
/// Same rule as [`for_each_ord_in_range`]: every document in the range must count.
pub fn count_values_in_range(
    ff: &SegmentFastFields,
    slot: usize,
    docs: std::ops::Range<u32>,
) -> Option<u64> {
    let rows = match ff.column(slot)? {
        FastColumn::Str(c) => c.ords().index.docid_range_to_rowids(docs),
        FastColumn::I64(c) => c.index.docid_range_to_rowids(docs),
        FastColumn::U64(c) => c.index.docid_range_to_rowids(docs),
        FastColumn::F64(c) => c.index.docid_range_to_rowids(docs),
        FastColumn::Bool(c) => c.index.docid_range_to_rowids(docs),
        FastColumn::Date(c) => c.index.docid_range_to_rowids(docs),
        FastColumn::Missing => return None,
    };
    Some((rows.end - rows.start) as u64)
}

/// Whether `slot` holds a column [`for_each_num_in_range`] can walk.
pub fn has_num_column(ff: &SegmentFastFields, slot: usize) -> bool {
    matches!(
        ff.column(slot),
        Some(
            FastColumn::I64(_)
                | FastColumn::U64(_)
                | FastColumn::F64(_)
                | FastColumn::Bool(_)
                | FastColumn::Date(_)
        )
    )
}

/// Whether a document can hold several values in `slot`, which a caller
/// walking a row range cannot see: a row does not say whose it is.
pub fn is_multi_valued(ff: &SegmentFastFields, slot: usize) -> bool {
    let cardinality = match ff.column(slot) {
        None | Some(FastColumn::Missing) => return false,
        Some(FastColumn::Str(c)) => c.ords().index.get_cardinality(),
        Some(FastColumn::I64(c)) => c.index.get_cardinality(),
        Some(FastColumn::U64(c)) => c.index.get_cardinality(),
        Some(FastColumn::F64(c)) => c.index.get_cardinality(),
        Some(FastColumn::Bool(c)) => c.index.get_cardinality(),
        Some(FastColumn::Date(c)) => c.index.get_cardinality(),
    };
    cardinality.is_multivalue()
}

/// Whether `slot` holds any column at all, which is what
/// [`count_values_in_range`] needs.
pub fn has_any_column(ff: &SegmentFastFields, slot: usize) -> bool {
    !matches!(ff.column(slot), None | Some(FastColumn::Missing))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    #[test]
    fn agg_keys_merge_across_column_types() {
        let mut set = HashSet::new();
        set.insert(AggKey::I64(3));
        set.insert(AggKey::U64(3));
        set.insert(AggKey::F64(3.0));
        assert_eq!(set.len(), 1, "one numeric 3, whatever column it came from");

        set.insert(AggKey::Str("3".into()));
        assert_eq!(set.len(), 2, "the string 3 is a different key");

        assert_eq!(AggKey::F64(0.0), AggKey::F64(-0.0));
        assert_eq!(AggKey::F64(f64::NAN), AggKey::F64(f64::NAN));
    }

    #[test]
    fn agg_key_order_is_total_and_numeric() {
        let mut keys = vec![
            AggKey::Str("b".into()),
            AggKey::I64(-5),
            AggKey::Str("a".into()),
            AggKey::U64(7),
            AggKey::F64(0.5),
            AggKey::Bool(true),
        ];
        keys.sort();
        assert_eq!(
            keys,
            vec![
                AggKey::Bool(true),
                AggKey::I64(-5),
                AggKey::F64(0.5),
                AggKey::U64(7),
                AggKey::Str("a".into()),
                AggKey::Str("b".into()),
            ]
        );
    }

    #[test]
    fn a_field_that_is_not_fast_names_itself_in_the_error() {
        use wagon_core::schema::{FieldDef, FieldType};
        let schema = IndexSchema {
            streaming: None,
            analyzers: Vec::new(),
            name: "i".into(),
            id_field: "id".into(),
            fields: vec![
                FieldDef {
                    name: "id".into(),
                    ftype: FieldType::Keyword { lowercase: false },
                    stored: true,
                    indexed: true,
                    fast: true,
                    multi: false,
                },
                FieldDef {
                    name: "slow".into(),
                    ftype: FieldType::I64,
                    stored: true,
                    indexed: true,
                    fast: false,
                    multi: false,
                },
            ],
            counters: vec![],
            commit_interval_ms: 1000,
            shards: 1,
            routing_field: None,
            shard_nodes: None,
            placement_version: 0,
        };
        let fm = FieldMap::build(&schema).unwrap();
        let err = fast_slot(&fm, &schema, "slow").unwrap_err();
        assert!(err.to_string().contains("slow"), "{err}");
        assert!(err.to_string().contains("fast"), "{err}");

        let err = fast_slot(&fm, &schema, "nope").unwrap_err();
        assert!(err.to_string().contains("nope"), "{err}");

        assert!(fast_slot(&fm, &schema, "id").is_ok());
    }
}

#[cfg(test)]
mod underscore_id_tests {
    use super::fast_slot;
    use wagon_core::schema::{FieldDef, FieldType, IndexSchema};

    fn schema() -> IndexSchema {
        IndexSchema {
            streaming: None,
            analyzers: Vec::new(),
            name: "t".into(),
            id_field: "doc_key".into(),
            fields: vec![FieldDef {
                name: "doc_key".into(),
                ftype: FieldType::Keyword { lowercase: false },
                stored: true,
                indexed: true,
                fast: true,
                multi: false,
            }],
            counters: Vec::new(),
            commit_interval_ms: 1000,
            shards: 1,
            routing_field: None,
            shard_nodes: Default::default(),
            placement_version: 0,
        }
    }

    /// Sorting on `_id` has to find the same column as sorting on whatever
    /// the schema calls its id field -- here a name a client could not guess.
    #[test]
    fn sorting_on_underscore_id_finds_the_schemas_id_field() {
        let s = schema();
        let fields = wagon_index::FieldMap::build(&s).expect("field map");
        assert_eq!(
            fast_slot(&fields, &s, "_id").expect("_id resolves"),
            fast_slot(&fields, &s, "doc_key").expect("doc_key resolves"),
        );
    }
}
