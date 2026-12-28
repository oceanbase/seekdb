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

//! Admission to the library's non-interruptible string operations. Keep
//! small calls there and stream work that would exceed a check interval
//! or collect an unbounded list of fields.
use super::*;

const CHUNK: usize = 2048;

pub(super) fn encoded_len(cx: &Context<'_>, text: &str) -> Result<usize> {
    let mut len = 0;
    for byte in text.bytes() {
        cx.poll()?;
        len += match byte {
            b'"' | b'\\' | 8..=10 | 12 | 13 => 2,
            0..=7 | 11 | 14..=31 => 6,
            _ => 1,
        };
    }
    Ok(len)
}

// serde_json writes complete UTF-8 fragments and ASCII escapes. Append
// them directly to the reserved string without a second output buffer.
struct JsonText(String);

impl std::io::Write for JsonText {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        let fragment = postgres_utf8(bytes).map_err(|_| std::io::ErrorKind::InvalidData)?;
        self.0.push_str(fragment);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

fn quoted(cx: &Context<'_>, text: &str) -> Result<String> {
    let len = encoded_len(cx, text)? + 2;
    let _output = cx.reserve(len)?;
    let mut result = JsonText(String::with_capacity(len));
    serde_json::to_writer(&mut result, text).map_err(|_| Error::InvalidText)?;
    Ok(result.0)
}

// Search overlapping windows so that a missing separator also yields.
// Advance past the whole match, as PG does even for a negative field.
fn next_field<'a>(
    cx: &Context<'_>,
    rest: &mut Option<&'a str>,
    sep: &str,
) -> Result<Option<&'a str>> {
    let Some(text) = rest.take() else {
        return Ok(None);
    };
    let mut start = 0;
    loop {
        cx.poll()?;
        let end =
            text.floor_char_boundary((start + CHUNK.max(sep.len()) + sep.len()).min(text.len()));
        if let Some(pos) = text[start..end].find(sep) {
            let at = start + pos;
            *rest = Some(&text[at + sep.len()..]);
            return Ok(Some(&text[..at]));
        }
        if end == text.len() {
            return Ok(Some(text));
        }
        cx.control.check()?;
        start = text.ceil_char_boundary(end - sep.len() + 1);
    }
}

fn field<'a>(cx: &Context<'_>, text: &'a str, sep: &str, n: i32) -> Result<&'a str> {
    if sep.is_empty() {
        return Ok(if n.unsigned_abs() == 1 { text } else { "" });
    }
    let mut rest = Some(text);
    let mut index = i64::from(n);
    if n < 0 {
        index += 1;
        while next_field(cx, &mut rest, sep)?.is_some() {
            index += 1;
        }
        rest = Some(text);
    }
    while index > 0 {
        let Some(part) = next_field(cx, &mut rest, sep)? else {
            break;
        };
        if index == 1 {
            return Ok(part);
        }
        index -= 1;
    }
    Ok("")
}

fn replace(cx: &Context<'_>, text: &str, from: &str, to: &str) -> Result<String> {
    if from.is_empty() {
        return quoted(cx, text);
    }
    let mut rest = Some(text);
    let mut count = 0;
    while next_field(cx, &mut rest, from)?.is_some() && rest.is_some() {
        count += 1;
    }
    if count == 0 {
        return quoted(cx, text);
    }
    let len = (text.len() - count * from.len()).saturating_add(count.saturating_mul(to.len()));
    let _expanded = cx.reserve(len)?;
    let mut expanded = String::with_capacity(len);
    rest = Some(text);
    while let Some(part) = next_field(cx, &mut rest, from)? {
        expanded.push_str(part);
        if rest.is_some() {
            expanded.push_str(to);
        }
    }
    quoted(cx, &expanded)
}

fn trim<'a>(cx: &Context<'_>, mut text: &'a str, name: &str, set: &str) -> Result<&'a str> {
    // Avoid a full scan of the trim set for each input character.
    let mut chars = std::collections::HashSet::new();
    let mut storage = Charge::default();
    for ch in set.chars() {
        cx.poll()?;
        if !chars.contains(&ch) {
            storage.add(cx, 4 * size_of::<char>())?;
            chars.insert(ch);
        }
    }
    for left in [true, false] {
        if (left && name == "rtrim") || (!left && name == "ltrim") {
            continue;
        }
        loop {
            cx.poll()?;
            let ch = if left {
                text.chars().next()
            } else {
                text.chars().next_back()
            };
            let Some(ch) = ch.filter(|c| chars.contains(c)) else {
                break;
            };
            text = if left {
                &text[ch.len_utf8()..]
            } else {
                &text[..text.len() - ch.len_utf8()]
            };
        }
    }
    Ok(text)
}

// 0.2.0 collects split fields, copies its result and cannot parse \uXXXX.
// Check decoded arguments, preserving a literal backslash followed by 'u'.
pub(super) fn prepare(
    cx: &Context<'_>,
    scratch: &mut Charge,
    text: &str,
    name: &str,
    args: &[Expr],
) -> Result<Option<String>> {
    let mut stream = text.len() > CHUNK;
    for arg in args {
        if let Expr::String(s) = arg {
            stream |=
                s.len() > CHUNK || s.bytes().any(|b| b < 32 && !matches!(b, 8..=10 | 12 | 13));
        }
    }
    // Charge library copies of decoded and encoded output only on the
    // library path. The streaming path reserves the selected field instead.
    let mut decoded = text.len();
    let mut encoded = if stream { 0 } else { encoded_len(cx, text)? };
    let copies = |decoded: usize, encoded: usize| {
        decoded
            .saturating_mul(2)
            .saturating_add((encoded + 2).saturating_mul(2).max(128))
    };
    match (name, args) {
        ("replace", [Expr::String(from), Expr::String(to)]) => {
            if !stream && !from.is_empty() {
                let count = text.matches(from).count();
                decoded = text.len() - count * from.len() + count * to.len();
                encoded = encoded - count * encoded_len(cx, from)? + count * encoded_len(cx, to)?;
            }
            if stream
                || from.is_empty()
                || decoded > CHUNK
                || copies(decoded, encoded) > cx.available()
            {
                return replace(cx, text, from, to).map(Some);
            }
        }
        ("split_part", [Expr::String(sep), Expr::Number(field_no)]) => {
            let n = field_no
                .parse::<i32>()
                .map_err(|_| diagnostic(name, EvalError::SplitPartOutOfRange))?;
            if n == 0 {
                return Err(diagnostic(name, EvalError::SplitPartZero));
            }
            let parts = (text.len() + 1).saturating_mul(2 * size_of::<&str>());
            if stream
                || sep.is_empty()
                || parts.saturating_add(copies(decoded, encoded)) > cx.available()
            {
                return quoted(cx, field(cx, text, sep, n)?).map(Some);
            }
            scratch.add(cx, parts)?;
        }
        ("ltrim" | "rtrim" | "btrim", _) => {
            let set = match args {
                [Expr::String(set)] => set.as_str(),
                _ => " ",
            };
            if stream
                || text.len() * set.len() > CHUNK * 8
                || copies(decoded, encoded) > cx.available()
            {
                return quoted(cx, trim(cx, text, name, set)?).map(Some);
            }
        }
        // Date/time templates use the library regardless of input length.
        _ if stream => encoded = encoded_len(cx, text)?,
        _ => {}
    }
    scratch.add(cx, copies(decoded, encoded))?;
    Ok(None)
}
