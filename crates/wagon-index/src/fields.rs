//! Schema translation: `wagon_core::IndexSchema` -> `tantivy::schema::Schema`, plus
//! the [`FieldMap`] that resolves a Wagon field name (and its subfields) back to a
//! `tantivy::schema::Field`.
//!
//! The query and collector layers resolve names through this map, so the rules for
//! where a subfield lives are written down exactly once, here.

use std::collections::HashMap;

use tantivy::schema::{
    DateOptions, DateTimePrecision, Field, IndexRecordOption, JsonObjectOptions, NumericOptions,
    Schema, TextFieldIndexing, TextOptions,
};
use tantivy::Term;
use wagon_core::schema::{FieldDef, FieldType, IndexSchema};
use wagon_core::{Result, WagonError};

/// Fast-field tokenizer for text and keyword fast fields: store the value
/// verbatim. One of Tantivy's own, which is why the index keeps the built-in
/// tokenizers alongside the Wagon analyzers.
pub const FAST_TOKENIZER_RAW: &str = "raw";

/// Suffix of the case-folded subfield of a `Keyword { lowercase: true }` field.
///
/// The search-as-you-type suffixes live in `wagon-schema`, which three crates
/// share. This one is only ever created and read through [`FieldMap`], so it
/// lives here.
pub const SUFFIX_LOWER: &str = "._lower";

/// Suffixes this crate appends to a declared field name. A declared field may not
/// end in one of these, or it would collide with a generated subfield.
const RESERVED_SUFFIXES: [&str; 4] = [
    wagon_schema::SAYT_2GRAM_SUFFIX,
    wagon_schema::SAYT_3GRAM_SUFFIX,
    wagon_schema::SAYT_PREFIX_SUFFIX,
    SUFFIX_LOWER,
];

/// A subfield of a declared field.
///
/// Subfields are separate Tantivy fields with their own analyzer. They exist so a
/// query can ask for a different view of the same text without the caller knowing
/// how the view is spelled.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SubField {
    /// `{f}._2gram`, two-token shingles. Search-as-you-type only.
    Gram2,
    /// `{f}._3gram`, three-token shingles. Search-as-you-type only.
    Gram3,
    /// `{f}._prefix`, edge n-grams. Search-as-you-type only.
    Prefix,
    /// `{f}._lower`, case-folded whole value. `Keyword { lowercase: true }` only.
    Lower,
}

/// The value shape a field holds, after schema translation. Drives conversion in
/// both directions and the type of fast-field column opened for it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ValueKind {
    Str,
    I64,
    U64,
    F64,
    Bool,
    Date,
    Json,
}

/// One declared Wagon field and everything resolved about it.
#[derive(Debug, Clone)]
pub struct MappedField {
    pub name: String,
    /// The primary Tantivy field.
    pub field: Field,
    /// The declaration this was built from (`stored`, `indexed`, `fast`, `multi`).
    pub def: FieldDef,
    pub kind: ValueKind,
    /// Slot in the fast-field table, when `def.fast`. Resolve once per request and
    /// then read per document; see [`crate::fastfields::SegmentFastFields`].
    pub fast_slot: Option<usize>,
    pub gram2: Option<Field>,
    pub gram3: Option<Field>,
    pub prefix: Option<Field>,
    pub lower: Option<Field>,
}

impl MappedField {
    pub fn subfield(&self, sub: SubField) -> Option<Field> {
        match sub {
            SubField::Gram2 => self.gram2,
            SubField::Gram3 => self.gram3,
            SubField::Prefix => self.prefix,
            SubField::Lower => self.lower,
        }
    }

    /// True when this field carries search-as-you-type subfields.
    pub fn is_sayt(&self) -> bool {
        self.gram2.is_some()
    }
}

/// The column a document's store version is written to.
///
/// Hidden: it is not in the user's schema and cannot be queried. It exists so
/// that a document evicted from the resident id map can be rebuilt whole --
/// body *and* version -- from the index alone. Without it, eviction would
/// lose the version, and a compare-and-set against an evicted document would
/// have to either refuse or guess. Eight bytes a document, on disk, where
/// nothing has to keep them.
///
/// Named for what the project was called when the format was fixed. It is in
/// every index on disk, so renaming it would orphan them all.
pub const VERSION_COLUMN: &str = "_kaus_version";

/// The column a document's original JSON body is written to, when the index
/// has to be able to rebuild it.
///
/// Hidden, stored only, never indexed, never queryable. It exists because a
/// document reconstructed from typed fields is not the document that was
/// written: a field that *may* hold an array -- which is every field in a
/// mapping imported from OpenSearch, because OpenSearch never says -- comes
/// back as a one-element array when a scalar went in. For a resident record
/// the store returns the original bytes, so `_source` would change shape
/// depending on whether a document happened to be cached. A response that
/// depends on cache state is not an answer.
///
/// Only written when the engine is configured to evict, because it is a
/// second copy of every body and nothing else needs it.
///
/// The old name is deliberate, as for [`VERSION_COLUMN`].
pub const SOURCE_COLUMN: &str = "_kaus_source";

/// Name -> `tantivy::schema::Field` resolution for one index.
///
/// Built once when the index is opened and shared behind an `Arc`; every query and
/// collector resolves through it rather than re-deriving naming rules.
#[derive(Debug)]
pub struct FieldMap {
    schema: Schema,
    id_field: Field,
    /// See [`VERSION_COLUMN`].
    version_field: Field,
    source_field: Field,
    id_name: String,
    fields: Vec<MappedField>,
    by_name: HashMap<String, usize>,
    /// Fast slot -> index into `fields`.
    fast_slots: Vec<usize>,
}

impl FieldMap {
    /// Translate a Wagon schema into a Tantivy schema and the map over it.
    ///
    /// The id field is always stored, indexed as a single term and made fast,
    /// whatever its declaration says: deletes, updates and collapse all need it.
    pub fn build(schema: &IndexSchema) -> Result<FieldMap> {
        let mut builder = Schema::builder();
        let mut fields: Vec<MappedField> = Vec::with_capacity(schema.fields.len() + 1);
        let mut by_name: HashMap<String, usize> = HashMap::new();
        let mut fast_slots: Vec<usize> = Vec::new();

        // The id field first, so its slot is stable at 0.
        let id_def = match schema.field(&schema.id_field) {
            Some(d) => {
                if !matches!(d.ftype, FieldType::Keyword { .. }) {
                    return Err(WagonError::Schema(format!(
                        "id field `{}` must be a keyword field",
                        schema.id_field
                    )));
                }
                FieldDef {
                    stored: true,
                    indexed: true,
                    fast: true,
                    multi: false,
                    ..d.clone()
                }
            }
            None => FieldDef {
                name: schema.id_field.clone(),
                ftype: FieldType::Keyword { lowercase: false },
                stored: true,
                indexed: true,
                fast: true,
                multi: false,
            },
        };

        let mut declared: Vec<&FieldDef> = Vec::with_capacity(schema.fields.len());
        declared.push(&id_def);
        for def in &schema.fields {
            if def.name == schema.id_field {
                continue;
            }
            if def.name.is_empty() {
                return Err(WagonError::Schema("field name must not be empty".into()));
            }
            if let Some(suffix) = RESERVED_SUFFIXES.iter().find(|s| def.name.ends_with(**s)) {
                return Err(WagonError::Schema(format!(
                    "field name `{}` ends in `{suffix}`, which wagon-index generates",
                    def.name
                )));
            }
            declared.push(def);
        }

        for def in declared {
            if by_name.contains_key(&def.name) {
                return Err(WagonError::Schema(format!(
                    "duplicate field `{}`",
                    def.name
                )));
            }
            let mut mapped = add_field(&mut builder, def)?;
            if mapped.def.fast {
                mapped.fast_slot = Some(fast_slots.len());
                fast_slots.push(fields.len());
            }
            by_name.insert(def.name.clone(), fields.len());
            fields.push(mapped);
        }

        // Added after the declared fields so no user field's slot moves, and
        // outside `fields` so nothing can query it or see it in a response.
        let source_field = builder.add_text_field(
            SOURCE_COLUMN,
            tantivy::schema::TextOptions::default().set_stored(),
        );
        let version_field = builder.add_u64_field(
            VERSION_COLUMN,
            tantivy::schema::NumericOptions::default()
                .set_stored()
                .set_fast(),
        );

        let tantivy_schema = builder.build();
        let id_field = fields[0].field;
        Ok(FieldMap {
            schema: tantivy_schema,
            id_field,
            version_field,
            source_field,
            id_name: schema.id_field.clone(),
            fields,
            by_name,
            fast_slots,
        })
    }

    /// The hidden column a document's store version is written to.
    /// See [`VERSION_COLUMN`].
    pub fn version_field(&self) -> Field {
        self.version_field
    }

    /// The hidden column holding the document's original JSON. See
    /// [`SOURCE_COLUMN`].
    pub fn source_field(&self) -> Field {
        self.source_field
    }

    pub fn tantivy_schema(&self) -> &Schema {
        &self.schema
    }

    pub fn id_field(&self) -> Field {
        self.id_field
    }

    pub fn id_name(&self) -> &str {
        &self.id_name
    }

    /// The term a document is deleted or looked up by.
    pub fn id_term(&self, id: &str) -> Term {
        Term::from_field_text(self.id_field, id)
    }

    pub fn get(&self, name: &str) -> Option<&MappedField> {
        self.by_name.get(name).map(|i| &self.fields[*i])
    }

    pub fn field(&self, name: &str) -> Option<Field> {
        self.get(name).map(|m| m.field)
    }

    pub fn subfield(&self, name: &str, sub: SubField) -> Option<Field> {
        self.get(name).and_then(|m| m.subfield(sub))
    }

    /// Resolve a path that may already name a subfield, e.g. `title._prefix`.
    /// Queries written by hand use this; code that knows which view it wants
    /// should call [`FieldMap::subfield`] instead.
    pub fn resolve(&self, path: &str) -> Option<Field> {
        if let Some(f) = self.field(path) {
            return Some(f);
        }
        let (base, suffix) = path.rsplit_once('.')?;
        let mapped = self.get(base)?;
        match suffix {
            "_2gram" => mapped.gram2,
            "_3gram" => mapped.gram3,
            "_prefix" => mapped.prefix,
            "_lower" => mapped.lower,
            _ => None,
        }
    }

    pub fn fields(&self) -> &[MappedField] {
        &self.fields
    }

    /// Slot for a fast field, resolved once per request. `None` when the field is
    /// not declared fast or does not exist.
    pub fn fast_slot(&self, name: &str) -> Option<usize> {
        self.get(name).and_then(|m| m.fast_slot)
    }

    /// Fast fields in slot order.
    pub fn fast_fields(&self) -> impl Iterator<Item = &MappedField> {
        self.fast_slots.iter().map(|i| &self.fields[*i])
    }

    pub fn num_fast_slots(&self) -> usize {
        self.fast_slots.len()
    }
}

fn text_indexing(analyzer: &str, positions: bool) -> TextFieldIndexing {
    TextFieldIndexing::default()
        .set_tokenizer(analyzer)
        .set_index_option(if positions {
            IndexRecordOption::WithFreqsAndPositions
        } else {
            IndexRecordOption::WithFreqs
        })
}

/// A search-as-you-type or case-folded subfield: indexed with its own analyzer,
/// never stored (the parent field carries the value) and never fast.
fn subfield_options(analyzer: &str, positions: bool) -> TextOptions {
    TextOptions::default().set_indexing_options(text_indexing(analyzer, positions))
}

fn add_field(builder: &mut tantivy::schema::SchemaBuilder, def: &FieldDef) -> Result<MappedField> {
    let mut mapped = MappedField {
        name: def.name.clone(),
        field: Field::from_field_id(0),
        def: def.clone(),
        kind: ValueKind::Str,
        fast_slot: None,
        gram2: None,
        gram3: None,
        prefix: None,
        lower: None,
    };

    match &def.ftype {
        FieldType::Text {
            analyzer,
            search_as_you_type,
            positions,
        } => {
            let mut opts = TextOptions::default();
            if def.indexed {
                opts = opts.set_indexing_options(text_indexing(analyzer, *positions));
            }
            if def.stored {
                opts = opts.set_stored();
            }
            if def.fast {
                opts = opts.set_fast(Some(FAST_TOKENIZER_RAW));
            }
            mapped.kind = ValueKind::Str;
            mapped.field = builder.add_text_field(&def.name, opts);

            if *search_as_you_type {
                // The names and the analyzers are two halves of one pair, in the
                // same order, both owned by wagon-schema. Zipping them is what keeps
                // a `_3gram` field from being built with the 2-gram analyzer.
                let names = wagon_schema::sayt_subfields(&def.name);
                let analyzers = wagon_schema::SAYT_SUBFIELD_ANALYZERS;
                // Shingles and edge n-grams keep their source token's position, and
                // are matched as phrases, so these always record positions whatever
                // the parent field asked for.
                let mut subfields = names
                    .iter()
                    .zip(analyzers)
                    .map(|(name, analyzer)| {
                        builder.add_text_field(name, subfield_options(analyzer, true))
                    })
                    .collect::<Vec<_>>()
                    .into_iter();
                mapped.gram2 = subfields.next();
                mapped.gram3 = subfields.next();
                mapped.prefix = subfields.next();
            }
        }
        FieldType::Keyword { lowercase } => {
            let mut opts = TextOptions::default();
            if def.indexed {
                opts = opts.set_indexing_options(
                    TextFieldIndexing::default()
                        .set_tokenizer(wagon_analysis::KEYWORD)
                        .set_index_option(IndexRecordOption::Basic)
                        .set_fieldnorms(false),
                );
            }
            if def.stored {
                opts = opts.set_stored();
            }
            if def.fast {
                opts = opts.set_fast(Some(FAST_TOKENIZER_RAW));
            }
            mapped.kind = ValueKind::Str;
            mapped.field = builder.add_text_field(&def.name, opts);

            if *lowercase {
                let name = format!("{}{}", def.name, SUFFIX_LOWER);
                mapped.lower = Some(
                    builder.add_text_field(
                        &name,
                        TextOptions::default().set_indexing_options(
                            TextFieldIndexing::default()
                                .set_tokenizer(wagon_analysis::KEYWORD_LOWER)
                                .set_index_option(IndexRecordOption::Basic)
                                .set_fieldnorms(false),
                        ),
                    ),
                );
            }
        }
        FieldType::I64 => {
            mapped.kind = ValueKind::I64;
            mapped.field = builder.add_i64_field(&def.name, numeric_options(def));
        }
        FieldType::U64 => {
            mapped.kind = ValueKind::U64;
            mapped.field = builder.add_u64_field(&def.name, numeric_options(def));
        }
        FieldType::F64 => {
            mapped.kind = ValueKind::F64;
            mapped.field = builder.add_f64_field(&def.name, numeric_options(def));
        }
        // A vector is a multi-valued `f64` column. Tantivy already stores,
        // snapshots and recovers those, and reading one back per candidate
        // document is exactly what a fast field is for. The dimensions are
        // the schema's business, not the column's: Tantivy sees a row of
        // numbers and the schema says how many there must be.
        FieldType::DenseVector { .. } => {
            mapped.kind = ValueKind::F64;
            mapped.field = builder.add_f64_field(&def.name, numeric_options(def));
        }
        FieldType::Bool => {
            mapped.kind = ValueKind::Bool;
            mapped.field = builder.add_bool_field(&def.name, numeric_options(def));
        }
        FieldType::Date => {
            // Wagon dates are epoch milliseconds, so the fast field keeps that
            // precision. Indexed date *terms* are always truncated to seconds by
            // Tantivy (`DATE_TIME_PRECISION_INDEXED`); range queries inherit that.
            let mut opts = DateOptions::default().set_precision(DateTimePrecision::Milliseconds);
            if def.stored {
                opts = opts.set_stored();
            }
            if def.indexed {
                opts = opts.set_indexed();
            }
            if def.fast {
                opts = opts.set_fast();
            }
            mapped.kind = ValueKind::Date;
            mapped.field = builder.add_date_field(&def.name, opts);
        }
        FieldType::Json => {
            // Stored only, by contract: a JSON blob is carried, never searched.
            mapped.kind = ValueKind::Json;
            mapped.field =
                builder.add_json_field(&def.name, JsonObjectOptions::default().set_stored());
            mapped.def.indexed = false;
            mapped.def.fast = false;
        }
    }

    Ok(mapped)
}

fn numeric_options(def: &FieldDef) -> NumericOptions {
    let mut opts = NumericOptions::default();
    if def.stored {
        opts = opts.set_stored();
    }
    if def.indexed {
        opts = opts.set_indexed();
    }
    if def.fast {
        opts = opts.set_fast();
    }
    opts
}
