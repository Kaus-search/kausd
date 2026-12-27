//! Analysed text queries: `match`, `multi_match`, `phrase` and `phrase_prefix`.
//!
//! Query text is run through **the field's own analyzer**, taken from the index's
//! tokenizer manager, so the query terms and the indexed terms are produced by the
//! same pipeline. Anything else silently fails to match on the first folding or
//! shingling filter.

use tantivy::query::{
    BooleanQuery, BoostQuery, DisjunctionMaxQuery, EmptyQuery, FuzzyTermQuery, Occur,
    PhrasePrefixQuery, PhraseQuery, Query as TQuery, TermQuery,
};
use tantivy::schema::{Field, IndexRecordOption, Term};
use wagon_core::query::{FieldBoost, Fuzziness};
use wagon_core::schema::{FieldDef, FieldType};
use wagon_core::{Result, WagonError};
use wagon_index::{MappedField, SubField};

use crate::ctx::{has_positions, QueryCtx};
use crate::patterns::prefix_to_regex;

/// One analysed query token: its text and the position the analyzer gave it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct AnalyzedToken {
    pub text: String,
    pub position: usize,
}

/// Run `text` through the analyzer the field was indexed with.
///
/// Keyword fields are not analysed here: the whole input is one token, which is
/// what makes `match` on a keyword field behave like `term`.
pub(crate) fn analyze(ctx: &QueryCtx, def: &FieldDef, text: &str) -> Result<Vec<AnalyzedToken>> {
    analyze_with(ctx, def, text, Expand::Synonyms)
}

/// Whether a query's text should pick up the field's synonyms.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Expand {
    /// The usual: `match`, `term` and the rest expand.
    Synonyms,
    /// A phrase does not.
    ///
    /// A synonym puts two words at one position, and a phrase is a run of
    /// positions. Tantivy's `PhraseQuery` takes one term per offset, so an
    /// expanded phrase would either be silently reinterpreted as a longer
    /// run of consecutive words -- matching nothing -- or need a position
    /// graph the analysis chain cannot express. Both of those are worse
    /// than a phrase meaning the words in it, which is what somebody
    /// quoting a phrase asked for. Documented in ADR 0005.
    Never,
}

pub(crate) fn analyze_with(
    ctx: &QueryCtx,
    def: &FieldDef,
    text: &str,
    expand: Expand,
) -> Result<Vec<AnalyzedToken>> {
    match &def.ftype {
        FieldType::Keyword { .. } => {
            if text.is_empty() {
                // wagon-index never indexes an empty string, so an empty query
                // term can only match nothing.
                return Ok(Vec::new());
            }
            Ok(vec![AnalyzedToken {
                text: text.to_string(),
                position: 0,
            }])
        }
        FieldType::Text { analyzer, .. } => {
            // A query is compiled with the analyzer's *search* chain when it
            // has one, which is how synonyms reach queries without reaching
            // the index. An analyzer with no synonyms registers no such
            // chain, so this falls through to the one that wrote the field
            // and the two still agree -- which is what highlighting depends
            // on. See ADR 0005.
            let search_name = wagon_analysis::registry::search_variant_of(analyzer);
            let search_name = match expand {
                Expand::Synonyms => Some(search_name),
                Expand::Never => None,
            };
            // Unknown analyzer is an error, never a silent fall back to a
            // default: analysing with the wrong chain shows up months later as
            // missing results.
            let mut pipeline = search_name
                .and_then(|n| ctx.tokenizers.get(&n))
                .or_else(|| ctx.tokenizers.get(analyzer))
                .ok_or_else(|| {
                    WagonError::Query(format!(
                        "analyzer {analyzer:?} is not registered for field {}",
                        def.name
                    ))
                })?;
            let mut out = Vec::new();
            let mut stream = pipeline.token_stream(text);
            while stream.advance() {
                let token = stream.token();
                out.push(AnalyzedToken {
                    text: token.text.clone(),
                    position: token.position,
                });
            }
            Ok(out)
        }
        other => Err(WagonError::Query(format!(
            "field {} is {other:?}; analysed text queries need a text or keyword field",
            def.name
        ))),
    }
}

/// `operator` from the AST: `"and"` makes every token required, anything else
/// (including the default) makes them optional.
fn occur_for(operator: Option<&str>) -> Result<Occur> {
    match operator.map(str::to_ascii_lowercase).as_deref() {
        None | Some("or") => Ok(Occur::Should),
        Some("and") => Ok(Occur::Must),
        Some(other) => Err(WagonError::Query(format!(
            "operator must be \"and\" or \"or\", got {other:?}"
        ))),
    }
}

/// One token, as either an exact term query or a fuzzy one. The edit distance
/// comes from [`Fuzziness::distance_for`] applied to the *token's* length, so a
/// short token in a long query stays exact.
fn token_query(field: Field, token: &str, fuzziness: Option<&Fuzziness>) -> Box<dyn TQuery> {
    let term = Term::from_field_text(field, token);
    match fuzziness {
        Some(f) => {
            let distance = f.distance_for(token.chars().count());
            if distance == 0 {
                Box::new(TermQuery::new(term, IndexRecordOption::WithFreqs))
            } else {
                Box::new(FuzzyTermQuery::new(term, distance, true))
            }
        }
        None => Box::new(TermQuery::new(term, IndexRecordOption::WithFreqs)),
    }
}

/// `match`: analyse, then combine the per-token queries.
pub(crate) fn compile_match(
    ctx: &QueryCtx,
    field_name: &str,
    text: &str,
    operator: Option<&str>,
    fuzziness: Option<&Fuzziness>,
    boost: Option<f32>,
) -> Result<Box<dyn TQuery>> {
    let (field, def) = ctx.resolve(field_name)?;
    let occur = occur_for(operator)?;
    let tokens = analyze(ctx, def, text)?;
    if tokens.is_empty() {
        return Ok(Box::new(EmptyQuery));
    }
    let clauses: Vec<(Occur, Box<dyn TQuery>)> = tokens
        .iter()
        .map(|t| (occur, token_query(field, &t.text, fuzziness)))
        .collect();
    let query: Box<dyn TQuery> = Box::new(BooleanQuery::new(clauses));
    Ok(apply_boost(query, boost))
}

/// `match_bool_prefix`: every token is a term except the last, which is a prefix.
///
/// The shape a search-as-you-type box wants. Unlike `phrase_prefix` the tokens
/// need not be adjacent or in order -- somebody halfway through typing may well
/// have typed the words in whatever order came to mind -- so this is a boolean
/// over the completed words plus a prefix for the word still under the cursor.
///
/// `minimum_should_match` applies when the operator leaves the clauses optional,
/// which is how a long query stays useful when one word is misspelt.
pub(crate) fn compile_match_bool_prefix(
    ctx: &QueryCtx,
    field_name: &str,
    text: &str,
    operator: Option<&str>,
    fuzziness: Option<&Fuzziness>,
    minimum_should_match: Option<i32>,
    boost: Option<f32>,
) -> Result<Box<dyn TQuery>> {
    let (field, def) = ctx.resolve(field_name)?;
    let occur = occur_for(operator)?;
    let tokens = analyze(ctx, def, text)?;
    if tokens.is_empty() {
        return Ok(Box::new(EmptyQuery));
    }
    let last = tokens.len() - 1;
    let mut clauses: Vec<(Occur, Box<dyn TQuery>)> = Vec::with_capacity(tokens.len());
    for (i, t) in tokens.iter().enumerate() {
        let q: Box<dyn TQuery> = if i == last {
            // The word being typed: anything starting with it will do. Fuzziness
            // is deliberately not applied here -- a prefix of a half-typed word is
            // already a loose match, and the two together match nearly anything.
            crate::compile::regex_query(&crate::patterns::prefix_to_regex(&t.text)?, field)?
        } else {
            token_query(field, &t.text, fuzziness)
        };
        clauses.push((occur, q));
    }
    let boolean = match minimum_should_match {
        Some(msm) if occur == Occur::Should => {
            BooleanQuery::with_minimum_required_clauses(clauses, msm.max(0) as usize)
        }
        _ => BooleanQuery::new(clauses),
    };
    Ok(apply_boost(Box::new(boolean), boost))
}

/// Expand any `*` in a field name against the schema.
///
/// `"fields": ["*.analyzed"]` is ordinary in a multi-field search: one name
/// standing for however many fields an index happens to have. The schema is
/// known here, so the pattern resolves to the real list -- and a pattern that
/// matches nothing is an error, not an empty search, because a search over no
/// fields returns nothing and looks exactly like a search that found nothing.
///
/// Only `*` is taken, and only as a literal wildcard. A name with no `*` is
/// passed through untouched, so the usual case costs one scan for a character.
fn expand_patterns(ctx: &QueryCtx, fields: &[FieldBoost]) -> Result<Vec<FieldBoost>> {
    if !fields.iter().any(|f| f.field.contains('*')) {
        return Ok(fields.to_vec());
    }
    let mut out: Vec<FieldBoost> = Vec::with_capacity(fields.len());
    for fb in fields {
        if !fb.field.contains('*') {
            out.push(fb.clone());
            continue;
        }
        let before = out.len();
        for def in &ctx.schema.fields {
            if glob_match(&fb.field, &def.name)
                && matches!(def.ftype, wagon_core::FieldType::Text { .. })
                && !out.iter().any(|existing| existing.field == def.name)
            {
                out.push(FieldBoost {
                    field: def.name.clone(),
                    boost: fb.boost,
                });
            }
        }
        if out.len() == before {
            return Err(WagonError::Query(format!(
                "no analyzed field matches `{}`. A multi_match over no fields \
                 matches nothing, which is indistinguishable from a search that \
                 found nothing, so this is an error rather than an empty result",
                fb.field
            )));
        }
    }
    Ok(out)
}

/// `*` matches any run of characters, including none. Nothing else is special.
fn glob_match(pattern: &str, name: &str) -> bool {
    let mut parts = pattern.split('*');
    let Some(first) = parts.next() else {
        return false;
    };
    if !name.starts_with(first) {
        return false;
    }
    let mut rest = &name[first.len()..];
    let parts: Vec<&str> = parts.collect();
    for (i, part) in parts.iter().enumerate() {
        let last = i + 1 == parts.len();
        if last {
            // The final literal must sit at the very end, or the pattern ended
            // in `*` and anything may follow.
            return part.is_empty() || rest.ends_with(part);
        }
        match rest.find(part) {
            Some(at) => rest = &rest[at + part.len()..],
            None => return false,
        }
    }
    true
}

/// `multi_match`: the same analysis per field, combined across fields.
///
/// With `tie_breaker` set the fields compete through a dis-max (best field wins,
/// the rest contribute `tie_breaker * score`). Without it they are plain `should`
/// clauses, so the scores add up.
pub(crate) fn compile_multi_match(
    ctx: &QueryCtx,
    fields: &[FieldBoost],
    text: &str,
    operator: Option<&str>,
    fuzziness: Option<&Fuzziness>,
    tie_breaker: Option<f32>,
) -> Result<Box<dyn TQuery>> {
    if fields.is_empty() {
        return Err(WagonError::Query(
            "multi_match needs at least one field".into(),
        ));
    }
    let fields = expand_patterns(ctx, fields)?;
    let mut per_field: Vec<Box<dyn TQuery>> = Vec::with_capacity(fields.len());
    for fb in &fields {
        let boost = if (fb.boost - 1.0).abs() < f32::EPSILON {
            None
        } else {
            Some(fb.boost)
        };
        per_field.push(compile_match(
            ctx, &fb.field, text, operator, fuzziness, boost,
        )?);
    }
    if per_field.len() == 1 {
        return Ok(per_field.pop().expect("length checked"));
    }
    match tie_breaker {
        Some(tb) => {
            if !(0.0..=1.0).contains(&tb) {
                return Err(WagonError::Query(format!(
                    "tie_breaker must be between 0 and 1, got {tb}"
                )));
            }
            Ok(Box::new(DisjunctionMaxQuery::with_tie_breaker(
                per_field, tb,
            )))
        }
        None => Ok(Box::new(BooleanQuery::union(per_field))),
    }
}

/// `phrase`, with slop. Requires a field indexed with positions.
pub(crate) fn compile_phrase(
    ctx: &QueryCtx,
    field_name: &str,
    text: &str,
    slop: u32,
    boost: Option<f32>,
) -> Result<Box<dyn TQuery>> {
    let (field, def) = ctx.resolve(field_name)?;
    let tokens = analyze_with(ctx, def, text, Expand::Never)?;
    let query: Box<dyn TQuery> = match tokens.len() {
        0 => Box::new(EmptyQuery),
        // A one-token phrase is just a term; Tantivy's PhraseQuery requires two.
        1 => Box::new(TermQuery::new(
            Term::from_field_text(field, &tokens[0].text),
            IndexRecordOption::WithFreqs,
        )),
        _ => {
            require_positions(def, field_name, "phrase")?;
            let terms: Vec<(usize, Term)> = tokens
                .iter()
                .map(|t| (t.position, Term::from_field_text(field, &t.text)))
                .collect();
            if slop > 0 {
                // Tantivy's sloppy path lets one occurrence of a repeated term
                // fill two slots of the phrase, and does not charge a
                // transposition. Ours enforces the span itself. An exact phrase
                // still goes to Tantivy, which is correct there and faster.
                Box::new(crate::sloppy_phrase::SloppyPhraseQuery::new(terms, slop))
            } else {
                Box::new(PhraseQuery::new_with_offset_and_slop(terms, slop))
            }
        }
    };
    Ok(apply_boost(query, boost))
}

/// `phrase_prefix`: every token must match in order, and the last one matches as
/// a prefix. This is the search-as-you-type shape.
///
/// There are two implementations, picked by what the index actually holds:
///
/// * A field declared `search_as_you_type: true` has `._2gram`, `._3gram` and
///   `._prefix` subfields, and is matched through those — see
///   [`sayt_phrase_prefix`].
/// * Any other text field is matched with Tantivy 0.26's native
///   [`PhrasePrefixQuery`], which needs term positions. That is exact and needs
///   no extra index, so it is preferred where it is available.
pub(crate) fn compile_phrase_prefix(
    ctx: &QueryCtx,
    field_name: &str,
    text: &str,
    boost: Option<f32>,
) -> Result<Box<dyn TQuery>> {
    let mapped = ctx.mapped(field_name)?;
    if !mapped.def.indexed {
        return Err(WagonError::Query(format!(
            "field {field_name} is not indexed and cannot be searched"
        )));
    }
    let tokens = analyze(ctx, &mapped.def, text)?;
    if tokens.is_empty() {
        return Ok(Box::new(EmptyQuery));
    }
    let query = if mapped.is_sayt() {
        sayt_phrase_prefix(mapped, &tokens)?
    } else {
        if tokens.len() > 1 {
            require_positions(&mapped.def, field_name, "phrase_prefix")?;
        }
        let terms: Vec<(usize, Term)> = tokens
            .iter()
            .map(|t| (t.position, Term::from_field_text(mapped.field, &t.text)))
            .collect();
        Box::new(PhrasePrefixQuery::new_with_offset(terms)) as Box<dyn TQuery>
    };
    Ok(apply_boost(query, boost))
}

/// Phrase-prefix over the search-as-you-type subfields.
///
/// The shingle analyzers emit **nothing** when a value has fewer tokens than the
/// shingle size, so a two-word query against `._3gram` matches nothing: the
/// routing below is not an optimisation, it is a correctness requirement.
///
/// The query's *complete* tokens — everything but the last, which the user may
/// still be typing — carry the adjacency constraint, and are routed by how many
/// of them there are:
///
/// | complete tokens | field    | terms                                  |
/// |-----------------|----------|----------------------------------------|
/// | 0               | –        | none; the single token is the prefix   |
/// | 1               | the root | that token                             |
/// | 2               | `._2gram`| one shingle, `"a b"`                   |
/// | n ≥ 3           | `._3gram`| every consecutive triple, all required |
///
/// Shingle terms are joined with `wagon_analysis::SHINGLE_SEPARATOR`, the same
/// constant the indexing side uses.
///
/// The last token is then matched against `._prefix`. That subfield holds edge
/// n-grams only up to `wagon_analysis::PREFIX_MAX_GRAM` characters, so a longer
/// final token is matched as a prefix regex against the root field instead — it
/// would never be found in `._prefix`.
///
/// As in other engines, the final token's adjacency to the complete part is not
/// enforced: a half-typed word has no shingle to sit in.
fn sayt_phrase_prefix(mapped: &MappedField, tokens: &[AnalyzedToken]) -> Result<Box<dyn TQuery>> {
    let separator = wagon_analysis::SHINGLE_SEPARATOR;
    let (last, complete) = tokens.split_last().expect("non-empty");
    let mut clauses: Vec<(Occur, Box<dyn TQuery>)> = Vec::with_capacity(complete.len() + 1);

    let join = |window: &[AnalyzedToken]| {
        window
            .iter()
            .map(|t| t.text.as_str())
            .collect::<Vec<_>>()
            .join(separator)
    };
    let shingle = |sub: SubField, text: String| -> Result<Box<dyn TQuery>> {
        let field = mapped.subfield(sub).ok_or_else(|| {
            WagonError::Query(format!(
                "field {} has no {sub:?} subfield; declare search_as_you_type: true",
                mapped.name
            ))
        })?;
        Ok(Box::new(TermQuery::new(
            Term::from_field_text(field, &text),
            IndexRecordOption::WithFreqs,
        )))
    };

    match complete.len() {
        0 => {}
        1 => clauses.push((
            Occur::Must,
            Box::new(TermQuery::new(
                Term::from_field_text(mapped.field, &complete[0].text),
                IndexRecordOption::WithFreqs,
            )),
        )),
        2 => clauses.push((Occur::Must, shingle(SubField::Gram2, join(complete))?)),
        _ => {
            for window in complete.windows(3) {
                clauses.push((Occur::Must, shingle(SubField::Gram3, join(window))?));
            }
        }
    }

    let prefix_clause: Box<dyn TQuery> =
        if last.text.chars().count() <= wagon_analysis::PREFIX_MAX_GRAM {
            shingle(SubField::Prefix, last.text.clone())?
        } else {
            let pattern = prefix_to_regex(&last.text)?;
            Box::new(
                tantivy::query::RegexQuery::from_pattern(&pattern, mapped.field)
                    .map_err(|e| WagonError::Query(format!("bad prefix {:?}: {e}", last.text)))?,
            )
        };
    clauses.push((Occur::Must, prefix_clause));

    Ok(Box::new(BooleanQuery::new(clauses)))
}

fn require_positions(def: &FieldDef, field_name: &str, what: &str) -> Result<()> {
    if has_positions(def) {
        Ok(())
    } else {
        Err(WagonError::Query(format!(
            "{what} needs term positions; field {field_name} is not indexed with positions"
        )))
    }
}

pub(crate) fn apply_boost(query: Box<dyn TQuery>, boost: Option<f32>) -> Box<dyn TQuery> {
    match boost {
        Some(b) if (b - 1.0).abs() > f32::EPSILON => Box::new(BoostQuery::new(query, b)),
        _ => query,
    }
}
