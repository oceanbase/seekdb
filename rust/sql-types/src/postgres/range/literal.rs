// Copyright (c) 2026 OceanBase.
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//     http://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

//! PostgreSQL range text protocol. Bounds are unescaped before the subtype's
//! input function runs. In particular an omitted bound is distinct from "".
use std::{
    fmt,
    ops::Bound::{self, Excluded, Included, Unbounded},
};

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Range<T> {
    Empty,
    Span { lower: Bound<T>, upper: Bound<T> },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LiteralError<'a> {
    pub multi: bool,
    pub literal: &'a str,
    pub detail: &'static str,
}

fn whitespace(s: &str) -> &str {
    s.trim_start_matches(|ch: char| ch.is_ascii_whitespace())
}

fn bound(s: &mut &str, inclusive: bool) -> Result<Bound<String>, &'static str> {
    if s.starts_with([',', ')', ']']) {
        return Ok(Unbounded);
    }
    let mut chars = s.char_indices().peekable();
    let mut quoted = false;
    let mut value = String::new();
    loop {
        let (i, c) = chars.next().ok_or("Unexpected end of input.")?;
        match c {
            '\\' => value.push(chars.next().ok_or("Unexpected end of input.")?.1),
            '"' if quoted && chars.next_if(|(_, ch)| *ch == '"').is_some() => value.push('"'),
            '"' => quoted = !quoted,
            ',' | ')' | ']' if !quoted => {
                *s = &s[i..];
                break;
            }
            c => value.push(c),
        }
    }
    Ok(if inclusive {
        Included(value)
    } else {
        Excluded(value)
    })
}

fn parse(s: &str) -> Result<Range<String>, &'static str> {
    let s = whitespace(s);
    if s.get(..5)
        .is_some_and(|word| word.eq_ignore_ascii_case("empty"))
    {
        return if whitespace(&s[5..]).is_empty() {
            Ok(Range::Empty)
        } else {
            Err("Junk after \"empty\" key word.")
        };
    }
    let Some(&left @ (b'[' | b'(')) = s.as_bytes().first() else {
        return Err("Missing left parenthesis or bracket.");
    };
    let mut s = &s[1..];
    let lower = bound(&mut s, left == b'[')?;
    let mut s = s
        .strip_prefix(',')
        .ok_or("Missing comma after lower bound.")?;
    let mut upper = bound(&mut s, false)?;
    if s.starts_with(']') {
        if let Excluded(v) = upper {
            upper = Included(v);
        }
    } else if !s.starts_with(')') {
        return Err("Too many commas.");
    }
    if !whitespace(&s[1..]).is_empty() {
        return Err("Junk after right parenthesis or bracket.");
    }
    Ok(Range::Span { lower, upper })
}

pub fn parse_range(input: &str) -> Result<Range<String>, LiteralError<'_>> {
    parse(input).map_err(|detail| LiteralError {
        multi: false,
        literal: input,
        detail,
    })
}

/// A component's closing delimiter is significant only outside quotes.
/// Keeping its original text gives errors the correct inner literal.
fn component_end(s: &str) -> Option<usize> {
    let mut quoted = false;
    let mut escaped = false;
    for (i, ch) in s.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        match ch {
            '\\' => escaped = true,
            '"' => quoted = !quoted,
            ']' | ')' if !quoted => return Some(i + 1),
            _ => (),
        }
    }
    None
}
pub fn parse_multirange(input: &str) -> Result<Vec<Range<String>>, LiteralError<'_>> {
    let err = |detail| LiteralError {
        multi: true,
        literal: input,
        detail,
    };
    let mut rest = whitespace(input)
        .strip_prefix('{')
        .ok_or_else(|| err("Missing left brace."))?;
    let mut out = Vec::new();
    loop {
        rest = whitespace(rest);
        let Some(&first) = rest.as_bytes().first() else {
            return Err(err("Unexpected end of input."));
        };
        if first == b'}' && out.is_empty() {
            break;
        }
        let end = if matches!(first, b'(' | b'[') {
            component_end(rest).ok_or_else(|| err("Unexpected end of input."))?
        } else if rest
            .get(..5)
            .is_some_and(|s| s.eq_ignore_ascii_case("empty"))
        {
            5
        } else {
            return Err(err("Expected range start."));
        };
        out.push(parse_range(&rest[..end])?);
        rest = whitespace(&rest[end..]);
        if rest.starts_with('}') {
            break;
        }
        if rest.is_empty() {
            return Err(err("Unexpected end of input."));
        }
        rest = rest
            .strip_prefix(',')
            .ok_or_else(|| err("Expected comma or end of multirange."))?;
    }
    if !whitespace(&rest[1..]).is_empty() {
        return Err(err("Junk after closing right brace."));
    }
    Ok(out)
}
fn write_bound<T: fmt::Display>(f: &mut fmt::Formatter<'_>, bound: &Bound<T>) -> fmt::Result {
    let (Included(value) | Excluded(value)) = bound else {
        return Ok(());
    };
    let value = value.to_string();
    if !value.is_empty()
        && !value
            .bytes()
            .any(|c| c.is_ascii_whitespace() || b"\"\\()[],".contains(&c))
    {
        return f.write_str(&value);
    }
    use fmt::Write;
    f.write_char('"')?;
    for c in value.chars() {
        if matches!(c, '"' | '\\') {
            f.write_char(c)?;
        }
        f.write_char(c)?;
    }
    f.write_char('"')
}

impl<T: fmt::Display> fmt::Display for Range<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let Self::Span { lower, upper } = self else {
            return f.write_str("empty");
        };
        f.write_str(if matches!(lower, Included(_)) {
            "["
        } else {
            "("
        })?;
        write_bound(f, lower)?;
        f.write_str(",")?;
        write_bound(f, upper)?;
        f.write_str(if matches!(upper, Included(_)) {
            "]"
        } else {
            ")"
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn unbounded_empty_string_and_quoted_delimiters() {
        assert_eq!(parse_range("[,]").unwrap().to_string(), "(,)");
        for input in [
            r#"["",""]"#,
            r#"["(",")")"#,
            r#"["hé\"","a\\b"]"#,
            r#"["a""b","x,y"]"#,
        ] {
            let value = parse_range(input).unwrap();
            assert_eq!(parse_range(&value.to_string()).unwrap(), value);
        }
    }
    #[test]
    fn report_inner_and_outer_syntax_errors() {
        let e = parse_multirange("{(0,1],(2,,3]}").unwrap_err();
        assert!(!e.multi);
        assert_eq!(e.literal, "(2,,3]");
        assert_eq!(e.detail, "Too many commas.");
        assert!(parse_multirange("{(0,1],}").unwrap_err().multi);
        assert_eq!(parse_multirange(r#"{["]","a,b"),empty}"#).unwrap().len(), 2);
    }
}
