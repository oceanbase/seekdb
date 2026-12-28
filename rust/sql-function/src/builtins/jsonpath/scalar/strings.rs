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

//! Streaming string methods share one budget and cancellation policy.
use super::*;

const CHUNK: usize = 2048;

fn encoded_len(cx: &Context<'_>, text: &str) -> Result<usize> {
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

pub(in crate::builtins::jsonpath) fn string_method(
    cx: &Context<'_>,
    raw: &str,
    name: &str,
    args: &[Expr],
) -> Result<String> {
    let _decoded = cx.reserve(raw.len())?;
    let text = &cx.decode_text(raw)?;
    let selected = match (name, args) {
        ("replace", [Expr::String(from), Expr::String(to)]) => return replace(cx, text, from, to),
        ("split_part", [Expr::String(sep), Expr::Number(position)]) => {
            let bad = |reason| method_error(name, format!(
                "field position of jsonpath item method .split_part() {reason}"
            ));
            let n = position.parse().map_err(|_| bad("is out of range for type integer"))?;
            if n == 0 {
                return Err(bad("must not be zero"));
            }
            field(cx, text, sep, n)?
        }
        ("ltrim" | "rtrim" | "btrim", []) => trim(cx, text, name, " ")?,
        ("ltrim" | "rtrim" | "btrim", [Expr::String(set)]) => trim(cx, text, name, set)?,
        _ => return Err(Error::InvalidProgram),
    };
    quoted(cx, selected)
}
