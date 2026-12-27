//! Sort keys: compilation, per-segment evaluation and the total order.
//!
//! # The order
//!
//! A request's `sort` is a list of [`SortKey`]s compared in turn, and this crate
//! appends one more key that the request cannot express: the **document id,
//! ascending**. Without it two documents with equal sort values would be ordered by
//! whichever segment happened to be visited first, which changes when segments merge
//! — pages would shuffle under a stable corpus and a cursor could repeat or skip a
//! document. With it, the order is a function of the documents alone.
//!
//! # `_score` and `desc`
//!
//! An empty `sort` means `_score` descending: the relevance order every caller
//! expects. An **explicit** key is honoured literally, because [`SortKey::desc`] has
//! no third state this crate could read as "unset" — so relevance order written out
//! in full is `{"field": "_score", "desc": true}`.
//!
//! # Missing values
//!
//! By default a document with no value for the key sorts as though the value were
//! the smallest possible: first ascending, last descending. `missing_last` overrides
//! that and puts it at the end whichever direction the key runs.

use crate::eval::{DocScorer, EvalEnv, SegmentEval};
use crate::fields::{self, AggKey};
use std::cmp::Ordering;
use std::sync::Arc;
use wagon_core::search::SortKey;
use wagon_core::store::EvalContext;
use wagon_core::{IndexSchema, Result, Value, WagonError};
use wagon_index::fastfields::FastColumn;

/// `_score` as a sort key.
pub const SCORE_KEY: &str = "_score";
/// An expression as a sort key; the [`SortKey::expr`] field carries its source.
pub const EXPR_KEY: &str = "_expr";

/// One document's value for one sort key.
#[derive(Debug, Clone, PartialEq)]
pub enum SortValue {
    /// The document has no value for this key.
    Missing,
    Bool(bool),
    Num(f64),
    Str(String),
    /// A **segment-local** term ordinal standing in for a string.
    ///
    /// Resolving a term ordinal to its text costs an sstable dictionary lookup and,
    /// when the block is compressed, a ZSTD decompression — per document. A query
    /// that matches fifty thousand documents and sorts on a keyword field used to
    /// pay that fifty thousand times to find the ten it would return.
    ///
    /// A segment's dictionary is sorted, so within one segment ordinal order *is*
    /// lexicographic order and the comparison can be done on `u64` alone. The text
    /// is then materialised only for the documents that survive into the top-k, in
    /// [`SegmentSort::resolve`](crate::sort::SegmentSort::resolve_strings).
    ///
    /// Ordinals from different segments are not comparable, so this variant must
    /// never leave the segment that produced it: every collector resolves it at
    /// harvest, before any merge, and [`SortValue::to_value`] refuses to render it.
    StrOrd(u64),
}

impl SortValue {
    /// A number, with NaN folded into [`SortValue::Missing`]: NaN has no place in a
    /// total order, and an expression that divides by zero should sort like a
    /// document with no value rather than wherever the comparator happens to drop it.
    pub fn num(v: f64) -> SortValue {
        if v.is_nan() {
            SortValue::Missing
        } else {
            SortValue::Num(v)
        }
    }

    pub fn is_missing(&self) -> bool {
        matches!(self, SortValue::Missing)
    }

    fn rank(&self) -> u8 {
        match self {
            SortValue::Missing => 0,
            SortValue::Bool(_) => 1,
            SortValue::Num(_) => 2,
            SortValue::Str(_) | SortValue::StrOrd(_) => 3,
        }
    }

    /// Ascending order between two present values.
    fn natural_cmp(&self, other: &SortValue) -> Ordering {
        match (self, other) {
            (SortValue::Num(a), SortValue::Num(b)) => a.total_cmp(b),
            (SortValue::Str(a), SortValue::Str(b)) => a.cmp(b),
            // Same segment, so the dictionary is the same and ordinal order is
            // lexicographic order.
            (SortValue::StrOrd(a), SortValue::StrOrd(b)) => a.cmp(b),
            // An ordinal against a text value means an unresolved key escaped its
            // segment. Comparing them would silently mis-order a page, so say so in
            // a debug build and fall back to the type order in a release one.
            (SortValue::StrOrd(_), SortValue::Str(_))
            | (SortValue::Str(_), SortValue::StrOrd(_)) => {
                debug_assert!(
                    false,
                    "a segment-local term ordinal reached a comparison against text: \
                     it should have been resolved at harvest"
                );
                Ordering::Equal
            }
            (SortValue::Bool(a), SortValue::Bool(b)) => a.cmp(b),
            _ => self.rank().cmp(&other.rank()),
        }
    }

    pub fn to_value(&self) -> Value {
        match self {
            SortValue::Missing => Value::Null,
            SortValue::Bool(b) => Value::Bool(*b),
            SortValue::Num(n) => Value::F64(*n),
            SortValue::Str(s) => Value::Str(s.clone()),
            // Unreachable by construction: harvest resolves every ordinal. Rendering
            // one as a number would put a meaningless integer in a cursor, so this
            // reports "no value" instead, and complains in a debug build.
            SortValue::StrOrd(_) => {
                debug_assert!(false, "an unresolved term ordinal reached the response");
                Value::Null
            }
        }
    }

    /// Whether this value is a segment-local ordinal awaiting resolution.
    pub fn is_term_ord(&self) -> bool {
        matches!(self, SortValue::StrOrd(_))
    }

    /// The inverse of [`SortValue::to_value`], used when a cursor is decoded.
    ///
    /// A cursor round-trips through JSON, so an `i64` sort value larger than 2^53
    /// comes back rounded. Sort keys that need exact integers beyond that range are
    /// not cursor-safe; everything a feed ranks on (timestamps in milliseconds,
    /// counters, scores) is well inside it.
    pub fn from_value(v: &Value) -> SortValue {
        match v {
            Value::Null => SortValue::Missing,
            Value::Bool(b) => SortValue::Bool(*b),
            Value::Str(s) => SortValue::Str(s.clone()),
            other => match other.as_f64() {
                Some(f) => SortValue::num(f),
                None => SortValue::Missing,
            },
        }
    }
}

impl From<AggKey> for SortValue {
    fn from(k: AggKey) -> Self {
        match k {
            AggKey::Bool(b) => SortValue::Bool(b),
            AggKey::Str(s) => SortValue::Str(s),
            AggKey::I64(v) => SortValue::num(v as f64),
            AggKey::U64(v) => SortValue::num(v as f64),
            AggKey::F64(v) => SortValue::num(v),
        }
    }
}

/// Where one sort key's value comes from.
#[derive(Clone)]
pub enum SortSource {
    /// The inner query's score.
    Score,
    /// A compiled expression, evaluated per document.
    Scorer(Arc<dyn DocScorer>),
    /// A fast field, by Wagon field name.
    Field(String),
}

impl std::fmt::Debug for SortSource {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            SortSource::Score => f.write_str("_score"),
            SortSource::Scorer(s) => write!(f, "_expr({})", s.source()),
            SortSource::Field(n) => write!(f, "field({n})"),
        }
    }
}

/// One compiled sort key.
#[derive(Clone, Debug)]
pub struct SortKeySpec {
    pub source: SortSource,
    pub desc: bool,
    pub missing_last: bool,
}

impl SortKeySpec {
    pub fn score(desc: bool) -> Self {
        SortKeySpec {
            source: SortSource::Score,
            desc,
            missing_last: false,
        }
    }

    pub fn field(name: impl Into<String>, desc: bool, missing_last: bool) -> Self {
        SortKeySpec {
            source: SortSource::Field(name.into()),
            desc,
            missing_last,
        }
    }

    pub fn scorer(scorer: Arc<dyn DocScorer>, desc: bool, missing_last: bool) -> Self {
        SortKeySpec {
            source: SortSource::Scorer(scorer),
            desc,
            missing_last,
        }
    }

    fn needs_score(&self) -> bool {
        // An expression may call `score()`, and nothing in the compiled form says
        // whether it does, so a scorer key forces scoring on.
        matches!(self.source, SortSource::Score | SortSource::Scorer(_))
    }

    /// Order of `a` against `b` for this key alone. `Less` means "ranks earlier".
    fn compare(&self, a: &SortValue, b: &SortValue) -> Ordering {
        match (a.is_missing(), b.is_missing()) {
            (true, true) => Ordering::Equal,
            (true, false) | (false, true) => {
                let missing_is_a = a.is_missing();
                let missing_goes_last = self.missing_last || self.desc;
                match (missing_is_a, missing_goes_last) {
                    (true, true) | (false, false) => Ordering::Greater,
                    (true, false) | (false, true) => Ordering::Less,
                }
            }
            (false, false) => {
                let ord = a.natural_cmp(b);
                if self.desc {
                    ord.reverse()
                } else {
                    ord
                }
            }
        }
    }
}

/// A request's sort, compiled once and shared across segments.
#[derive(Clone, Debug)]
pub struct CompiledSort {
    specs: Vec<SortKeySpec>,
}

impl CompiledSort {
    /// Compile a request's `sort`. An empty list becomes `_score` descending.
    ///
    /// Every key is checked against the schema first: `wagon_schema::validate_sort_key`
    /// accepts the `_score` and `_expr` sentinels and requires anything else to be a
    /// declared `fast` field. A schema cannot know in advance what a request will
    /// sort on, so this is where that rule is enforced, and the caller gets a 400
    /// that names the field instead of an empty result or a Tantivy error from
    /// somewhere further down.
    pub fn compile(keys: &[SortKey], schema: &IndexSchema) -> Result<Self> {
        if keys.is_empty() {
            return Ok(CompiledSort {
                specs: vec![SortKeySpec::score(true)],
            });
        }
        let mut specs = Vec::with_capacity(keys.len());
        for key in keys {
            wagon_schema::validate_sort_key(schema, key)?;
            let source = match key.field.as_str() {
                SCORE_KEY => SortSource::Score,
                EXPR_KEY => {
                    let src = key.expr.as_deref().ok_or_else(|| {
                        WagonError::BadRequest(
                            "sort on `_expr` needs an `expr` with the expression source".into(),
                        )
                    })?;
                    SortSource::Scorer(Arc::new(wagon_expr::Expr::compile(src)?))
                }
                "" => return Err(WagonError::BadRequest("sort key has an empty field".into())),
                name => SortSource::Field(name.to_string()),
            };
            specs.push(SortKeySpec {
                source,
                desc: key.desc,
                missing_last: key.missing_last,
            });
        }
        Ok(CompiledSort { specs })
    }

    /// Build from already-resolved keys. The way to sort on something that is not a
    /// `wagon-expr` expression, and the way tests reach the sort machinery without one.
    pub fn from_specs(specs: Vec<SortKeySpec>) -> Self {
        CompiledSort { specs }
    }

    pub fn specs(&self) -> &[SortKeySpec] {
        &self.specs
    }

    pub fn len(&self) -> usize {
        self.specs.len()
    }

    pub fn is_empty(&self) -> bool {
        self.specs.is_empty()
    }

    /// Whether the query must be scored at all.
    pub fn needs_score(&self) -> bool {
        self.specs.iter().any(SortKeySpec::needs_score)
    }

    /// Compare two documents' sort values. `Less` means "ranks earlier".
    /// Ties here are broken by document id in [`CompiledSort::compare_full`].
    pub fn compare(&self, a: &[SortValue], b: &[SortValue]) -> Ordering {
        for (i, spec) in self.specs.iter().enumerate() {
            let av = a.get(i).unwrap_or(&SortValue::Missing);
            let bv = b.get(i).unwrap_or(&SortValue::Missing);
            match spec.compare(av, bv) {
                Ordering::Equal => continue,
                other => return other,
            }
        }
        Ordering::Equal
    }

    /// The full order, including the document-id tie-break that makes results stable
    /// across segment layouts.
    pub fn compare_full(&self, a: (&[SortValue], &str), b: (&[SortValue], &str)) -> Ordering {
        self.compare(a.0, b.0).then_with(|| a.1.cmp(b.1))
    }
}

/// A [`CompiledSort`] with its field slots resolved.
pub struct SegmentSort {
    sort: Arc<CompiledSort>,
    slots: Vec<Option<usize>>,
}

impl SegmentSort {
    /// Resolve each field key to its fast slot. Once per request, not per segment
    /// and certainly not per document.
    pub fn resolve(sort: Arc<CompiledSort>, env: &EvalEnv) -> Result<Self> {
        let mut slots = Vec::with_capacity(sort.specs.len());
        for spec in &sort.specs {
            slots.push(match &spec.source {
                SortSource::Field(name) => Some(env.fast_slot(name)?),
                _ => None,
            });
        }
        Ok(SegmentSort { sort, slots })
    }

    pub fn sort(&self) -> &Arc<CompiledSort> {
        &self.sort
    }

    /// The sort key of one document, with text resolved. `eval` is positioned on the
    /// document first, so expression keys see the right fields, counters and score.
    ///
    /// Prefer [`SegmentSort::segment_key`] inside a collection loop: this one pays an
    /// sstable lookup per string key per document.
    pub fn key(&self, doc: u32, score: f32, eval: &SegmentEval) -> Vec<SortValue> {
        self.key_inner(doc, score, eval, true)
    }

    /// The sort key of one document, leaving text fields as segment-local term
    /// ordinals ([`SortValue::StrOrd`]).
    ///
    /// This is what a collection loop should use. The ordinals order correctly
    /// against each other within the segment, and cost a columnar read instead of a
    /// dictionary lookup, a possible ZSTD block decompression and a `String`
    /// allocation. Call [`SegmentSort::resolve_strings`] on whatever survives before
    /// it leaves the segment.
    /// [`SegmentSort::segment_key`] into a buffer the caller reuses.
    pub fn segment_key_into(
        &self,
        out: &mut Vec<SortValue>,
        doc: u32,
        score: f32,
        eval: &SegmentEval,
    ) {
        self.key_into(out, doc, score, eval, false);
    }

    /// [`SegmentSort::key`] into a buffer the caller reuses.
    pub fn key_into_buf(&self, out: &mut Vec<SortValue>, doc: u32, score: f32, eval: &SegmentEval) {
        self.key_into(out, doc, score, eval, true);
    }

    pub fn segment_key(&self, doc: u32, score: f32, eval: &SegmentEval) -> Vec<SortValue> {
        self.key_inner(doc, score, eval, false)
    }

    fn key_inner(
        &self,
        doc: u32,
        score: f32,
        eval: &SegmentEval,
        resolve_text: bool,
    ) -> Vec<SortValue> {
        let mut out = Vec::with_capacity(self.sort.specs.len());
        self.key_into(&mut out, doc, score, eval, resolve_text);
        out
    }

    /// Build a sort key into a buffer the caller owns and reuses.
    ///
    /// A collection loop runs this once per *matching* document while admitting only
    /// the few that beat the current threshold, so allocating a fresh `Vec` per
    /// document means throwing nearly all of them away. The buffer is cleared and
    /// refilled instead, and only a key that is actually admitted is copied.
    pub fn key_into(
        &self,
        out: &mut Vec<SortValue>,
        doc: u32,
        score: f32,
        eval: &SegmentEval,
        resolve_text: bool,
    ) {
        out.clear();
        let mut positioned = false;
        for (spec, slot) in self.sort.specs.iter().zip(self.slots.iter()) {
            let value = match &spec.source {
                SortSource::Score => SortValue::num(score as f64),
                SortSource::Scorer(scorer) => {
                    if !positioned {
                        eval.position(doc, score);
                        positioned = true;
                    }
                    match scorer.score(eval as &dyn EvalContext) {
                        Some(v) => SortValue::num(v),
                        None => SortValue::Missing,
                    }
                }
                SortSource::Field(_) => match *slot {
                    None => SortValue::Missing,
                    Some(s) => {
                        let ff = eval.fast_fields();
                        let is_text = matches!(ff.column(s), Some(FastColumn::Str(_)));
                        if is_text && !resolve_text {
                            match ff.term_ord(s, doc) {
                                Some(ord) => SortValue::StrOrd(ord),
                                None => SortValue::Missing,
                            }
                        } else {
                            match fields::first_key(ff, s, doc) {
                                Some(k) => SortValue::from(k),
                                None => SortValue::Missing,
                            }
                        }
                    }
                },
            };
            out.push(value);
        }
    }

    /// Replace every [`SortValue::StrOrd`] in `key` with the document's text.
    ///
    /// Called once per surviving candidate, not once per matching document: that
    /// difference is the point of the ordinal. `doc` must be the document the key
    /// came from, in this segment.
    pub fn resolve_strings(&self, key: &mut [SortValue], doc: u32, eval: &SegmentEval) {
        let mut buf = String::new();
        for (value, slot) in key.iter_mut().zip(self.slots.iter()) {
            if !value.is_term_ord() {
                continue;
            }
            let resolved = match slot {
                Some(s) => {
                    buf.clear();
                    eval.fast_fields().str_into(*s, doc, &mut buf)
                }
                None => false,
            };
            *value = if resolved {
                SortValue::Str(std::mem::take(&mut buf))
            } else {
                SortValue::Missing
            };
        }
    }

    /// Each sort key that reads a fast field, as `(position in the key, slot)`.
    ///
    /// Used to resolve a whole page's text keys one column at a time rather than one
    /// document at a time. Numeric columns are included and simply yield nothing to
    /// resolve, which keeps the caller from having to ask what type each slot is.
    pub fn keyed_slots(&self) -> impl Iterator<Item = (usize, usize)> + '_ {
        self.slots
            .iter()
            .enumerate()
            .filter_map(|(i, slot)| slot.map(|s| (i, s)))
    }

    /// Whether any key of this sort reads a text fast field, and so produces
    /// ordinals that must be resolved.
    pub fn has_text_key(&self, eval: &SegmentEval) -> bool {
        self.slots
            .iter()
            .flatten()
            .any(|s| matches!(eval.fast_fields().column(*s), Some(FastColumn::Str(_))))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn asc_field() -> CompiledSort {
        CompiledSort::from_specs(vec![SortKeySpec::field("n", false, false)])
    }
    fn desc_field() -> CompiledSort {
        CompiledSort::from_specs(vec![SortKeySpec::field("n", true, false)])
    }

    fn sorted<'a>(sort: &CompiledSort, mut vals: Vec<(SortValue, &'a str)>) -> Vec<&'a str> {
        vals.sort_by(|a, b| {
            sort.compare_full(
                (std::slice::from_ref(&a.0), a.1),
                (std::slice::from_ref(&b.0), b.1),
            )
        });
        vals.into_iter().map(|(_, id)| id).collect()
    }

    #[test]
    fn ascending_and_descending() {
        let vals = vec![
            (SortValue::Num(3.0), "c"),
            (SortValue::Num(1.0), "a"),
            (SortValue::Num(2.0), "b"),
        ];
        assert_eq!(sorted(&asc_field(), vals.clone()), vec!["a", "b", "c"]);
        assert_eq!(sorted(&desc_field(), vals), vec!["c", "b", "a"]);
    }

    #[test]
    fn missing_sorts_as_the_smallest_value_by_default() {
        let vals = vec![
            (SortValue::Num(2.0), "b"),
            (SortValue::Missing, "m"),
            (SortValue::Num(1.0), "a"),
        ];
        assert_eq!(sorted(&asc_field(), vals.clone()), vec!["m", "a", "b"]);
        assert_eq!(sorted(&desc_field(), vals), vec!["b", "a", "m"]);
    }

    #[test]
    fn missing_last_wins_in_both_directions() {
        let asc = CompiledSort::from_specs(vec![SortKeySpec::field("n", false, true)]);
        let desc = CompiledSort::from_specs(vec![SortKeySpec::field("n", true, true)]);
        let vals = vec![
            (SortValue::Missing, "m"),
            (SortValue::Num(2.0), "b"),
            (SortValue::Num(1.0), "a"),
        ];
        assert_eq!(sorted(&asc, vals.clone()), vec!["a", "b", "m"]);
        assert_eq!(sorted(&desc, vals), vec!["b", "a", "m"]);
    }

    #[test]
    fn ties_break_on_document_id() {
        let sort = desc_field();
        let vals = vec![
            (SortValue::Num(1.0), "z"),
            (SortValue::Num(1.0), "a"),
            (SortValue::Num(1.0), "m"),
        ];
        assert_eq!(sorted(&sort, vals), vec!["a", "m", "z"]);
    }

    #[test]
    fn secondary_keys_apply_in_order() {
        let sort = CompiledSort::from_specs(vec![
            SortKeySpec::field("a", true, false),
            SortKeySpec::field("b", false, false),
        ]);
        let mut rows = vec![
            (vec![SortValue::Num(1.0), SortValue::Num(9.0)], "x"),
            (vec![SortValue::Num(2.0), SortValue::Num(5.0)], "y"),
            (vec![SortValue::Num(2.0), SortValue::Num(1.0)], "z"),
        ];
        rows.sort_by(|a, b| sort.compare_full((&a.0, a.1), (&b.0, b.1)));
        assert_eq!(
            rows.into_iter().map(|r| r.1).collect::<Vec<_>>(),
            vec!["z", "y", "x"]
        );
    }

    #[test]
    fn nan_is_treated_as_missing() {
        assert!(SortValue::num(f64::NAN).is_missing());
        assert_eq!(SortValue::num(1.5), SortValue::Num(1.5));
    }

    #[test]
    fn empty_sort_is_score_descending() {
        let sort = CompiledSort::compile(&[], &crate::testfix::test_schema()).unwrap();
        assert_eq!(sort.len(), 1);
        assert!(sort.needs_score());
        let hi = vec![SortValue::Num(9.0)];
        let lo = vec![SortValue::Num(1.0)];
        assert_eq!(sort.compare(&hi, &lo), Ordering::Less);
    }

    #[test]
    fn expr_sort_key_needs_a_source() {
        let err = CompiledSort::compile(
            &[SortKey {
                field: EXPR_KEY.into(),
                desc: true,
                expr: None,
                missing_last: false,
            }],
            &crate::testfix::test_schema(),
        )
        .unwrap_err();
        assert_eq!(err.status_code(), 400, "{err}");
        assert!(err.to_string().contains("expr"), "{err}");
    }

    #[test]
    fn field_sort_does_not_force_scoring() {
        let sort = CompiledSort::compile(
            &[SortKey {
                field: "price".into(),
                desc: false,
                expr: None,
                missing_last: false,
            }],
            &crate::testfix::test_schema(),
        )
        .unwrap();
        assert!(!sort.needs_score());
    }

    #[test]
    fn sort_values_round_trip_through_json_values() {
        for v in [
            SortValue::Missing,
            SortValue::Bool(true),
            SortValue::Num(-2.5),
            SortValue::Str("x".into()),
        ] {
            assert_eq!(SortValue::from_value(&v.to_value()), v);
        }
    }
}
