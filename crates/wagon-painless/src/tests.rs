use super::compile_to_expr;

fn ok(src: &str) -> String {
    compile_to_expr(src).unwrap_or_else(|e| panic!("{src:?} should compile: {e}"))
}

fn refused(src: &str) -> String {
    match compile_to_expr(src) {
        Ok(expr) => panic!("{src:?} should have been refused, compiled to {expr}"),
        Err(e) => e.to_string(),
    }
}

#[test]
fn a_bare_expression_is_the_value() {
    assert_eq!(ok("_score * 2"), "score() * 2");
}

#[test]
fn a_return_is_the_value() {
    assert_eq!(ok("return _score * 2;"), "score() * 2");
}

#[test]
fn doc_access_becomes_a_field_read() {
    assert_eq!(ok("return doc['likes'].value;"), "field(\"likes\")");
    assert_eq!(ok("return doc[\"likes\"].value;"), "field(\"likes\")");
}

#[test]
fn doc_emptiness_and_size_have_their_own_spellings() {
    assert_eq!(ok("return doc['tags'].size();"), "size(field(\"tags\"))");
    assert_eq!(
        ok("return doc['tags'].empty ? 0 : 1;"),
        "(size(field(\"tags\")) == 0) ? 0 : 1"
    );
}

#[test]
fn params_and_source_are_distinguished() {
    assert_eq!(ok("return params.weight;"), "param(\"weight\")");
    assert_eq!(ok("return params['weight'];"), "param(\"weight\")");
    assert_eq!(ok("return params._source.views;"), "field(\"views\")");
}

#[test]
fn math_maps_to_the_wagon_functions() {
    assert_eq!(
        ok("return Math.sqrt(doc['n'].value);"),
        "sqrt(field(\"n\"))"
    );
    // Painless `Math.log` is the natural logarithm, which Wagon spells `ln`.
    assert_eq!(ok("return Math.log(doc['n'].value);"), "ln(field(\"n\"))");
    assert_eq!(
        ok("return Math.log10(doc['n'].value);"),
        "log10(field(\"n\"))"
    );
}

#[test]
fn an_unknown_math_function_is_refused_by_name() {
    let msg = refused("return Math.atan(doc['n'].value);");
    assert!(msg.contains("Math.atan"), "{msg}");
    assert!(
        msg.contains("sqrt"),
        "the message should list what is available: {msg}"
    );
}

#[test]
fn now_has_two_spellings() {
    assert_eq!(ok("return new Date().getTime();"), "now()");
    assert_eq!(ok("return System.currentTimeMillis();"), "now()");
}

#[test]
fn a_declaration_is_substituted_into_what_follows() {
    assert_eq!(
        ok("double n = doc['likes'].value; return n * 2;"),
        "(field(\"likes\")) * 2"
    );
}

/// The whole reason substitution is parenthesised.
#[test]
fn a_substituted_sum_keeps_its_grouping() {
    // Without the parentheses this would fold to `a + b * 2`, a different number.
    assert_eq!(
        ok("double s = doc['a'].value + doc['b'].value; return s * 2;"),
        "(field(\"a\") + field(\"b\")) * 2"
    );
}

#[test]
fn declarations_chain() {
    assert_eq!(
        ok("double a = doc['x'].value; double b = a + 1; return b * 2;"),
        "((field(\"x\")) + 1) * 2"
    );
}

#[test]
fn every_declaration_type_is_accepted() {
    for ty in [
        "def", "double", "float", "long", "int", "String", "boolean", "var",
    ] {
        let src = format!("{ty} v = doc['n'].value; return v;");
        assert_eq!(ok(&src), "(field(\"n\"))", "failed for {ty}");
    }
}

#[test]
fn an_if_whose_branches_both_return_becomes_a_ternary() {
    let out = ok("if (doc['n'].value > 10) { return 1; } else { return 2; }");
    assert_eq!(out, "((field(\"n\") > 10) ? (1) : (2))");
}

#[test]
fn an_if_that_only_assigns_merges_into_a_ternary_binding() {
    let out = ok(
        "double f; if (doc['n'].value > 10) { f = 1; } else { f = 2; } return f * doc['n'].value;",
    );
    // `f` becomes a ternary over the two assigned values.
    assert!(out.contains('?'), "{out}");
    assert!(out.contains("field(\"n\") > 10"), "{out}");
    assert!(out.ends_with("* field(\"n\")"), "{out}");
}

#[test]
fn an_if_without_an_else_keeps_the_outer_value() {
    let out = ok("double f = 1; if (doc['n'].value > 10) { f = 5; } return f;");
    assert!(
        out.contains("(1)"),
        "the else path keeps the outer value: {out}"
    );
    assert!(out.contains("(5)"), "{out}");
}

#[test]
fn else_if_chains() {
    let out = ok("if (doc['n'].value > 100) { return 3; } \
         else if (doc['n'].value > 10) { return 2; } \
         else { return 1; }");
    assert_eq!(
        out.matches('?').count(),
        2,
        "two conditions, two ternaries: {out}"
    );
}

#[test]
fn a_branch_that_returns_while_the_other_does_not_is_refused() {
    let msg = refused("if (doc['n'].value > 1) { return 2; } double x = 3; return x;");
    assert!(msg.contains("both branches"), "{msg}");
}

#[test]
fn a_loop_is_refused_by_name() {
    let msg = refused("double t = 0; for (int i = 0; i < 10; i++) { t = t + i; } return t;");
    assert!(msg.contains("`for`"), "{msg}");
    assert!(
        msg.contains("one expression"),
        "the message should say why: {msg}"
    );
}

#[test]
fn while_and_try_are_refused_too() {
    assert!(refused("while (true) { return 1; }").contains("`while`"));
    assert!(refused("try { return 1; } catch (Exception e) { return 0; }").contains("`try`"));
}

#[test]
fn compound_assignment_is_written_out_rather_than_misread() {
    // `x += 1` read as `x = 1` would be a silently wrong score, so the
    // expansion is explicit. Refusing it outright helped nobody: it is ordinary
    // in real scoring scripts, and each statement here rebinds a name anyway.
    assert_eq!(ok("double x = 1; x += 2; return x;"), "((1) + (2))");
    assert_eq!(ok("double x = 2; x *= 3; return x;"), "((2) * (3))");
    // The right-hand side keeps its grouping: `x *= a + b` is `x * (a + b)`.
    assert_eq!(ok("double x = 2; x *= 3 + 4; return x;"), "((2) * (3 + 4))");
    // But only a plain variable can be assigned to.
    let msg = refused("doc['a'].value += 1; return 1;");
    assert!(msg.contains("plain variable"), "{msg}");
}

#[test]
fn an_undefined_name_is_refused() {
    let msg = refused("return mystery * 2;");
    assert!(msg.contains("mystery"), "{msg}");
    assert!(
        msg.contains("doc["),
        "the message should say what is available: {msg}"
    );
}

#[test]
fn a_script_that_never_returns_is_refused() {
    let msg = refused("double x = 1;");
    assert!(msg.contains("never returns"), "{msg}");
}

#[test]
fn statements_after_a_return_are_refused() {
    let msg = refused("return 1; double x = 2;");
    assert!(msg.contains("after a `return`"), "{msg}");
}

#[test]
fn comments_are_ignored() {
    assert_eq!(ok("// the score\nreturn _score; /* trailing */"), "score()");
}

#[test]
fn a_comparison_is_not_mistaken_for_an_assignment() {
    assert_eq!(
        ok("return doc['n'].value == 1 ? 2 : 3;"),
        "field(\"n\") == 1 ? 2 : 3"
    );
    assert_eq!(
        ok("return doc['n'].value >= 1 ? 2 : 3;"),
        "field(\"n\") >= 1 ? 2 : 3"
    );
    assert_eq!(
        ok("return doc['n'].value != 1 ? 2 : 3;"),
        "field(\"n\") != 1 ? 2 : 3"
    );
}

/// The shape real recency-decay scoring scripts take.
#[test]
fn a_recency_decay_script_compiles_whole() {
    let out = ok("double now = new Date().getTime(); \
         double age = (now - doc['created'].value) / (1000 * 60 * 60); \
         int half = age > 24 ? 10 : 30; \
         double base = Math.sqrt(doc['likes'].value + 1); \
         return base * Math.exp(-age / half);");
    assert!(out.contains("now()"), "{out}");
    assert!(out.contains("field(\"created\")"), "{out}");
    assert!(out.contains("sqrt("), "{out}");
    assert!(out.contains("exp("), "{out}");
    // Nothing of the Painless spelling should survive.
    assert!(!out.contains("doc["), "{out}");
    assert!(!out.contains("Math."), "{out}");
}

#[test]
fn boolean_operators_pass_through() {
    let out = ok("return (doc['a'].value > 1 && doc['b'].value < 2) ? 1 : 0;");
    assert_eq!(out, "(field(\"a\") > 1 && field(\"b\") < 2) ? 1 : 0");
}

#[test]
fn a_string_literal_survives() {
    let out = ok("return doc['a'].value == \"x\" ? 1 : 0;");
    assert!(out.contains("\"x\""), "{out}");
}

#[test]
fn an_unbraced_branch_works() {
    assert_eq!(
        ok("if (doc['n'].value > 1) return 2; else return 3;"),
        "((field(\"n\") > 1) ? (2) : (3))"
    );
}
