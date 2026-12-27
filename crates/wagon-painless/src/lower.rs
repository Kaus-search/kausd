//! Folding Painless statements into one Wagon expression.
//!
//! Each declaration is a name bound to an expression; each later use of that name
//! is replaced by what it was bound to. An `if` whose branches both return becomes
//! a ternary. What comes out is a single expression that means what the script
//! meant, which is what `wagon-expr` compiles.
//!
//! Substitution is textual, so every substituted value is wrapped in parentheses.
//! Without that, `double half = a + b; return half * 2;` would fold to
//! `a + b * 2`, which is a different number -- and one nobody would notice,
//! because it is still a number.

use crate::parse::Stmt;
use crate::{err, Bindings};
use wagon_core::Result;

pub(crate) fn lower(statements: &[Stmt]) -> Result<String> {
    let mut bindings = Bindings::new();
    let expr = lower_block(statements, &mut bindings)?;
    expr.ok_or_else(|| {
        err(
            "the script never returns a value. A scoring script must end in a \
             `return`, or in a bare expression",
        )
    })
}

fn lower_block(statements: &[Stmt], bindings: &mut Bindings) -> Result<Option<String>> {
    for (i, stmt) in statements.iter().enumerate() {
        match stmt {
            Stmt::Assign { name, expr } => {
                let value = rewrite(expr, bindings)?;
                // Parenthesised, because this is textual substitution and the
                // surrounding operators must not reach inside it.
                bindings.insert(name.clone(), format!("({value})"));
            }
            Stmt::Return(expr) => {
                if i + 1 < statements.len() {
                    // Everything after a return is dead. Saying so is better than
                    // compiling a script whose author believed it ran.
                    return Err(err(
                        "there are statements after a `return`, which can never run",
                    ));
                }
                return Ok(Some(rewrite(expr, bindings)?));
            }
            Stmt::If {
                cond,
                then,
                otherwise,
            } => {
                let c = rewrite(cond, bindings)?;
                let mut then_bindings = bindings.clone();
                let then_value = lower_block(then, &mut then_bindings)?;
                let mut else_bindings = bindings.clone();
                let else_value = lower_block(otherwise, &mut else_bindings)?;

                match (then_value, else_value) {
                    // Both branches return: a ternary, and the script ends here.
                    (Some(t), Some(e)) => return Ok(Some(format!("(({c}) ? ({t}) : ({e}))"))),
                    // Only one branch returns. The other falls through to whatever
                    // comes next, which a single expression cannot express.
                    (Some(_), None) | (None, Some(_)) => {
                        return Err(err(
                            "one branch of an `if` returns and the other does not. \
                             Wagon compiles the script to one expression, so both \
                             branches must produce a value: give the other branch a \
                             `return` as well",
                        ))
                    }
                    // Neither returns: the branches only assign. Each name they
                    // both set becomes a ternary over the two values.
                    (None, None) => {
                        merge_branches(&c, bindings, &then_bindings, &else_bindings)?;
                    }
                }
            }
        }
    }
    Ok(None)
}

/// Fold the assignments two branches made back into one set of bindings.
///
/// A name set in both branches becomes a ternary. A name set in only one keeps
/// its outer value in the other, which is what the script means -- and a name
/// *introduced* in only one branch cannot be used afterwards, so it is dropped
/// rather than leaked with a value that is only sometimes defined.
fn merge_branches(
    cond: &str,
    outer: &mut Bindings,
    then: &Bindings,
    otherwise: &Bindings,
) -> Result<()> {
    let mut names: Vec<&String> = then.keys().chain(otherwise.keys()).collect();
    names.sort();
    names.dedup();
    for name in names {
        let t = then.get(name);
        let e = otherwise.get(name);
        let before = outer.get(name).cloned();
        let (t, e) = match (t, e, &before) {
            (Some(t), Some(e), _) if t == e => {
                outer.insert(name.clone(), t.clone());
                continue;
            }
            (Some(t), Some(e), _) => (t.clone(), e.clone()),
            (Some(t), None, Some(b)) => (t.clone(), b.clone()),
            (None, Some(e), Some(b)) => (b.clone(), e.clone()),
            // Introduced inside one branch only: out of scope afterwards.
            (Some(_), None, None) | (None, Some(_), None) => continue,
            (None, None, _) => continue,
        };
        outer.insert(name.clone(), format!("(({cond}) ? {t} : {e})"));
    }
    Ok(())
}

/// Rewrite one Painless expression into Wagon syntax.
fn rewrite(src: &str, bindings: &Bindings) -> Result<String> {
    let mut out = String::with_capacity(src.len());
    let b = src.as_bytes();
    let mut i = 0;

    while i < b.len() {
        let c = b[i];

        // String literals pass through untouched.
        if c == b'"' || c == b'\'' {
            let quote = c;
            out.push('"');
            i += 1;
            while i < b.len() && b[i] != quote {
                if b[i] == b'\\' && i + 1 < b.len() {
                    out.push(b[i] as char);
                    out.push(b[i + 1] as char);
                    i += 2;
                    continue;
                }
                out.push(b[i] as char);
                i += 1;
            }
            out.push('"');
            i += 1;
            continue;
        }

        if !(c.is_ascii_alphabetic() || c == b'_') {
            out.push(c as char);
            i += 1;
            continue;
        }

        // An identifier, possibly the start of a longer access path.
        let start = i;
        while i < b.len() && (b[i].is_ascii_alphanumeric() || b[i] == b'_') {
            i += 1;
        }
        let word = &src[start..i];
        let rest = &src[i..];

        match word {
            "doc" => {
                let (expr, consumed) = doc_access(rest)?;
                out.push_str(&expr);
                i += consumed;
            }
            "params" => {
                let (expr, consumed) = params_access(rest)?;
                out.push_str(&expr);
                i += consumed;
            }
            "Math" => {
                let (expr, consumed) = math_call(rest)?;
                out.push_str(&expr);
                i += consumed;
            }
            "_score" => out.push_str("score()"),
            "new" => {
                // `new Date().getTime()` is the idiom for "now".
                let trimmed = rest.trim_start();
                let skipped = rest.len() - trimmed.len();
                if let Some(after) = trimmed.strip_prefix("Date().getTime()") {
                    out.push_str("now()");
                    i += skipped + (trimmed.len() - after.len());
                } else {
                    return Err(err(format!(
                        "`new` is only supported as `new Date().getTime()`, found \
                         {:?}",
                        preview(trimmed)
                    )));
                }
            }
            "System" => {
                let trimmed = rest.trim_start();
                if let Some(after) = trimmed.strip_prefix(".currentTimeMillis()") {
                    out.push_str("now()");
                    i += (rest.len() - trimmed.len()) + (trimmed.len() - after.len());
                } else {
                    return Err(err(
                        "`System` is only supported as `System.currentTimeMillis()`",
                    ));
                }
            }
            "true" | "false" | "null" => out.push_str(word),
            "Double" | "Long" | "Integer" | "Float" => {
                return Err(err(format!(
                    "`{word}` boxing and its methods are not supported; Wagon numbers \
                     are all floating point"
                )))
            }
            _ => {
                if let Some(value) = bindings.get(word) {
                    out.push_str(value);
                } else if rest.trim_start().starts_with('(') {
                    // An unbound name used as a function: pass it through and let
                    // wagon-expr say whether it exists, since it knows the list.
                    out.push_str(word);
                } else {
                    return Err(err(format!(
                        "`{word}` is not defined. Painless scripts reach Wagon with \
                         `doc['field']`, `params.name` and `_score`; a bare name must \
                         be a variable the script declared earlier"
                    )));
                }
            }
        }
    }
    Ok(out)
}

fn preview(s: &str) -> String {
    s.chars().take(40).collect()
}

/// `doc['f'].value`, `doc['f'].size()`, `doc['f'].empty`, `doc['f'].length`.
fn doc_access(rest: &str) -> Result<(String, usize)> {
    let trimmed = rest.trim_start();
    let lead = rest.len() - trimmed.len();
    let open = trimmed
        .strip_prefix('[')
        .ok_or_else(|| err("`doc` must be followed by `['field']`"))?;
    let close = open
        .find(']')
        .ok_or_else(|| err("`doc['field']` is missing its `]`"))?;
    let name = open[..close].trim().trim_matches(['\'', '"']).to_string();
    if name.is_empty() {
        return Err(err("`doc['']` names no field"));
    }
    let after = &open[close + 1..];
    let consumed_to_bracket = lead + 1 + close + 1;

    for (suffix, template) in [
        (".value", "field(\"{}\")"),
        (".getValue()", "field(\"{}\")"),
        (".size()", "size(field(\"{}\"))"),
        (".length", "size(field(\"{}\"))"),
        (".empty", "(size(field(\"{}\")) == 0)"),
        (".isEmpty()", "(size(field(\"{}\")) == 0)"),
    ] {
        if let Some(remaining) = after.strip_prefix(suffix) {
            let expr = template.replace("{}", &name);
            let _ = remaining;
            return Ok((expr, consumed_to_bracket + suffix.len()));
        }
    }
    // Bare `doc['f']`, possibly followed by a list method.
    let inner = format!("field(\"{name}\")");
    let (expr, extra) = list_method(&inner, after)?;
    Ok((expr, consumed_to_bracket + extra))
}

/// `params.x`, `params._source.x`, `params['x']`.
fn params_access(rest: &str) -> Result<(String, usize)> {
    let trimmed = rest.trim_start();
    let lead = rest.len() - trimmed.len();

    let (inner, consumed) = if let Some(after) = trimmed.strip_prefix("._source.") {
        let end = name_end(after);
        if end == 0 {
            return Err(err("`params._source.` names no field"));
        }
        // `_source` in a scoring script reads the document, which is what a fast
        // field is for here.
        (
            format!("field(\"{}\")", &after[..end]),
            lead + "._source.".len() + end,
        )
    } else if let Some(after) = trimmed.strip_prefix('.') {
        let end = name_end(after);
        if end == 0 {
            return Err(err("`params.` names no parameter"));
        }
        (format!("param(\"{}\")", &after[..end]), lead + 1 + end)
    } else if let Some(after) = trimmed.strip_prefix('[') {
        let close = after
            .find(']')
            .ok_or_else(|| err("`params['name']` is missing its `]`"))?;
        let name = after[..close].trim().trim_matches(['\'', '"']);
        (format!("param(\"{name}\")"), lead + 1 + close + 1)
    } else {
        return Err(err("`params` must be followed by `.name` or `['name']`"));
    };

    let (expr, extra) = list_method(&inner, &rest[consumed..])?;
    Ok((expr, consumed + extra))
}

/// The end of an identifier at the start of `s`.
fn name_end(s: &str) -> usize {
    s.find(|c: char| !(c.is_alphanumeric() || c == '_'))
        .unwrap_or(s.len())
}

/// `.length`, `.size()`, `.isEmpty()`, `.empty` and `.contains(x)` on a value
/// that may be a list.
///
/// A parameter carrying a list is ordinary in a scoring script -- a set of ids
/// to match against, say -- and these are the handful of things scripts do with
/// one. Anything else is left for the caller to hear about by name.
fn list_method(inner: &str, rest: &str) -> Result<(String, usize)> {
    let trimmed = rest.trim_start();
    let lead = rest.len() - trimmed.len();
    for (suffix, template) in [
        (".length", "size({})"),
        (".size()", "size({})"),
        (".isEmpty()", "(size({}) == 0)"),
        (".empty", "(size({}) == 0)"),
    ] {
        if let Some(tail) = trimmed.strip_prefix(suffix) {
            // `.length` must not swallow the start of some longer name.
            let next = tail.chars().next();
            if suffix == ".length" && next.is_some_and(|c| c.is_alphanumeric() || c == '_') {
                continue;
            }
            return Ok((template.replace("{}", inner), lead + suffix.len()));
        }
    }
    if let Some(after) = trimmed.strip_prefix(".contains(") {
        let close = match_paren(after).ok_or_else(|| err("`.contains(` is missing its `)`"))?;
        // The argument is itself Painless and may be another accessor.
        let arg = rewrite(&after[..close], &Bindings::new())?;
        return Ok((
            format!("contains({inner}, {arg})"),
            lead + ".contains(".len() + close + 1,
        ));
    }
    Ok((inner.to_string(), 0))
}

/// The offset of the `)` closing a group that has already been opened.
fn match_paren(s: &str) -> Option<usize> {
    let mut depth = 0i32;
    let mut quote: Option<u8> = None;
    for (i, &c) in s.as_bytes().iter().enumerate() {
        if let Some(q) = quote {
            if c == q {
                quote = None;
            }
            continue;
        }
        match c {
            b'"' | b'\'' => quote = Some(c),
            b'(' => depth += 1,
            b')' => {
                if depth == 0 {
                    return Some(i);
                }
                depth -= 1;
            }
            _ => {}
        }
    }
    None
}

/// `Math.f(` to the Wagon function of the same meaning.
fn math_call(rest: &str) -> Result<(String, usize)> {
    let trimmed = rest.trim_start();
    let lead = rest.len() - trimmed.len();
    let after = trimmed
        .strip_prefix('.')
        .ok_or_else(|| err("`Math` must be followed by a function"))?;
    let end = after
        .find(|c: char| !(c.is_alphanumeric() || c == '_'))
        .unwrap_or(after.len());
    let name = &after[..end];

    let mapped = match name {
        "abs" => "abs",
        "ceil" => "ceil",
        "floor" => "floor",
        "round" => "round",
        "sqrt" => "sqrt",
        "exp" => "exp",
        "log" => "ln",
        "log10" => "log10",
        "pow" => "pow",
        "max" => "max",
        "min" => "min",
        "E" => return Ok(("2.718281828459045".to_string(), lead + 1 + end)),
        "PI" => return Ok(("3.141592653589793".to_string(), lead + 1 + end)),
        other => {
            return Err(err(format!(
                "`Math.{other}` has no Wagon equivalent. Available: abs, ceil, floor, \
                 round, sqrt, exp, log, log10, pow, max, min"
            )))
        }
    };
    Ok((mapped.to_string(), lead + 1 + end))
}
