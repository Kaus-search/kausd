//! Columnar fast-field access for the scoring loop.
//!
//! Scoring reads fast fields once per candidate document, so the shape here is:
//! open every declared fast field **once per segment** into a slot table, resolve
//! the slot for a name **once per request**, then read per document through
//! [`SegmentFastFields::f64`] / [`SegmentFastFields::i64`], which allocate nothing.
//!
//! Strings are the one exception: a term ordinal has to be turned back into bytes.
//! [`SegmentFastFields::str_into`] writes into a caller-owned buffer so that stays
//! allocation-free too; [`SegmentFastFields::value`] is the convenient, allocating
//! form for code off the hot path.

use std::sync::OnceLock;
use wagon_core::{Result, Value};

use tantivy::columnar::{Column, StrColumn};
use tantivy::{DateTime, DocId, SegmentReader};

use crate::fields::{FieldMap, ValueKind};

/// One opened fast-field column, typed as the schema declared it.
pub enum FastColumn {
    /// The field is declared fast but this segment holds no column for it.
    Missing,
    Str(StrColumn),
    I64(Column<i64>),
    U64(Column<u64>),
    F64(Column<f64>),
    Bool(Column<bool>),
    Date(Column<DateTime>),
}

/// Every fast field of one segment, indexed by slot, opened on first use.
///
/// Build one per segment (a collector's `for_segment`), keep it for the whole
/// segment, and read it per document.
///
/// Opening a column is not free: it resolves a name against the segment's
/// columnar index, which streams an sstable of column names. Opening all of
/// them eagerly meant a query that aggregates one field paid to open every
/// fast field in the schema, once per segment, in each of the four collectors
/// that build one of these -- and on the aggregation shapes that cost more
/// than the aggregation. Profiling put `read_all_columns_in_stream` and
/// `Streamer::advance` above the collect loop itself.
///
/// So each slot opens on first read and is remembered. A query touching one
/// field opens one column. Laziness rather than a caller-supplied list of
/// slots, because a caller that forgot a slot would not get an error -- it
/// would get `Missing`, and a wrong answer that looks like an empty field.
pub struct SegmentFastFields {
    reader: SegmentReader,
    kinds: Vec<(String, ValueKind)>,
    columns: Vec<OnceLock<FastColumn>>,
}

impl SegmentFastFields {
    /// Open every fast field declared in `fm` against `reader`.
    pub fn open(fm: &FieldMap, reader: &SegmentReader) -> Result<SegmentFastFields> {
        let kinds: Vec<(String, ValueKind)> = fm
            .fast_fields()
            .map(|m| (m.name.to_string(), m.kind))
            .collect();
        let columns = kinds.iter().map(|_| OnceLock::new()).collect();
        Ok(SegmentFastFields {
            reader: reader.clone(),
            kinds,
            columns,
        })
    }

    /// Open one slot's column against the segment. Called at most once per
    /// slot, by `column`.
    ///
    /// A failure to open is reported as `Missing` rather than propagated: this
    /// runs inside a per-document read that has no way to return an error, and
    /// an absent column is already the normal case for a segment where no
    /// document carries the field.
    fn open_slot(&self, slot: usize) -> FastColumn {
        let Some((name, kind)) = self.kinds.get(slot) else {
            return FastColumn::Missing;
        };
        let ff = self.reader.fast_fields();
        let name = name.as_str();
        match kind {
            ValueKind::Str => match ff.str(name) {
                Ok(Some(c)) => FastColumn::Str(c),
                _ => FastColumn::Missing,
            },
            // `column_opt`, not `i64()`/`u64()`/...: a segment in which no
            // document carries the field has no column at all, and that is
            // normal, not an error.
            ValueKind::I64 => opt(ff.column_opt(name).ok().flatten(), FastColumn::I64),
            ValueKind::U64 => opt(ff.column_opt(name).ok().flatten(), FastColumn::U64),
            ValueKind::F64 => opt(ff.column_opt(name).ok().flatten(), FastColumn::F64),
            ValueKind::Bool => opt(ff.column_opt(name).ok().flatten(), FastColumn::Bool),
            ValueKind::Date => opt(ff.column_opt(name).ok().flatten(), FastColumn::Date),
            ValueKind::Json => FastColumn::Missing,
        }
    }

    pub fn num_slots(&self) -> usize {
        self.columns.len()
    }

    pub fn column(&self, slot: usize) -> Option<&FastColumn> {
        let cell = self.columns.get(slot)?;
        Some(cell.get_or_init(|| self.open_slot(slot)))
    }

    /// First value of a fast field as `f64`. The scoring path; no allocation.
    /// `None` when the slot is out of range, the column is absent in this
    /// segment, the document has no value, or the field is textual.
    #[inline]
    pub fn f64(&self, slot: usize, doc: DocId) -> Option<f64> {
        match self.column(slot)? {
            FastColumn::I64(c) => c.first(doc).map(|v| v as f64),
            FastColumn::U64(c) => c.first(doc).map(|v| v as f64),
            FastColumn::F64(c) => c.first(doc),
            FastColumn::Bool(c) => c.first(doc).map(|b| if b { 1.0 } else { 0.0 }),
            FastColumn::Date(c) => c.first(doc).map(|d| d.into_timestamp_millis() as f64),
            FastColumn::Str(_) | FastColumn::Missing => None,
        }
    }

    /// First value of a fast field as `i64`. No allocation. Dates come back as
    /// epoch milliseconds.
    #[inline]
    pub fn i64(&self, slot: usize, doc: DocId) -> Option<i64> {
        match self.column(slot)? {
            FastColumn::I64(c) => c.first(doc),
            FastColumn::U64(c) => c.first(doc).map(|v| v as i64),
            FastColumn::F64(c) => c.first(doc).map(|v| v as i64),
            FastColumn::Bool(c) => c.first(doc).map(i64::from),
            FastColumn::Date(c) => c.first(doc).map(|d| d.into_timestamp_millis()),
            FastColumn::Str(_) | FastColumn::Missing => None,
        }
    }

    #[inline]
    pub fn bool(&self, slot: usize, doc: DocId) -> Option<bool> {
        match self.column(slot)? {
            FastColumn::Bool(c) => c.first(doc),
            _ => self.f64(slot, doc).map(|v| v != 0.0),
        }
    }

    /// How many values `doc` holds for one slot, without materialising any of them.
    ///
    /// `value_count` only ever wanted the number. Counting through a key callback made
    /// a text column resolve every ordinal to a `String` -- a dictionary lookup, a
    /// block decompression and an allocation per value -- and then drop it, which is
    /// why counting the values of a multi-valued text field was the slowest
    /// aggregation in the suite.
    #[inline]
    pub fn value_count(&self, slot: usize, doc: DocId) -> u64 {
        let Some(column) = self.column(slot) else {
            return 0;
        };
        match column {
            FastColumn::Str(c) => c.term_ords(doc).count() as u64,
            FastColumn::I64(c) => c.values_for_doc(doc).count() as u64,
            FastColumn::U64(c) => c.values_for_doc(doc).count() as u64,
            FastColumn::F64(c) => c.values_for_doc(doc).count() as u64,
            FastColumn::Bool(c) => c.values_for_doc(doc).count() as u64,
            FastColumn::Date(c) => c.values_for_doc(doc).count() as u64,
            FastColumn::Missing => 0,
        }
    }

    /// Every value of a multi-valued numeric fast field, without allocating.
    #[inline]
    pub fn for_each_f64(&self, slot: usize, doc: DocId, mut f: impl FnMut(f64)) {
        let Some(column) = self.column(slot) else {
            return;
        };
        match column {
            FastColumn::I64(c) => c.values_for_doc(doc).for_each(|v| f(v as f64)),
            FastColumn::U64(c) => c.values_for_doc(doc).for_each(|v| f(v as f64)),
            FastColumn::F64(c) => c.values_for_doc(doc).for_each(f),
            FastColumn::Bool(c) => c
                .values_for_doc(doc)
                .for_each(|b| f(if b { 1.0 } else { 0.0 })),
            FastColumn::Date(c) => c
                .values_for_doc(doc)
                .for_each(|d| f(d.into_timestamp_millis() as f64)),
            FastColumn::Str(_) | FastColumn::Missing => {}
        }
    }

    /// First value of a text fast field, written into `out`. Reuse `out` across
    /// documents to keep the loop allocation-free. Returns false when there is no
    /// value.
    pub fn str_into(&self, slot: usize, doc: DocId, out: &mut String) -> bool {
        out.clear();
        let Some(FastColumn::Str(column)) = self.column(slot) else {
            return false;
        };
        let Some(ord) = column.term_ords(doc).next() else {
            return false;
        };
        column.ord_to_str(ord, out).unwrap_or(false)
    }

    /// Term ordinal of a text fast field's first value. Ordinals are comparable
    /// and groupable within one segment without touching the dictionary, which is
    /// what collapse wants.
    #[inline]
    pub fn term_ord(&self, slot: usize, doc: DocId) -> Option<u64> {
        match self.column(slot)? {
            FastColumn::Str(c) => c.term_ords(doc).next(),
            _ => None,
        }
    }

    /// Resolve many term ordinals of one column in a single pass over its dictionary.
    ///
    /// `ord_to_str` locates the sstable block holding its ordinal and decompresses it,
    /// every time. Resolving a page of results in ranking order therefore decompresses
    /// one block per result, and the blocks repeat: a thousand results over a dictionary
    /// of a few hundred blocks decompresses the same blocks again and again. Deep
    /// pagination made that visible -- `from=1000` spent most of its time in ZSTD.
    ///
    /// Sorting the ordinals first lets the dictionary stream instead: each block is
    /// opened once and read through in order.
    ///
    /// `batch` is `(ordinal, index)` pairs and is sorted in place. Each resolved term is
    /// written to `out[index]`, so the caller gets results back in its own order.
    /// Returns false, having written nothing it can rely on, if the slot is not a text
    /// column or the dictionary does not hold every ordinal -- the caller is expected to
    /// fall back to the per-document path.
    pub fn resolve_term_ords(
        &self,
        slot: usize,
        batch: &mut [(u64, usize)],
        out: &mut [String],
    ) -> bool {
        let Some(FastColumn::Str(column)) = self.column(slot) else {
            return false;
        };
        batch.sort_unstable_by_key(|(ord, _)| *ord);
        let mut seen = 0usize;
        let complete = column
            .dictionary()
            .sorted_ords_to_term_cb(batch.iter().map(|(ord, _)| *ord), |bytes| {
                if let Ok(text) = std::str::from_utf8(bytes) {
                    if let Some(slot) = batch.get(seen).and_then(|(_, i)| out.get_mut(*i)) {
                        slot.clear();
                        slot.push_str(text);
                    }
                }
                seen += 1;
                Ok(())
            })
            .unwrap_or(false);
        complete && seen == batch.len()
    }

    /// Allocating convenience: the first value as a `Value`. Off the hot path.
    pub fn value(&self, slot: usize, doc: DocId) -> Value {
        match self.column(slot) {
            Some(FastColumn::Str(_)) => {
                let mut buf = String::new();
                if self.str_into(slot, doc, &mut buf) {
                    Value::Str(buf)
                } else {
                    Value::Null
                }
            }
            Some(FastColumn::I64(c)) => c.first(doc).map(Value::I64).unwrap_or(Value::Null),
            Some(FastColumn::U64(c)) => c.first(doc).map(Value::U64).unwrap_or(Value::Null),
            Some(FastColumn::F64(c)) => c.first(doc).map(Value::F64).unwrap_or(Value::Null),
            Some(FastColumn::Bool(c)) => c.first(doc).map(Value::Bool).unwrap_or(Value::Null),
            Some(FastColumn::Date(c)) => c
                .first(doc)
                .map(|d| Value::Date(d.into_timestamp_millis()))
                .unwrap_or(Value::Null),
            Some(FastColumn::Missing) | None => Value::Null,
        }
    }
}

fn opt<T>(column: Option<Column<T>>, wrap: impl FnOnce(Column<T>) -> FastColumn) -> FastColumn {
    match column {
        Some(c) => wrap(c),
        None => FastColumn::Missing,
    }
}
