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

//! PostgreSQL jsonb text input and canonical output.
//! Raw tokens retain numeric precision even for values beyond f64 and u64.

pub mod jsonb;
mod assignment;
pub use assignment::{assign, AssignmentError};
mod containment;
pub mod gin;
pub mod jsonpath;
mod escape;
mod syntax;
mod raw;
pub use syntax::{syntax_detail, validate_with_budget};
pub use escape::{quote, unquote, EscapeError};
mod ordering;
pub use ordering::compare;
mod mutation;
pub use mutation::{delete_key, delete_keys, delete_index, delete_path, insert_path, set_path, MutationError};
pub use containment::{contains, equal};

use std::collections::BTreeMap;

#[derive(Debug)]
pub enum Error {
    Syntax,
    Invalid { end: usize, detail: String },
    Escape { kind: EscapeError, end: usize },
    NullCharacter,
    NumberRange,
    Depth,
}

pub enum Subscript<'a> {
    Field(&'a str),
    Element(i64),
}

/// Read the original slice for a JSON result. The text form alone unquotes
/// strings and converts a JSON null to a SQL NULL.
pub fn extract(
    input: &str,
    key: Subscript<'_>,
    text: bool,
    jsonb: bool,
) -> Result<Option<String>, Error> {
    if !jsonb {
        escape::check(input)?;
    }
    let root = input.trim();
    extract_value(child(root, key, jsonb)?, text)
}

/// Traverse raw slices to preserve JSON spelling and JSONB numeric precision. An empty path
/// selects the root, while a missing or SQL NULL step yields SQL NULL.
pub fn extract_path(input: &str, path: &[Option<String>], text: bool) -> Result<Option<String>, Error> {
    escape::check(input)?;
    let mut current = input.trim();
    for step in path {
        let Some(key) = step.as_deref() else { return Ok(None) };
        let selector = match current.as_bytes().first().copied().ok_or(Error::Syntax)? {
            b'{' => Subscript::Field(key),
            b'[' => {
                let Ok(index) = key.trim_start_matches(|c: char| c.is_ascii_whitespace()).parse::<i32>() else {
                    return Ok(None);
                };
                Subscript::Element(i64::from(index))
            }
            _ => return Ok(None),
        };
        let Some(next) = child(current, selector, false)? else { return Ok(None) };
        current = next;
    }
    extract_value(Some(current), text)
}

fn child<'a>(raw: &'a str, key: Subscript<'_>, jsonb: bool) -> Result<Option<&'a str>, Error> {
    Ok(match (raw.as_bytes().first().copied().ok_or(Error::Syntax)?, key) {
        (b'{', Subscript::Field(key)) => raw::fields(raw)?
            .into_iter()
            .rev()
            .find_map(|(name, value)| (name == key).then_some(value)),
        (b'[', Subscript::Element(index)) => {
            let items = array_elements(raw)?;
            let position = if index < 0 {
                items.len() as i64 + index
            } else {
                index
            };
            usize::try_from(position)
                .ok()
                .and_then(|i| items.get(i))
                .copied()
        }
        (b'{' | b'[', _) => None,
        (_, Subscript::Element(0 | -1)) if jsonb => Some(raw),
        _ => None,
    })
}

fn extract_value(child: Option<&str>, text: bool) -> Result<Option<String>, Error> {
    match child {
        None => Ok(None),
        Some("null") if text => Ok(None),
        Some(s) if text && s.starts_with('"') => Ok(Some(escape::unquote(s)?.into_owned())),
        Some(s) => Ok(Some(s.to_owned())),
    }
}

/// Borrow the original JSON tokens, including the spelling of numbers
/// and any duplicate keys in nested objects.
pub fn array_elements(input: &str) -> Result<Vec<&str>, Error> {
    let mut items = Vec::new();
    raw::array(input, |value| items.push(value))?;
    Ok(items)
}

/// Return raw elements or their text values. A JSON null is SQL NULL
/// only for the text variants.
pub fn array_entries(input: &str, text: bool) -> Result<Vec<Option<String>>, Error> {
    let items = array_elements(input)?;
    items.into_iter().map(|item| extract_value(Some(item), text)).collect()
}

/// Count only top-level elements without allocating an array or parsing
/// individual numbers into a machine numeric type.
pub fn array_length(input: &str) -> Result<usize, Error> {
    raw::array(input, |_| {})
}

pub enum ObjectOutput {
    Keys,
    Text,
    Jsonb,
}

/// Normalized JSONB has unique keys in PostgreSQL order. Keep raw value
/// tokens for jsonb_each, including JSON null and arbitrary precision numbers.
pub fn object_entries(input: &str, output: ObjectOutput) -> Result<Vec<(String, Option<String>)>, Error> {
    raw::fields(input)?
        .into_iter().map(|(name, raw)| {
            let value = match output {
                ObjectOutput::Keys => None,
                ObjectOutput::Text => extract_value(Some(raw), true)?,
                ObjectOutput::Jsonb => Some(raw.to_owned()),
            };
            Ok((name, value))
        }).collect()
}

/// PostgreSQL tests only top-level keys and string array elements. JSONB
/// stores a scalar string as a one-element raw scalar array.
pub fn exists(input: &str, key: &str) -> Result<bool, Error> {
    jsonb::Node::root(&jsonb::encode(input)?)?.exists(key)
}

/// A PostgreSQL json datum is validated text. In particular, an exponent
/// outside the machine floating-point range is still syntactically valid.
pub fn validate(input: &str) -> Result<(), Error> {
    validate_with_budget(input, usize::MAX)
}

pub fn normalize(input: &str) -> Result<String, Error> {
    jsonb::Node::root(&jsonb::encode(input)?)?.text()
}

/// Concatenation merges only the top level. Keep the raw numeric tokens
/// and let the JSONB renderer apply rightmost-key precedence and ordering.
pub fn concat(left: &str, right: &str) -> Result<String, Error> {
    let left = raw::document(left)?;
    let right = raw::document(right)?;
    let objects = left.starts_with('{') && right.starts_with('{');
    let (open, close) = if objects { ('{', '}') } else { ('[', ']') };
    let mut joined = String::with_capacity(left.len() + right.len() + 3);
    joined.push(open);
    for raw in [left, right] {
        let item = if raw.starts_with(open) { raw[1..raw.len() - 1].trim() } else { raw };
        if !item.is_empty() {
            if joined.len() > 1 { joined.push(','); }
            joined.push_str(item);
        }
    }
    joined.push(close);
    normalize(&joined)
}

#[derive(Clone, Copy, PartialEq)]
enum StripNulls {
    Objects,
    ObjectsAndArrays,
}

pub fn strip_nulls(input: &str, arrays: bool) -> Result<String, Error> {
    render(input, if arrays { StripNulls::ObjectsAndArrays } else { StripNulls::Objects }, true)
}

pub fn strip_text_nulls(input: &str, arrays: bool) -> Result<String, Error> {
    escape::check(input)?;
    render(input, if arrays { StripNulls::ObjectsAndArrays } else { StripNulls::Objects }, false)
}

fn render(input: &str, strip_nulls: StripNulls, binary: bool) -> Result<String, Error> {
    let raw = raw::document(input)?;
    let mut output = String::new();
    write_value(raw, &mut output, 0, strip_nulls, binary)?;
    Ok(output)
}

/// Append one string including JSON quotes and escapes.
pub fn quoted(text: &str, out: &mut String) -> Result<(), Error> {
    if text.contains('\0') {
        return Err(Error::NullCharacter);
    }
    escape::append_quoted(text, out);
    Ok(())
}

fn write_value(raw: &str, out: &mut String, depth: u32, strip_nulls: StripNulls, binary: bool) -> Result<(), Error> {
    if depth > super::DEFAULT_MAX_DEPTH {
        return Err(Error::Depth);
    }
    match raw.as_bytes()[0] {
        b'{' if !binary => {
            // Text JSON retains duplicate keys and the original numeric tokens.
            let fields = raw::fields(raw)?;
            out.push('{');
            let mut first = true;
            for (key, child) in fields {
                if child == "null" { continue; }
                if !first { out.push(','); }
                first = false;
                quoted(&key, out)?;
                out.push(':');
                write_value(child, out, depth + 1, strip_nulls, binary)?;
            }
            out.push('}');
        }
        b'{' => {
            // Decoded key identity determines duplicates. Only the last value
            // survives, with shorter UTF-8 keys ordered first.
            let fields = raw::fields(raw)?;
            let mut normalized = BTreeMap::new();
            for (key, child) in fields {
                let mut value = String::new();
                write_value(child, &mut value, depth + 1, strip_nulls, binary)?;
                normalized.insert((key.len(), key), value);
            }
            normalized.retain(|_, value| value != "null");
            out.push('{');
            for (i, ((_, key), child)) in normalized.into_iter().enumerate() {
                if i > 0 {
                    out.push_str(if binary { ", " } else { "," });
                }
                quoted(&key, out)?;
                out.push_str(": ");
                out.push_str(&child);
            }
            out.push('}');
        }
        b'[' => {
            let items = array_elements(raw)?;
            out.push('[');
            let items = items.into_iter().filter(|item| {
                strip_nulls != StripNulls::ObjectsAndArrays || *item != "null"
            });
            for (i, child) in items.enumerate() {
                if i > 0 {
                    out.push_str(if binary { ", " } else { "," });
                }
                write_value(child, out, depth + 1, strip_nulls, binary)?;
            }
            out.push(']');
        }
        b'"' => quoted(&escape::unquote(raw)?, out)?,
        b't' | b'f' | b'n' => out.push_str(raw),
        _ if binary => write_number(raw, out)?,
        _ => out.push_str(raw),
    }
    Ok(())
}

/// Expand exponents without a floating-point round trip. PostgreSQL numeric
/// keeps fractional scale, including trailing zeroes and the scale of zero.
fn write_number(raw: &str, out: &mut String) -> Result<(), Error> {
    let unsigned = raw.trim_start_matches('-');
    let (mantissa, exp) = match unsigned.split_once(['e', 'E']) {
        Some((s, exp)) => (s, exp.parse::<i32>().map_err(|_| Error::NumberRange)?),
        None => (unsigned, 0),
    };
    let (whole, fraction) = mantissa.split_once('.').unwrap_or((mantissa, ""));
    let scale = fraction.len() as i64 - i64::from(exp);
    // Keep the significant digits in the two original slices. The scale
    // includes leading fractional zeroes even when the integer part is zero.
    let whole = whole.trim_start_matches('0');
    let fraction = if whole.is_empty() { fraction.trim_start_matches('0') } else { fraction };
    let digits = whole.len() + fraction.len();
    let point = digits as i64 - scale;
    if scale > 16_383 || (digits != 0 && point > 131_072) {
        return Err(Error::NumberRange);
    }
    if digits != 0 && raw.starts_with('-') {
        out.push('-');
    }
    if digits == 0 || point <= 0 {
        out.push('0');
        if scale > 0 {
            out.push('.');
            out.extend(std::iter::repeat_n('0', (scale - digits as i64) as usize));
            out.push_str(whole);
            out.push_str(fraction);
        }
    } else if scale <= 0 {
        out.push_str(whole);
        out.push_str(fraction);
        out.extend(std::iter::repeat_n('0', (-scale) as usize));
    } else {
        // The new point can fall on either side of the input point.
        let point = point as usize;
        let (left, right) = whole.split_at(point.min(whole.len()));
        let (prefix, suffix) = fraction.split_at(point.saturating_sub(whole.len()));
        out.push_str(left);
        out.push_str(prefix);
        out.push('.');
        out.push_str(right);
        out.push_str(suffix);
    }
    Ok(())
}

/// Uncompressed PostgreSQL datum length of a normalized jsonb value. Object
/// keys precede all values, with one four-byte JEntry for each key and value.
/// Root scalars are stored in a one-element container.
pub fn binary_size(input: &str) -> Result<usize, Error> {
    jsonb::Node::root(&jsonb::encode(input)?)?.pg_size()
}

// Numeric groups four decimal digits per base-10000 digit. Leading and
// trailing zero groups are omitted but the declared scale affects the header.
fn numeric_size(raw: &str) -> usize {
    let raw = raw.trim_start_matches('-');
    let (whole, fraction) = raw.split_once('.').unwrap_or((raw, ""));
    let mut digits = whole.as_bytes().rchunks(4).rev().chain(fraction.as_bytes().chunks(4));
    let nonzero = |group: &[u8]| group.iter().any(|&c| c != b'0');
    let (weight, count) = match digits.position(nonzero) {
        Some(i) => {
            let weight = whole.len().div_ceil(4) as i32 - 1 - i as i32;
            let count = 1 + digits.enumerate().filter(|(_, group)| nonzero(group))
                .map(|(i, _)| i + 1).last().unwrap_or(0);
            (weight, count)
        }
        None => (0, 0),
    };
    let short = fraction.len() <= 63 && (-64..=63).contains(&weight);
    (if short { 6 } else { 8 }) + 2 * count
}

/// Compare decoded names within each object. Nested objects start a new
/// namespace even when siblings use the same keys.
pub fn has_unique_keys(input: &str) -> Result<bool, Error> {
    use std::collections::HashSet;
    let mut scopes: Vec<HashSet<String>> = Vec::new();
    let mut unique = true;
    syntax::parse(input, usize::MAX, false, |event,depth,raw| {
        match event {
            syntax::Event::Key(_) => {
                scopes.resize_with(depth, HashSet::new);
                unique &= scopes[depth-1].insert(escape::unquote(raw)?.into_owned());
            }
            syntax::Event::Container { .. } => scopes.truncate(depth),
            _=>{}
        }
        Ok(())
    })?;
    Ok(unique)
}
