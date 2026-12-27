//! Hand-written lexer.
//!
//! There is no parser-generator dependency in the workspace and none is wanted: the
//! language is small, and hand-rolling lets every failure carry a byte offset and a
//! snippet of the offending source, which is what migration work actually needs.
//!
//! The lexer is total: every input either produces a token stream or a
//! [`WagonError::Expr`] naming the position. It never panics, and it is careful to
//! slice only on UTF-8 character boundaries so arbitrary unicode is safe input.

use wagon_core::{Result, WagonError};

/// One token. Positions are tracked out-of-band in [`Lexed::spans`].
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Tok {
    Int(i64),
    Float(f64),
    Str(String),
    Ident(String),
    True,
    False,
    Null,
    Plus,
    Minus,
    Star,
    Slash,
    Percent,
    Lt,
    Le,
    Gt,
    Ge,
    EqEq,
    Ne,
    AndAnd,
    OrOr,
    Bang,
    Question,
    Colon,
    Comma,
    LParen,
    RParen,
    LBracket,
    RBracket,
    Eof,
}

impl Tok {
    /// How this token is named in an error message.
    pub(crate) fn describe(&self) -> String {
        match self {
            Tok::Int(v) => format!("integer `{v}`"),
            Tok::Float(v) => format!("number `{v}`"),
            Tok::Str(s) => format!("string `\"{s}\"`"),
            Tok::Ident(s) => format!("identifier `{s}`"),
            Tok::True => "`true`".into(),
            Tok::False => "`false`".into(),
            Tok::Null => "`null`".into(),
            Tok::Plus => "`+`".into(),
            Tok::Minus => "`-`".into(),
            Tok::Star => "`*`".into(),
            Tok::Slash => "`/`".into(),
            Tok::Percent => "`%`".into(),
            Tok::Lt => "`<`".into(),
            Tok::Le => "`<=`".into(),
            Tok::Gt => "`>`".into(),
            Tok::Ge => "`>=`".into(),
            Tok::EqEq => "`==`".into(),
            Tok::Ne => "`!=`".into(),
            Tok::AndAnd => "`&&`".into(),
            Tok::OrOr => "`||`".into(),
            Tok::Bang => "`!`".into(),
            Tok::Question => "`?`".into(),
            Tok::Colon => "`:`".into(),
            Tok::Comma => "`,`".into(),
            Tok::LParen => "`(`".into(),
            Tok::RParen => "`)`".into(),
            Tok::LBracket => "`[`".into(),
            Tok::RBracket => "`]`".into(),
            Tok::Eof => "end of input".into(),
        }
    }
}

/// A token stream plus the byte offset each token started at. The final token is
/// always [`Tok::Eof`], so the parser never has to bounds-check.
#[derive(Debug)]
pub(crate) struct Lexed {
    pub(crate) toks: Vec<Tok>,
    pub(crate) spans: Vec<usize>,
}

/// Build an error that names the byte offset and shows a little of the source there.
pub(crate) fn err_at(src: &str, pos: usize, msg: impl std::fmt::Display) -> WagonError {
    WagonError::Expr(format!("at byte {pos}{}: {msg}", snippet(src, pos)))
}

/// `near "..."` for the error message, clipped to a char boundary and 16 chars.
fn snippet(src: &str, pos: usize) -> String {
    if pos >= src.len() {
        return String::new();
    }
    let mut start = pos;
    while start > 0 && !src.is_char_boundary(start) {
        start -= 1;
    }
    let text: String = src[start..].chars().take(16).collect();
    if text.is_empty() {
        String::new()
    } else {
        format!(" near `{}`", text.escape_debug())
    }
}

/// Tokenise `src`. Total function: returns `Err` rather than panicking on any input.
pub(crate) fn lex(src: &str) -> Result<Lexed> {
    let b = src.as_bytes();
    let mut toks = Vec::new();
    let mut spans = Vec::new();
    let mut i = 0usize;

    while i < b.len() {
        let c = b[i];
        if c.is_ascii_whitespace() {
            i += 1;
            continue;
        }
        let start = i;
        let tok = match c {
            b'0'..=b'9' => {
                let (t, next) = lex_number(src, i)?;
                i = next;
                t
            }
            b'"' => {
                let (s, next) = lex_string(src, i)?;
                i = next;
                Tok::Str(s)
            }
            b'a'..=b'z' | b'A'..=b'Z' | b'_' => {
                let (name, next) = lex_ident(src, i)?;
                i = next;
                match name.as_str() {
                    "true" => Tok::True,
                    "false" => Tok::False,
                    "null" => Tok::Null,
                    _ => Tok::Ident(name),
                }
            }
            b'+' => {
                i += 1;
                Tok::Plus
            }
            b'-' => {
                i += 1;
                Tok::Minus
            }
            b'*' => {
                i += 1;
                Tok::Star
            }
            b'/' => {
                i += 1;
                Tok::Slash
            }
            b'%' => {
                i += 1;
                Tok::Percent
            }
            b'?' => {
                i += 1;
                Tok::Question
            }
            b':' => {
                i += 1;
                Tok::Colon
            }
            b',' => {
                i += 1;
                Tok::Comma
            }
            b'(' => {
                i += 1;
                Tok::LParen
            }
            b')' => {
                i += 1;
                Tok::RParen
            }
            b'[' => {
                i += 1;
                Tok::LBracket
            }
            b']' => {
                i += 1;
                Tok::RBracket
            }
            b'<' => {
                if b.get(i + 1) == Some(&b'=') {
                    i += 2;
                    Tok::Le
                } else {
                    i += 1;
                    Tok::Lt
                }
            }
            b'>' => {
                if b.get(i + 1) == Some(&b'=') {
                    i += 2;
                    Tok::Ge
                } else {
                    i += 1;
                    Tok::Gt
                }
            }
            b'!' => {
                if b.get(i + 1) == Some(&b'=') {
                    i += 2;
                    Tok::Ne
                } else {
                    i += 1;
                    Tok::Bang
                }
            }
            b'=' => {
                if b.get(i + 1) == Some(&b'=') {
                    i += 2;
                    Tok::EqEq
                } else {
                    return Err(err_at(src, i, "expected `==`, found a single `=`"));
                }
            }
            b'&' => {
                if b.get(i + 1) == Some(&b'&') {
                    i += 2;
                    Tok::AndAnd
                } else {
                    return Err(err_at(src, i, "expected `&&`, found a single `&`"));
                }
            }
            b'|' => {
                if b.get(i + 1) == Some(&b'|') {
                    i += 2;
                    Tok::OrOr
                } else {
                    return Err(err_at(src, i, "expected `||`, found a single `|`"));
                }
            }
            _ => {
                let ch = src[i..].chars().next().unwrap_or('\u{fffd}');
                return Err(err_at(
                    src,
                    i,
                    format!("unexpected character `{}`", ch.escape_debug()),
                ));
            }
        };
        toks.push(tok);
        spans.push(start);
    }

    toks.push(Tok::Eof);
    spans.push(src.len());
    Ok(Lexed { toks, spans })
}

/// Integers stay integers (`i64`); anything with a `.` or exponent, or any integer
/// too large for `i64`, becomes a float.
fn lex_number(src: &str, start: usize) -> Result<(Tok, usize)> {
    let b = src.as_bytes();
    let mut i = start;
    while i < b.len() && b[i].is_ascii_digit() {
        i += 1;
    }
    let mut is_float = false;
    if i < b.len() && b[i] == b'.' && b.get(i + 1).is_some_and(u8::is_ascii_digit) {
        is_float = true;
        i += 1;
        while i < b.len() && b[i].is_ascii_digit() {
            i += 1;
        }
    }
    if i < b.len() && (b[i] == b'e' || b[i] == b'E') {
        let mut j = i + 1;
        if j < b.len() && (b[j] == b'+' || b[j] == b'-') {
            j += 1;
        }
        if j < b.len() && b[j].is_ascii_digit() {
            is_float = true;
            i = j;
            while i < b.len() && b[i].is_ascii_digit() {
                i += 1;
            }
        }
    }
    // A number may not run straight into an identifier: `1abc` is a typo, not `1 abc`.
    if i < b.len() && (b[i].is_ascii_alphabetic() || b[i] == b'_') {
        return Err(err_at(src, i, "unexpected character after a number"));
    }
    let text = &src[start..i];
    let tok = if is_float {
        match text.parse::<f64>() {
            Ok(f) => Tok::Float(f),
            Err(e) => return Err(err_at(src, start, format!("bad number `{text}`: {e}"))),
        }
    } else {
        match text.parse::<i64>() {
            Ok(v) => Tok::Int(v),
            // Too wide for i64: keep it as a float rather than rejecting it.
            Err(_) => match text.parse::<f64>() {
                Ok(f) => Tok::Float(f),
                Err(e) => return Err(err_at(src, start, format!("bad number `{text}`: {e}"))),
            },
        }
    };
    Ok((tok, i))
}

/// Double-quoted string with JSON-style escapes, including `\uXXXX` surrogate pairs.
fn lex_string(src: &str, start: usize) -> Result<(String, usize)> {
    let b = src.as_bytes();
    let mut i = start + 1;
    let mut out = String::new();
    loop {
        if i >= b.len() {
            return Err(err_at(src, start, "unterminated string literal"));
        }
        match b[i] {
            b'"' => return Ok((out, i + 1)),
            b'\\' => {
                i += 1;
                let e = *b.get(i).ok_or_else(|| {
                    err_at(src, start, "unterminated string literal (ends in `\\`)")
                })?;
                i += 1;
                match e {
                    b'"' => out.push('"'),
                    b'\\' => out.push('\\'),
                    b'/' => out.push('/'),
                    b'n' => out.push('\n'),
                    b'r' => out.push('\r'),
                    b't' => out.push('\t'),
                    b'b' => out.push('\u{8}'),
                    b'f' => out.push('\u{c}'),
                    b'u' => {
                        let (ch, next) = lex_unicode_escape(src, i - 2)?;
                        out.push(ch);
                        i = next;
                    }
                    other => {
                        return Err(err_at(
                            src,
                            i - 1,
                            format!("unknown escape `\\{}`", (other as char).escape_debug()),
                        ))
                    }
                }
            }
            _ => {
                // Step by whole characters so multi-byte UTF-8 survives intact.
                let ch = src[i..].chars().next().unwrap_or('\u{fffd}');
                out.push(ch);
                i += ch.len_utf8();
            }
        }
    }
}

/// `esc` points at the backslash of a `\uXXXX` escape. Returns the char and the
/// offset just past the escape (consuming a trailing low surrogate when present).
fn lex_unicode_escape(src: &str, esc: usize) -> Result<(char, usize)> {
    let b = src.as_bytes();
    let read4 = |at: usize| -> Result<u32> {
        if at + 4 > b.len() {
            return Err(err_at(src, esc, "truncated `\\u` escape"));
        }
        // `get`, not `&src[at..at + 4]`. The length check above says the four
        // bytes are there; it does not say they end on a character boundary,
        // and slicing a `str` through the middle of a multi-byte character
        // panics. `"\uaaA\u{a1}"` is enough to do it: three hex digits and
        // then the first byte of a two-byte character. The escape is
        // malformed either way, so the answer is the error this already has
        // and never a panic -- `wagon-expr` promises not to panic on user
        // input, and an expression arrives from an HTTP request body.
        let hex = src
            .get(at..at + 4)
            .ok_or_else(|| err_at(src, esc, "bad `\\u` escape: expected four hex digits"))?;
        u32::from_str_radix(hex, 16)
            .map_err(|_| err_at(src, esc, format!("bad `\\u` escape `{hex}`")))
    };
    let first = read4(esc + 2)?;
    let mut end = esc + 6;
    let code = if (0xD800..0xDC00).contains(&first) {
        // High surrogate: a low surrogate must follow.
        if b.get(end) == Some(&b'\\') && b.get(end + 1) == Some(&b'u') {
            let low = read4(end + 2)?;
            if !(0xDC00..0xE000).contains(&low) {
                return Err(err_at(src, esc, "lone high surrogate in `\\u` escape"));
            }
            end += 6;
            0x10000 + ((first - 0xD800) << 10) + (low - 0xDC00)
        } else {
            return Err(err_at(src, esc, "lone high surrogate in `\\u` escape"));
        }
    } else if (0xDC00..0xE000).contains(&first) {
        return Err(err_at(src, esc, "lone low surrogate in `\\u` escape"));
    } else {
        first
    };
    let ch =
        char::from_u32(code).ok_or_else(|| err_at(src, esc, "`\\u` escape is not a character"))?;
    Ok((ch, end))
}

/// `foo`, `foo_bar`, or a dotted path `user.profile.age`.
fn lex_ident(src: &str, start: usize) -> Result<(String, usize)> {
    let b = src.as_bytes();
    let mut i = start;
    loop {
        while i < b.len() && (b[i].is_ascii_alphanumeric() || b[i] == b'_') {
            i += 1;
        }
        if i < b.len() && b[i] == b'.' {
            let next = b.get(i + 1).copied().unwrap_or(0);
            if next.is_ascii_alphabetic() || next == b'_' {
                i += 1;
                continue;
            }
            return Err(err_at(
                src,
                i,
                "a `.` in a field path must be followed by a name",
            ));
        }
        break;
    }
    Ok((src[start..i].to_string(), i))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn toks(src: &str) -> Vec<Tok> {
        lex(src).unwrap().toks
    }

    #[test]
    fn numbers() {
        assert_eq!(toks("1"), vec![Tok::Int(1), Tok::Eof]);
        assert_eq!(toks("1.5"), vec![Tok::Float(1.5), Tok::Eof]);
        assert_eq!(toks("1e3"), vec![Tok::Float(1000.0), Tok::Eof]);
        assert_eq!(toks("2.5e-2"), vec![Tok::Float(0.025), Tok::Eof]);
        // Wider than i64: degrades to float instead of failing.
        assert!(matches!(toks("99999999999999999999")[0], Tok::Float(_)));
    }

    #[test]
    fn strings_and_escapes() {
        assert_eq!(toks(r#""a\nb""#), vec![Tok::Str("a\nb".into()), Tok::Eof]);
        assert_eq!(toks(r#""A""#), vec![Tok::Str("A".into()), Tok::Eof]);
        assert_eq!(
            toks(r#""😀""#),
            vec![Tok::Str("\u{1f600}".into()), Tok::Eof]
        );
        assert_eq!(toks("\"héllo\""), vec![Tok::Str("héllo".into()), Tok::Eof]);
    }

    #[test]
    fn dotted_identifier() {
        assert_eq!(
            toks("user.age"),
            vec![Tok::Ident("user.age".into()), Tok::Eof]
        );
    }

    #[test]
    fn errors_name_the_position() {
        let e = lex("1 & 2").unwrap_err().to_string();
        assert!(e.contains("byte 2"), "{e}");
        assert!(e.contains("`&&`"), "{e}");
        let e = lex("\"oops").unwrap_err().to_string();
        assert!(e.contains("unterminated"), "{e}");
        let e = lex("1 § 2").unwrap_err().to_string();
        assert!(e.contains("unexpected character"), "{e}");
    }

    #[test]
    fn spans_point_at_tokens() {
        let l = lex("  1 +  22").unwrap();
        assert_eq!(l.spans, vec![2, 4, 7, 9]);
    }
}
