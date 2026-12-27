//! Field names given as a pattern.

/// Whether `asked`, from a `_source` list, covers the field `name`: by its own
/// name, by a pattern such as `meta.*`, or as the object `name` is inside of.
pub fn covers(asked: &str, name: &str) -> bool {
    if asked.contains('*') {
        return glob(asked, name);
    }
    name.strip_prefix(asked)
        .is_some_and(|rest| rest.is_empty() || rest.starts_with('.'))
}

/// `*` matches any run of characters, including none. Nothing else is special.
pub fn glob(pattern: &str, name: &str) -> bool {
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

#[cfg(test)]
mod tests {
    use super::covers;

    #[test]
    fn a_name_a_pattern_and_an_object() {
        for (asked, name, expected) in [
            ("tag", "tag", true),
            ("tag", "tags", false),
            ("t*", "tags", true),
            ("*.x", "o.x", true),
            ("*.x", "o.xy", false),
            ("o.*", "o.x", true),
            ("o", "o.x", true),
            ("o", "ox", false),
            ("*", "anything", true),
        ] {
            assert_eq!(covers(asked, name), expected, "{asked} {name}");
        }
    }
}
