//! Splitting a Painless script into statements.
//!
//! This is a statement splitter, not an expression parser: the expressions
//! themselves are rewritten as text and handed to `wagon-expr`, which already has
//! a real parser for them. What has to be understood here is only the statement
//! shape -- where one ends, which are declarations, which return, and where an
//! `if` block begins and ends.

use crate::err;
use wagon_core::Result;

#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Stmt {
    /// `double x = <expr>;` or `x = <expr>;`
    Assign { name: String, expr: String },
    /// `return <expr>;` or a bare trailing expression.
    Return(String),
    /// `if (c) { .. } else { .. }`
    If {
        cond: String,
        then: Vec<Stmt>,
        otherwise: Vec<Stmt>,
    },
}

/// Types a declaration may be written with. The type itself is discarded --
/// Wagon expressions are all floating point -- but it has to be recognised to
/// know that a declaration is what this is.
const DECL_TYPES: &[&str] = &[
    "def", "double", "float", "long", "int", "short", "byte", "String", "boolean", "var", "Number",
];

pub(crate) fn parse(source: &str) -> Result<Vec<Stmt>> {
    let cleaned = strip_comments(source);
    let mut cursor = Cursor {
        src: cleaned.as_bytes(),
        pos: 0,
    };
    let out = parse_block(&mut cursor, false)?;
    cursor.skip_ws();
    if !cursor.done() {
        return Err(err(format!(
            "could not read the rest of the script from {:?}",
            cursor.rest_preview()
        )));
    }
    if out.is_empty() {
        return Err(err("the script is empty"));
    }
    Ok(out)
}

/// Remove `//` and `/* */` comments without disturbing string literals.
fn strip_comments(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = String::with_capacity(s.len());
    let mut i = 0;
    let mut quote: Option<u8> = None;
    while i < b.len() {
        let c = b[i];
        if let Some(q) = quote {
            out.push(c as char);
            if c == b'\\' && i + 1 < b.len() {
                out.push(b[i + 1] as char);
                i += 2;
                continue;
            }
            if c == q {
                quote = None;
            }
            i += 1;
            continue;
        }
        match c {
            b'"' | b'\'' => {
                quote = Some(c);
                out.push(c as char);
                i += 1;
            }
            b'/' if i + 1 < b.len() && b[i + 1] == b'/' => {
                while i < b.len() && b[i] != b'\n' {
                    i += 1;
                }
            }
            b'/' if i + 1 < b.len() && b[i + 1] == b'*' => {
                i += 2;
                while i + 1 < b.len() && !(b[i] == b'*' && b[i + 1] == b'/') {
                    i += 1;
                }
                i = (i + 2).min(b.len());
                out.push(' ');
            }
            _ => {
                // Multi-byte UTF-8 passes through a byte at a time, which is safe
                // because every byte of a continuation is >= 0x80 and matches no
                // arm above.
                out.push(c as char);
                i += 1;
            }
        }
    }
    out
}

struct Cursor<'a> {
    src: &'a [u8],
    pos: usize,
}

impl<'a> Cursor<'a> {
    fn done(&self) -> bool {
        self.pos >= self.src.len()
    }

    fn skip_ws(&mut self) {
        while self.pos < self.src.len() && (self.src[self.pos] as char).is_whitespace() {
            self.pos += 1;
        }
    }

    fn peek(&self) -> Option<u8> {
        self.src.get(self.pos).copied()
    }

    fn rest_preview(&self) -> String {
        let end = (self.pos + 60).min(self.src.len());
        String::from_utf8_lossy(&self.src[self.pos..end]).into_owned()
    }

    fn starts_with(&self, word: &str) -> bool {
        let w = word.as_bytes();
        if self.pos + w.len() > self.src.len() {
            return false;
        }
        if &self.src[self.pos..self.pos + w.len()] != w {
            return false;
        }
        // Must be a whole word.
        match self.src.get(self.pos + w.len()) {
            Some(&c) => !(c as char).is_alphanumeric() && c != b'_',
            None => true,
        }
    }

    /// Read up to the next `;` at nesting depth zero, respecting strings.
    fn take_until_semicolon(&mut self) -> Result<String> {
        let start = self.pos;
        let mut depth = 0i32;
        let mut quote: Option<u8> = None;
        while self.pos < self.src.len() {
            let c = self.src[self.pos];
            if let Some(q) = quote {
                if c == b'\\' {
                    self.pos += 2;
                    continue;
                }
                if c == q {
                    quote = None;
                }
                self.pos += 1;
                continue;
            }
            match c {
                b'"' | b'\'' => quote = Some(c),
                b'(' | b'[' | b'{' => depth += 1,
                b')' | b']' | b'}' => depth -= 1,
                b';' if depth == 0 => {
                    let text = String::from_utf8_lossy(&self.src[start..self.pos]).into_owned();
                    self.pos += 1;
                    return Ok(text);
                }
                _ => {}
            }
            self.pos += 1;
        }
        // A trailing expression with no semicolon is legal Painless when it is
        // the last thing in the script.
        let text = String::from_utf8_lossy(&self.src[start..]).into_owned();
        if text.trim().is_empty() {
            return Err(err("expected a statement"));
        }
        Ok(text)
    }

    /// Read a bracketed group, returning what is inside it.
    fn take_group(&mut self, open: u8, close: u8) -> Result<String> {
        self.skip_ws();
        if self.peek() != Some(open) {
            return Err(err(format!(
                "expected `{}` at {:?}",
                open as char,
                self.rest_preview()
            )));
        }
        self.pos += 1;
        let start = self.pos;
        let mut depth = 1i32;
        let mut quote: Option<u8> = None;
        while self.pos < self.src.len() {
            let c = self.src[self.pos];
            if let Some(q) = quote {
                if c == b'\\' {
                    self.pos += 2;
                    continue;
                }
                if c == q {
                    quote = None;
                }
                self.pos += 1;
                continue;
            }
            if c == b'"' || c == b'\'' {
                quote = Some(c);
            } else if c == open {
                depth += 1;
            } else if c == close {
                depth -= 1;
                if depth == 0 {
                    let text = String::from_utf8_lossy(&self.src[start..self.pos]).into_owned();
                    self.pos += 1;
                    return Ok(text);
                }
            }
            self.pos += 1;
        }
        Err(err(format!("unclosed `{}`", open as char)))
    }
}

fn parse_block(c: &mut Cursor, nested: bool) -> Result<Vec<Stmt>> {
    let mut out = Vec::new();
    loop {
        c.skip_ws();
        if c.done() {
            break;
        }
        if nested && c.peek() == Some(b'}') {
            break;
        }
        if c.peek() == Some(b';') {
            c.pos += 1;
            continue;
        }

        if c.starts_with("if") {
            out.push(parse_if(c)?);
            continue;
        }
        for banned in ["for", "while", "do", "try", "throw", "switch"] {
            if c.starts_with(banned) {
                // A loop over a multi-valued field is the common case, and it
                // is nearly always asking one question: does this document
                // share a value with a list the request carries. `intersects`
                // answers that in one expression, so the message says so
                // rather than leaving the reader to find it.
                let hint = if banned == "for" {
                    "\n\nA loop over a multi-valued field is usually asking whether \
                     the document shares a value with a list, which `intersects` \
                     answers directly:\n\n    \
                     max(intersects(field(\"circle_ids\"), param(\"a\")) ? 4 : 0,\n        \
                     intersects(field(\"circle_ids\"), param(\"b\")) ? 3 : 0)\n\n\
                     Note that this is a maximum over the tiers. A loop that \
                     `break`s takes the tier of the *first* matching value in \
                     doc-values order instead, which is not the same answer \
                     when one document matches two tiers -- so the rewrite is \
                     a decision about what the rule means, not a translation."
                } else {
                    ""
                };
                return Err(err(format!(
                    "`{banned}` is not supported. Wagon compiles a script to one \
                     expression evaluated per document, which has no place to put a \
                     loop or a thrown exception. Rewrite the scoring rule without \
                     it, or move the work into the indexed data{hint}"
                )));
            }
        }

        let text = c.take_until_semicolon()?;
        let t = text.trim();
        if t.is_empty() {
            continue;
        }
        if let Some(rest) = strip_word(t, "return") {
            out.push(Stmt::Return(rest.trim().to_string()));
            continue;
        }
        match split_assignment(t)? {
            Some((name, expr)) => out.push(Stmt::Assign { name, expr }),
            // `double f;` declares a name without a value. Nothing is bound, so
            // nothing is emitted: using `f` before something assigns it is then
            // an undefined name, which is what Painless means too.
            None if is_bare_declaration(t) => {}
            // A bare expression: only meaningful as the value of the script.
            None => out.push(Stmt::Return(t.to_string())),
        }
    }
    Ok(out)
}

/// `double f` -- a type and a name, and nothing else.
fn is_bare_declaration(s: &str) -> bool {
    let parts: Vec<&str> = s.split_whitespace().collect();
    parts.len() == 2
        && DECL_TYPES.contains(&parts[0])
        && parts[1].chars().all(|c| c.is_alphanumeric() || c == '_')
}

fn parse_if(c: &mut Cursor) -> Result<Stmt> {
    c.pos += 2; // `if`
    let cond = c.take_group(b'(', b')')?;
    c.skip_ws();
    let then = parse_branch(c)?;
    c.skip_ws();
    let otherwise = if c.starts_with("else") {
        c.pos += 4;
        c.skip_ws();
        if c.starts_with("if") {
            vec![parse_if(c)?]
        } else {
            parse_branch(c)?
        }
    } else {
        Vec::new()
    };
    Ok(Stmt::If {
        cond: cond.trim().to_string(),
        then,
        otherwise,
    })
}

fn parse_branch(c: &mut Cursor) -> Result<Vec<Stmt>> {
    c.skip_ws();
    if c.peek() == Some(b'{') {
        let inner = c.take_group(b'{', b'}')?;
        let mut sub = Cursor {
            src: inner.as_bytes(),
            pos: 0,
        };
        return parse_block(&mut sub, false);
    }
    // A single unbraced statement.
    let text = c.take_until_semicolon()?;
    let t = text.trim();
    if let Some(rest) = strip_word(t, "return") {
        return Ok(vec![Stmt::Return(rest.trim().to_string())]);
    }
    match split_assignment(t)? {
        Some((name, expr)) => Ok(vec![Stmt::Assign { name, expr }]),
        None => Ok(vec![Stmt::Return(t.to_string())]),
    }
}

/// `word` followed by a non-identifier character, returning what follows.
fn strip_word<'a>(s: &'a str, word: &str) -> Option<&'a str> {
    let rest = s.strip_prefix(word)?;
    match rest.chars().next() {
        None => Some(rest),
        Some(c) if !c.is_alphanumeric() && c != '_' => Some(rest),
        _ => None,
    }
}

/// Recognise `TYPE name = expr`, `name = expr`, and the compound forms.
///
/// `x *= 2` is not mutation in any sense this compiler has to fear: each
/// statement rebinds a name, and `x = x * (2)` is the same thing written out. It
/// is spelled out here rather than refused because real scoring scripts use it,
/// and rejecting a script over its punctuation helps nobody.
///
/// What must not happen is reading `x += 1` as `x = 1`, which would be a silent
/// wrong answer -- so the expansion is explicit and the right-hand side is
/// parenthesised, since `x *= a + b` means `x * (a + b)` and not `x * a + b`.
///
/// `==`, `<=`, `>=` and `!=` are comparisons, not assignments, and are left
/// alone.
fn split_assignment(s: &str) -> Result<Option<(String, String)>> {
    let t = s.trim();

    // `x++` and `x--` as whole statements. In an expression they also have a
    // value, and which value depends on which side the operator is on, so only
    // the statement form is taken.
    for (op, arith) in [("++", "+"), ("--", "-")] {
        if let Some(name) = t.strip_suffix(op) {
            let name = name.trim();
            if is_name(name) {
                return Ok(Some((name.to_string(), format!("{name} {arith} 1"))));
            }
            return Err(err(format!(
                "`{op}` is only supported as a statement on a variable, as `x{op}`"
            )));
        }
        if let Some(rest) = t.strip_prefix(op) {
            let name = rest.trim();
            if is_name(name) {
                return Ok(Some((name.to_string(), format!("{name} {arith} 1"))));
            }
        }
    }

    for (op, arith) in [
        ("+=", "+"),
        ("-=", "-"),
        ("*=", "*"),
        ("/=", "/"),
        ("%=", "%"),
    ] {
        if let Some(at) = find_at_top_level(t, op) {
            let name = t[..at].trim();
            let rhs = t[at + op.len()..].trim();
            if !is_name(name) {
                return Err(err(format!(
                    "`{op}` needs a plain variable on its left, found {name:?}"
                )));
            }
            if rhs.is_empty() {
                return Err(err(format!("`{op}` has nothing on its right")));
            }
            return Ok(Some((name.to_string(), format!("{name} {arith} ({rhs})"))));
        }
    }

    let bytes = s.as_bytes();
    let mut depth = 0i32;
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'(' | b'[' => depth += 1,
            b')' | b']' => depth -= 1,
            b'=' if depth == 0 => {
                let prev = if i > 0 { bytes[i - 1] } else { b' ' };
                let next = bytes.get(i + 1).copied().unwrap_or(b' ');
                if next == b'=' {
                    i += 2;
                    continue;
                }
                if matches!(prev, b'=' | b'!' | b'<' | b'>') {
                    i += 1;
                    continue;
                }
                let lhs = s[..i].trim();
                let rhs = s[i + 1..].trim();
                let name = declared_name(lhs)?;
                return Ok(Some((name, rhs.to_string())));
            }
            _ => {}
        }
        i += 1;
    }
    Ok(None)
}

/// A plain identifier, with nothing else in it.
fn is_name(s: &str) -> bool {
    !s.is_empty()
        && s.chars().all(|c| c.is_alphanumeric() || c == '_')
        && !s.starts_with(|c: char| c.is_ascii_digit())
}

/// Where `needle` appears outside any brackets or string.
fn find_at_top_level(s: &str, needle: &str) -> Option<usize> {
    let b = s.as_bytes();
    let n = needle.as_bytes();
    let mut depth = 0i32;
    let mut quote: Option<u8> = None;
    let mut i = 0;
    while i + n.len() <= b.len() {
        let c = b[i];
        if let Some(q) = quote {
            if c == b'\\' {
                i += 2;
                continue;
            }
            if c == q {
                quote = None;
            }
            i += 1;
            continue;
        }
        match c {
            b'"' | b'\'' => quote = Some(c),
            b'(' | b'[' | b'{' => depth += 1,
            b')' | b']' | b'}' => depth -= 1,
            _ => {}
        }
        if depth == 0 && &b[i..i + n.len()] == n {
            return Some(i);
        }
        i += 1;
    }
    None
}

/// The name a left-hand side declares, with any type in front of it discarded.
fn declared_name(lhs: &str) -> Result<String> {
    let parts: Vec<&str> = lhs.split_whitespace().collect();
    let name = match parts.len() {
        1 => parts[0],
        2 if DECL_TYPES.contains(&parts[0]) => parts[1],
        // `Map<String, Object> x` and friends.
        _ => {
            return Err(err(format!(
                "cannot read {lhs:?} as a variable. Wagon takes `def`, `double`, \
                 `long`, `int`, `String` and `boolean` declarations, or a plain \
                 assignment to a name"
            )))
        }
    };
    if name.is_empty() || !name.chars().all(|c| c.is_alphanumeric() || c == '_') {
        return Err(err(format!("{name:?} is not a usable variable name")));
    }
    Ok(name.to_string())
}
