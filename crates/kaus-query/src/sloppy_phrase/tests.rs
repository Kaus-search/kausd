use super::*;

/// `"alpha beta"` -- two distinct terms at offsets 0 and 1.
fn two_distinct(alpha: &[u32], beta: &[u32], slop: u32) -> Option<f32> {
    sloppy_freq(&[(0, alpha), (1, beta)], &[], slop).map(|f| f.0)
}

/// `"aa aa"` -- one term filling both slots, so they must stay distinct.
fn two_same(positions: &[u32], slop: u32) -> Option<f32> {
    sloppy_freq(&[(0, positions), (1, positions)], &[vec![0, 1]], slop).map(|f| f.0)
}

#[test]
fn an_exact_phrase_matches_at_every_slop() {
    for slop in 0..4 {
        assert!(two_distinct(&[0], &[1], slop).is_some(), "slop {slop}");
    }
}

#[test]
fn a_gap_costs_one_unit_of_slop_each() {
    // "alpha x beta" needs 1, "alpha x y beta" needs 2, and so on.
    assert_eq!(two_distinct(&[0], &[2], 0), None);
    assert!(two_distinct(&[0], &[2], 1).is_some());
    assert_eq!(two_distinct(&[0], &[3], 1), None);
    assert!(two_distinct(&[0], &[3], 2).is_some());
    assert_eq!(two_distinct(&[0], &[4], 2), None);
    assert!(two_distinct(&[0], &[4], 3).is_some());
}

#[test]
fn a_transposition_costs_two() {
    // "beta alpha": beta at 0, alpha at 1. Lucene charges two, so slop 1 misses.
    assert_eq!(two_distinct(&[1], &[0], 0), None);
    assert_eq!(two_distinct(&[1], &[0], 1), None);
    assert!(two_distinct(&[1], &[0], 2).is_some());
}

// ------------------------------------------------------------- the two bugs ---

#[test]
fn issue_1_a_repeated_term_honours_slop() {
    // The corpus from the bug report: "aa aa", "aa x aa", "aa x y aa",
    // "aa x y z aa". Slop 1 must reach a gap of one and stop.
    let d0: &[u32] = &[0, 1];
    let d1: &[u32] = &[0, 2];
    let d2: &[u32] = &[0, 3];
    let d3: &[u32] = &[0, 4];

    assert!(two_same(d0, 0).is_some(), "exact must match at slop 0");
    assert_eq!(two_same(d1, 0), None);

    assert!(two_same(d0, 1).is_some());
    assert!(two_same(d1, 1).is_some(), "gap of one is within slop 1");
    assert_eq!(two_same(d2, 1), None, "gap of two is not");
    assert_eq!(two_same(d3, 1), None, "and nor is a gap of three");

    assert!(two_same(d2, 2).is_some());
    assert_eq!(two_same(d3, 2), None);
    assert!(two_same(d3, 3).is_some());
}

#[test]
fn issue_1_one_occurrence_cannot_fill_both_slots() {
    // The fault itself: a document holding `aa` exactly once must never match
    // `"aa aa"`, at any slop. This is what the old scorer got wrong.
    for slop in 0..10 {
        assert_eq!(two_same(&[0], slop), None, "slop {slop}");
        assert_eq!(two_same(&[7], slop), None, "slop {slop}");
    }
}

#[test]
fn issue_2_a_transposition_scores_below_a_gap_of_one() {
    // Frequencies, before BM25: closer arrangements must score higher.
    let exact = two_distinct(&[0], &[1], 3).unwrap();
    let gap1 = two_distinct(&[0], &[2], 3).unwrap();
    let gap2 = two_distinct(&[0], &[3], 3).unwrap();
    let transposed = two_distinct(&[1], &[0], 3).unwrap();

    assert!(exact > gap1, "exact {exact} vs gap1 {gap1}");
    assert!(gap1 > transposed, "gap1 {gap1} vs transposed {transposed}");
    // Lucene charges a transposition the same two units as a gap of two, so these
    // tie on frequency; the documents' lengths separate them afterwards.
    assert_eq!(transposed, gap2);
    assert_eq!(exact, 1.0, "an exact phrase has distance zero");
    assert_eq!(gap1, 0.5);
}

// ------------------------------------------------------------ general shape ---

#[test]
fn frequency_accumulates_once_per_starting_position() {
    // "alpha beta" twice over, exactly: two occurrences, each perfect.
    let freq = two_distinct(&[0, 10], &[1, 11], 1).unwrap();
    assert_eq!(freq, 2.0);
}

#[test]
fn a_looser_occurrence_contributes_less_than_a_tight_one() {
    let tight = two_distinct(&[0], &[1], 3).unwrap();
    let loose = two_distinct(&[0], &[4], 3).unwrap();
    assert!(tight > loose);
    assert_eq!(loose, 0.25, "a spread of three scores 1/(1+3)");
}

#[test]
fn a_missing_term_never_matches() {
    assert_eq!(two_distinct(&[], &[1], 5), None);
    assert_eq!(two_distinct(&[0], &[], 5), None);
}

#[test]
fn three_terms_share_one_budget() {
    // "a b c" with a gap before `c` only: one unit spent in total.
    let a: &[u32] = &[0];
    let b: &[u32] = &[1];
    let c: &[u32] = &[3];
    let slots = [(0u32, a), (1, b), (2, c)];
    assert_eq!(sloppy_freq(&slots, &[], 0), None);
    assert!(sloppy_freq(&slots, &[], 1).is_some());
}

#[test]
fn three_terms_with_a_repeat_stay_distinct() {
    // "aa b aa": the two `aa` slots must take different occurrences.
    let aa: &[u32] = &[0, 2];
    let b: &[u32] = &[1];
    let slots = [(0u32, aa), (1, b), (2, aa)];
    let groups = vec![vec![0usize, 2]];
    assert!(sloppy_freq(&slots, &groups, 0).is_some());

    // Only one `aa`, so there is no way to fill both slots.
    let one: &[u32] = &[0];
    let slots = [(0u32, one), (1, b), (2, one)];
    for slop in 0..6 {
        assert_eq!(sloppy_freq(&slots, &groups, slop), None, "slop {slop}");
    }
}

#[test]
fn slots_holding_different_terms_may_share_a_position() {
    // A synonym filter puts two terms at one position; that must still match.
    assert!(two_distinct(&[0], &[0], 1).is_some());
}

#[test]
fn same_term_groups_only_keeps_repeats() {
    use tantivy::schema::{Schema, TEXT};
    let mut builder = Schema::builder();
    let f = builder.add_text_field("t", TEXT);
    let _ = builder.build();
    let aa = Term::from_field_text(f, "aa");
    let bb = Term::from_field_text(f, "bb");

    let terms = vec![(0, aa.clone()), (1, bb.clone())];
    assert!(same_term_groups(&terms).is_empty(), "no repeats, no groups");

    let terms = vec![(0, aa.clone()), (1, aa.clone())];
    assert_eq!(same_term_groups(&terms), vec![vec![0, 1]]);

    let terms = vec![(0, aa.clone()), (1, bb), (2, aa)];
    assert_eq!(same_term_groups(&terms), vec![vec![0, 2]]);
}
