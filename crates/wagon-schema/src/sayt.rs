//! Search-as-you-type subfield names.
//!
//! A `Text` field with `search_as_you_type: true` is indexed four times: the field
//! itself, two shingle subfields and a prefix subfield. wagon-index creates them,
//! wagon-query reads them, and `_analyze` explains them. If any of the three spelled
//! the names itself, a one-character difference would produce an index that builds
//! fine and never matches. So the names live here, once.

/// Suffix of the subfield holding 2-grams of adjacent tokens.
pub const SAYT_2GRAM_SUFFIX: &str = "._2gram";
/// Suffix of the subfield holding 3-grams of adjacent tokens.
pub const SAYT_3GRAM_SUFFIX: &str = "._3gram";
/// Suffix of the subfield holding edge-ngram prefixes of every token.
pub const SAYT_PREFIX_SUFFIX: &str = "._prefix";

/// Analyzer for each subfield, in the same order as [`sayt_subfields`].
///
/// These are `wagon-analysis` analyzer names. wagon-schema does not depend on
/// wagon-analysis (it has no reason to parse text), so the names are repeated here;
/// `wagon_analysis::BUILTIN_ANALYZERS` holds the other half of the pair.
pub const SAYT_SUBFIELD_ANALYZERS: [&str; 3] = ["shingle_2", "shingle_3", "prefix"];

/// The three subfields derived from a search-as-you-type field, in the order
/// `[_2gram, _3gram, _prefix]`.
///
/// ```
/// use wagon_schema::sayt_subfields;
///
/// assert_eq!(
///     sayt_subfields("title"),
///     ["title._2gram".to_string(), "title._3gram".to_string(), "title._prefix".to_string()],
/// );
/// ```
///
/// A query of *n* words should hit the root field for n = 1, `._2gram` for n = 2 and
/// `._3gram` for n >= 3, with the final, half-typed word matched against `._prefix`.
/// Note that the shingle analyzers emit nothing at all when a value has fewer tokens
/// than the shingle size, so querying `._3gram` with two words finds nothing: that
/// fallback is wagon-query's responsibility.
pub fn sayt_subfields(field_name: &str) -> [String; 3] {
    [
        format!("{field_name}{SAYT_2GRAM_SUFFIX}"),
        format!("{field_name}{SAYT_3GRAM_SUFFIX}"),
        format!("{field_name}{SAYT_PREFIX_SUFFIX}"),
    ]
}

/// The field a subfield was derived from, if the name looks derived.
///
/// Useful when reporting errors against a field the user never declared.
pub fn sayt_root(subfield: &str) -> Option<&str> {
    for suffix in [SAYT_2GRAM_SUFFIX, SAYT_3GRAM_SUFFIX, SAYT_PREFIX_SUFFIX] {
        if let Some(root) = subfield.strip_suffix(suffix) {
            if !root.is_empty() {
                return Some(root);
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn subfields_of_a_field() {
        assert_eq!(
            sayt_subfields("title"),
            ["title._2gram", "title._3gram", "title._prefix"]
        );
    }

    #[test]
    fn subfields_of_a_nested_name() {
        assert_eq!(
            sayt_subfields("user.name"),
            ["user.name._2gram", "user.name._3gram", "user.name._prefix"]
        );
    }

    #[test]
    fn subfields_are_distinct_and_suffixed() {
        let subs = sayt_subfields("t");
        assert_eq!(subs.len(), 3);
        assert_ne!(subs[0], subs[1]);
        assert_ne!(subs[1], subs[2]);
        for (sub, analyzer) in subs.iter().zip(SAYT_SUBFIELD_ANALYZERS) {
            assert!(sub.starts_with("t."), "{sub}");
            assert!(!analyzer.is_empty());
        }
    }

    #[test]
    fn roots_round_trip() {
        for sub in sayt_subfields("title") {
            assert_eq!(sayt_root(&sub), Some("title"));
        }
        assert_eq!(sayt_root("title"), None);
        assert_eq!(sayt_root("._2gram"), None);
    }
}
