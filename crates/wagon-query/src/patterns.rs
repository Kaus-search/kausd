//! Turning user-supplied wildcard and regexp patterns into something safe to hand
//! to Tantivy's FST automaton.
//!
//! User input reaches these functions directly, so the contract is: every input
//! either produces a pattern or a [`WagonError::Query`]. Nothing panics, and
//! nothing is allowed to run away — patterns are length-capped before compilation
//! and Tantivy's own `Regex::new` rejects anything whose DFA would exceed its
//! size budget.

use wagon_core::{Result, WagonError};

/// Longest pattern accepted for a `regexp` or `wildcard` query.
///
/// The automaton Tantivy builds can grow super-linearly in the pattern, so the
/// cheapest defence is to refuse to start. 1 KiB is far beyond any legitimate
/// hand-written pattern.
pub const MAX_PATTERN_LEN: usize = 1024;

/// Characters the regex grammar treats specially. Mirrors `regex_syntax`'s
/// `is_meta_character`, so escaping exactly these is both necessary and
/// sufficient.
const META: &[char] = &[
    '\\', '.', '+', '*', '?', '(', ')', '|', '[', ']', '{', '}', '^', '$', '#', '&', '-', '~',
];

/// Escape every regex metacharacter in `s`, so it matches only itself.
pub fn escape_regex(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 8);
    for c in s.chars() {
        if META.contains(&c) {
            out.push('\\');
        }
        out.push(c);
    }
    out
}

/// Check a user-supplied pattern before it reaches an automaton compiler.
pub fn check_pattern_len(pattern: &str) -> Result<()> {
    if pattern.len() > MAX_PATTERN_LEN {
        return Err(WagonError::Query(format!(
            "pattern is {} bytes; the limit is {MAX_PATTERN_LEN}",
            pattern.len()
        )));
    }
    Ok(())
}

/// Translate a wildcard pattern into a regex.
///
/// `*` matches any run of characters, `?` matches exactly one. A backslash
/// escapes the next character, so `\*` is a literal asterisk. **Every other
/// character is regex-escaped**, so `a.b` matches a literal dot and `foo(` is a
/// pattern, not a syntax error.
///
/// A trailing lone backslash is an error rather than a silent no-op.
pub fn wildcard_to_regex(pattern: &str) -> Result<String> {
    check_pattern_len(pattern)?;
    let mut out = String::with_capacity(pattern.len() * 2);
    let mut chars = pattern.chars();
    while let Some(c) = chars.next() {
        match c {
            '*' => out.push_str(".*"),
            '?' => out.push('.'),
            '\\' => {
                let next = chars.next().ok_or_else(|| {
                    WagonError::Query(
                        "wildcard pattern ends with a trailing backslash; escape it as \\\\".into(),
                    )
                })?;
                if META.contains(&next) {
                    out.push('\\');
                }
                out.push(next);
            }
            other => {
                if META.contains(&other) {
                    out.push('\\');
                }
                out.push(other);
            }
        }
    }
    Ok(out)
}

/// Regex matching everything beginning with `value`.
pub fn prefix_to_regex(value: &str) -> Result<String> {
    check_pattern_len(value)?;
    Ok(format!("{}.*", escape_regex(value)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn metacharacters_are_escaped() {
        assert_eq!(wildcard_to_regex("a.b").unwrap(), r"a\.b");
        assert_eq!(wildcard_to_regex("a*b").unwrap(), "a.*b");
        assert_eq!(wildcard_to_regex("a?b").unwrap(), "a.b");
        assert_eq!(wildcard_to_regex(r"a\*b").unwrap(), r"a\*b");
        assert_eq!(wildcard_to_regex("(a|b)+").unwrap(), r"\(a\|b\)\+");
    }

    #[test]
    fn trailing_backslash_is_an_error() {
        assert!(wildcard_to_regex(r"abc\").is_err());
    }

    #[test]
    fn over_long_patterns_are_refused() {
        let long = "a".repeat(MAX_PATTERN_LEN + 1);
        assert!(wildcard_to_regex(&long).is_err());
        assert!(prefix_to_regex(&long).is_err());
        assert!(check_pattern_len(&long).is_err());
    }

    #[test]
    fn prefix_escapes_the_literal() {
        assert_eq!(prefix_to_regex("a+b").unwrap(), r"a\+b.*");
    }
}
