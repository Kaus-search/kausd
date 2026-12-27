//! End-to-end: a realistic feed-ranking expression against a mock context with
//! known values, asserting the exact number it produces.

mod common;

use common::{close, MockCtx};
use wagon_core::Value;
use wagon_expr::{Bindings, Expr};

const DAY_MS: i64 = 86_400_000;
const NOW: i64 = 1_700_000_000_000;

/// Engagement, recency and a promotion bump, the way a feed actually ranks:
///
/// * the BM25 score, scaled by a request parameter;
/// * a saturating engagement term over a live counter;
/// * a log-scaled comment count;
/// * a recency bonus computed from `now()` and a date field;
/// * a ternary penalty for anything not promoted.
const RANKING: &str = r#"
    score() * coalesce(param("boost"), 1.0)
      + 3.0 * saturation(counter("likes"), 50.0)
      + 2.0 * log_feature(counter("comments"), 1.0)
      + (now() - field("published_at") < 86400000 ? 1.5 : 0.0)
      - (field("is_promoted") ? 0.0 : 0.25)
"#;

/// The same arithmetic, written out by hand in the same association order.
fn reference(
    score: f64,
    boost: f64,
    likes: f64,
    comments: f64,
    fresh: bool,
    promoted: bool,
) -> f64 {
    let mut v = score * boost;
    v += 3.0 * (likes / (likes + 50.0));
    v += 2.0 * (1.0 + comments).ln();
    v += if fresh { 1.5 } else { 0.0 };
    v -= if promoted { 0.0 } else { 0.25 };
    v
}

fn fresh_doc() -> MockCtx {
    MockCtx::new()
        .score(2.5)
        .now(NOW)
        .param("boost", Value::F64(1.2))
        .counter("likes", Value::I64(150))
        .counter("comments", Value::I64(9))
        .field("published_at", Value::Date(NOW - 3_600_000)) // an hour ago
        .field("is_promoted", Value::Bool(false))
}

#[test]
fn feed_ranking_produces_the_expected_number() {
    let expr = Expr::compile(RANKING).expect("the ranking expression compiles");
    let got = expr.eval_score(&fresh_doc());

    // 2.5 * 1.2            = 3.0
    // 3 * (150 / 200)      = 2.25
    // 2 * ln(10)           = 4.605170185988092
    // recency bonus        = 1.5
    // not promoted         = -0.25
    //                      = 11.105170185988092
    close(got, reference(2.5, 1.2, 150.0, 9.0, true, false));
    assert!(
        (got - 11.105_170_185_988_092).abs() < 1e-9,
        "got {got}, want 11.105170185988092"
    );
}

#[test]
fn an_older_document_loses_exactly_the_recency_bonus() {
    let expr = Expr::compile(RANKING).unwrap();
    let fresh = fresh_doc();
    let stale = fresh_doc().field("published_at", Value::Date(NOW - 3 * DAY_MS));
    let (a, b) = (expr.eval_score(&fresh), expr.eval_score(&stale));
    close(a - b, 1.5);
    close(b, reference(2.5, 1.2, 150.0, 9.0, false, false));
}

#[test]
fn a_promoted_document_keeps_the_quarter_point() {
    let expr = Expr::compile(RANKING).unwrap();
    let promoted = fresh_doc().field("is_promoted", Value::Bool(true));
    close(
        expr.eval_score(&promoted),
        reference(2.5, 1.2, 150.0, 9.0, true, true),
    );
}

#[test]
fn a_document_with_no_counters_and_no_date_still_scores() {
    // Everything but the BM25 score is missing. Null propagates through the
    // engagement terms, the recency comparison is false, and the result is
    // still a usable number rather than an error or a NaN.
    let bare = MockCtx::new().score(2.5).now(NOW);
    let expr = Expr::compile(RANKING).unwrap();
    let got = expr.eval_score(&bare);
    // score() * coalesce(null, 1.0) = 2.5; both engagement terms are null, so
    // the sum is null; the recency term is 0.0 and the penalty 0.25 — and
    // null + 0.0 - 0.25 is null, which eval_score reports as 0.0.
    assert_eq!(expr.eval(&bare).unwrap(), Value::Null);
    assert_eq!(got, 0.0);

    // Written defensively with coalesce, the same document scores properly.
    let defensive = Expr::compile(
        r#"
        score() * coalesce(param("boost"), 1.0)
          + 3.0 * saturation(coalesce(counter("likes"), 0), 50.0)
          + 2.0 * log_feature(coalesce(counter("comments"), 0), 1.0)
          + (now() - coalesce(field("published_at"), 0) < 86400000 ? 1.5 : 0.0)
          - (field("is_promoted") ? 0.0 : 0.25)
    "#,
    )
    .unwrap();
    close(
        defensive.eval_score(&bare),
        reference(2.5, 1.0, 0.0, 0.0, false, false),
    );
}

#[test]
fn ranking_orders_documents_the_way_the_formula_says() {
    let expr = Expr::compile(RANKING).unwrap();
    let viral = fresh_doc().counter("likes", Value::I64(5_000));
    let quiet = fresh_doc().counter("likes", Value::I64(1));
    let mut docs = [
        ("quiet", expr.eval_score(&quiet)),
        ("viral", expr.eval_score(&viral)),
        ("base", expr.eval_score(&fresh_doc())),
    ];
    docs.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap());
    assert_eq!(docs.map(|d| d.0), ["viral", "base", "quiet"]);
    // Saturation means 5000 likes is worth less than 3 points, not 100.
    assert!(expr.eval_score(&viral) < expr.eval_score(&fresh_doc()) + 1.0);
}

#[test]
fn a_filter_expression_runs_over_the_same_context() {
    let filter = Expr::compile(
        r#"field("lang") == "en" && counter("likes") >= 100 && !contains(field("tags"), "nsfw")"#,
    )
    .unwrap();
    let doc = fresh_doc().field("lang", Value::Str("en".into())).field(
        "tags",
        Value::Arr(vec![Value::Str("news".into()), Value::Str("tech".into())]),
    );
    assert!(filter.eval_bool(&doc));
    assert!(!filter.eval_bool(&doc.clone().field("lang", Value::Str("de".into()))));
    assert!(!filter.eval_bool(&doc.clone().counter("likes", Value::I64(3))));
    assert!(!filter.eval_bool(
        &doc.clone()
            .field("tags", Value::Arr(vec![Value::Str("nsfw".into())]))
    ));
    // A document missing `lang` entirely is excluded, not matched.
    let mut bare = doc.clone();
    bare.fields.remove("lang");
    assert!(!filter.eval_bool(&bare));
}

#[test]
fn bare_identifiers_and_bindings_rank_identically() {
    let bound = Bindings::new()
        .counters(["likes", "comments"])
        .fields(["published_at", "is_promoted"])
        .params(["boost"]);
    let sugared = r#"
        score() * coalesce(boost, 1.0)
          + 3.0 * saturation(likes, 50.0)
          + 2.0 * log_feature(comments, 1.0)
          + (now() - published_at < 86400000 ? 1.5 : 0.0)
          - (is_promoted ? 0.0 : 0.25)
    "#;
    let explicit = Expr::compile(RANKING).unwrap();
    let dynamic = Expr::compile(sugared).unwrap();
    let compiled = Expr::compile_with(sugared, &bound).unwrap();
    let doc = fresh_doc();
    close(dynamic.eval_score(&doc), explicit.eval_score(&doc));
    close(compiled.eval_score(&doc), explicit.eval_score(&doc));
}
