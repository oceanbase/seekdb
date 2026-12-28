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

mod array_cursor;
pub use array_cursor::ArrayCursor;
mod assignment;
pub use assignment::{assign, AssignmentError};
mod containment;
pub mod jsonpath;
mod escape;
mod syntax;
pub use syntax::{exceeds_stack_budget, syntax_detail};
pub use escape::EscapeError;
mod ordering;
pub use ordering::compare;
mod mutation;
pub use mutation::{delete_key, delete_keys, delete_index, delete_path, insert_path, set_path, MutationError};
pub use containment::{contains, entries, equal, path_keys};

use serde::de::{Deserializer, MapAccess, Visitor};
use serde_json::value::RawValue;
use std::collections::BTreeMap;

#[derive(Debug)]
pub enum Error {
    Syntax,
    Escape { kind: EscapeError, end: usize },
    NullCharacter,
    NumberRange,
    Depth,
}

impl From<serde_json::Error> for Error {
    fn from(_: serde_json::Error) -> Self {
        Self::Syntax
    }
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
        escape::check(input, true)?;
    }
    let root: &RawValue = serde_json::from_str(input)?;
    extract_value(child(root, key, jsonb)?, text)
}

/// Traverse raw slices to preserve JSON spelling and JSONB numeric precision. An empty path
/// selects the root, while a missing or SQL NULL step yields SQL NULL.
pub fn extract_path(input: &str, path: &[Option<String>], text: bool) -> Result<Option<String>, Error> {
    escape::check(input, true)?;
    let mut current: &RawValue = serde_json::from_str(input)?;
    for step in path {
        let Some(key) = step.as_deref() else { return Ok(None) };
        let selector = match current.get().as_bytes()[0] {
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

fn child<'a>(root: &'a RawValue, key: Subscript<'_>, jsonb: bool) -> Result<Option<&'a RawValue>, Error> {
    let raw = root.get();
    Ok(match (raw.as_bytes()[0], key) {
        (b'{', Subscript::Field(key)) => serde_json::Deserializer::from_str(raw)
            .deserialize_map(ObjectFields)?
            .into_iter()
            .rev()
            .find_map(|(name, value)| (name == key).then_some(value)),
        (b'[', Subscript::Element(index)) => {
            let items: Vec<&RawValue> = serde_json::from_str(raw)?;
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
        (_, Subscript::Element(0 | -1)) if jsonb => Some(root),
        _ => None,
    })
}

fn extract_value(child: Option<&RawValue>, text: bool) -> Result<Option<String>, Error> {
    match child.map(RawValue::get) {
        None => Ok(None),
        Some("null") if text => Ok(None),
        Some(s) if text && s.starts_with('"') => Ok(Some(serde_json::from_str(s)?)),
        Some(s) => Ok(Some(s.to_owned())),
    }
}

/// Borrow the original JSON tokens, including the spelling of numbers
/// and any duplicate keys in nested objects.
pub fn array_elements(input: &str) -> Result<Vec<&str>, Error> {
    let items: Vec<&RawValue> = serde_json::from_str(input)?;
    Ok(items.into_iter().map(RawValue::get).collect())
}

/// Return raw elements or their text values. A JSON null is SQL NULL
/// only for the text variants.
pub fn array_entries(input: &str, text: bool) -> Result<Vec<Option<String>>, Error> {
    let items: Vec<&RawValue> = serde_json::from_str(input)?;
    items.into_iter().map(|item| extract_value(Some(item), text)).collect()
}

/// Count only top-level elements without allocating an array or parsing
/// individual numbers into a machine numeric type.
pub fn array_length(input: &str) -> Result<usize, Error> {
    struct Length;
    impl<'de> Visitor<'de> for Length {
        type Value = usize;

        fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("JSON array")
        }

        fn visit_seq<A: serde::de::SeqAccess<'de>>(self, mut seq: A) -> Result<usize, A::Error> {
            let mut n = 0;
            while seq.next_element::<serde::de::IgnoredAny>()?.is_some() {
                n += 1;
            }
            Ok(n)
        }
    }
    Ok(serde_json::Deserializer::from_str(input).deserialize_seq(Length)?)
}

pub enum ObjectOutput {
    Keys,
    Text,
    Jsonb,
}

/// Normalized JSONB has unique keys in PostgreSQL order. Keep raw value
/// tokens for jsonb_each, including JSON null and arbitrary precision numbers.
pub fn object_entries(input: &str, output: ObjectOutput) -> Result<Vec<(String, Option<String>)>, Error> {
    serde_json::Deserializer::from_str(input).deserialize_map(ObjectFields)?
        .into_iter().map(|(name, raw)| {
            let value = match output {
                ObjectOutput::Keys => None,
                ObjectOutput::Text => extract_value(Some(raw), true)?,
                ObjectOutput::Jsonb => Some(raw.get().to_owned()),
            };
            Ok((name, value))
        }).collect()
}

/// PostgreSQL tests only top-level keys and string array elements. JSONB
/// stores a scalar string as a one-element raw scalar array.
pub fn exists(input: &str, key: &str) -> Result<bool, Error> {
    let root: &RawValue = serde_json::from_str(input)?;
    let raw = root.get();
    match raw.as_bytes()[0] {
        b'{' => Ok(serde_json::Deserializer::from_str(raw).deserialize_map(ObjectFields)?
            .iter().any(|(name, _)| name == key)),
        b'[' => {
            for item in serde_json::from_str::<Vec<&RawValue>>(raw)? {
                if item.get().starts_with('"') && serde_json::from_str::<String>(item.get())? == key {
                    return Ok(true);
                }
            }
            Ok(false)
        }
        b'"' => Ok(serde_json::from_str::<String>(raw)? == key),
        _ => Ok(false),
    }
}

/// A PostgreSQL json datum is validated text. In particular, an exponent
/// outside the machine floating-point range is still syntactically valid.
pub fn validate(input: &str) -> Result<(), Error> {
    if serde_json::from_str::<&RawValue>(input).is_err() {
        escape::check(input, false)?;
        return Err(Error::Syntax);
    }
    Ok(())
}

/// Check each object independently while duplicate fields are still visible.
/// JSONB normalization would discard all but the last occurrence of a key.
pub fn unique_keys(input: &str) -> Result<bool, Error> {
    let mut pending = vec![serde_json::from_str::<&RawValue>(input)?];
    while let Some(item) = pending.pop() {
        let raw = item.get();
        match raw.as_bytes()[0] {
            b'{' => {
                let mut keys = std::collections::HashSet::new();
                for (key, child) in serde_json::Deserializer::from_str(raw).deserialize_map(ObjectFields)? {
                    if !keys.insert(key) { return Ok(false); }
                    pending.push(child);
                }
            }
            b'[' => pending.extend(serde_json::from_str::<Vec<&RawValue>>(raw)?),
            _ => {}
        }
    }
    Ok(true)
}

pub fn normalize(input: &str) -> Result<String, Error> {
    render(input, StripNulls::None, true).or_else(|error| {
        escape::check(input, true)?;
        Err(error)
    })
}

/// Concatenation merges only the top level. Keep the raw numeric tokens
/// and let the JSONB renderer apply rightmost-key precedence and ordering.
pub fn concat(left: &str, right: &str) -> Result<String, Error> {
    let left = serde_json::from_str::<&RawValue>(left)?.get();
    let right = serde_json::from_str::<&RawValue>(right)?.get();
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
    None,
    Objects,
    ObjectsAndArrays,
}

pub fn strip_nulls(input: &str, arrays: bool) -> Result<String, Error> {
    render(input, if arrays { StripNulls::ObjectsAndArrays } else { StripNulls::Objects }, true)
}

pub fn strip_text_nulls(input: &str, arrays: bool) -> Result<String, Error> {
    escape::check(input, true)?;
    render(input, if arrays { StripNulls::ObjectsAndArrays } else { StripNulls::Objects }, false)
}

fn render(input: &str, strip_nulls: StripNulls, binary: bool) -> Result<String, Error> {
    let raw: &RawValue = serde_json::from_str(input)?;
    let mut output = String::new();
    write_value(raw, &mut output, 0, strip_nulls, binary)?;
    Ok(output)
}

/// Append one string including JSON quotes and escapes.
pub fn quoted(text: &str, out: &mut String) -> Result<(), Error> {
    if text.contains('\0') {
        return Err(Error::NullCharacter);
    }
    out.push_str(&serde_json::to_string(text)?);
    Ok(())
}

// Keep repeated keys until their values have been checked. An invalid
// Unicode escape or numeric overflow is still an error in a superseded key.
struct ObjectFields;

impl<'de> Visitor<'de> for ObjectFields {
    type Value = Vec<(String, &'de RawValue)>;

    fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("JSON object")
    }

    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
        let mut fields = Vec::new();
        while let Some(entry) = map.next_entry()? {
            fields.push(entry);
        }
        Ok(fields)
    }
}

fn write_value(value: &RawValue, out: &mut String, depth: u32, strip_nulls: StripNulls, binary: bool) -> Result<(), Error> {
    if depth > super::DEFAULT_MAX_DEPTH {
        return Err(Error::Depth);
    }
    let raw = value.get();
    match raw.as_bytes()[0] {
        b'{' if !binary => {
            // Text JSON retains duplicate keys and the original numeric tokens.
            let fields = serde_json::Deserializer::from_str(raw).deserialize_map(ObjectFields)?;
            out.push('{');
            let mut first = true;
            for (key, child) in fields {
                if child.get() == "null" && strip_nulls != StripNulls::None { continue; }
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
            let fields = serde_json::Deserializer::from_str(raw).deserialize_map(ObjectFields)?;
            let mut normalized = BTreeMap::new();
            for (key, child) in fields {
                let mut value = String::new();
                write_value(child, &mut value, depth + 1, strip_nulls, binary)?;
                normalized.insert((key.len(), key), value);
            }
            if strip_nulls != StripNulls::None {
                normalized.retain(|_, value| value != "null");
            }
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
            let items: Vec<&RawValue> = serde_json::from_str(raw)?;
            out.push('[');
            let items = items.into_iter().filter(|item| {
                strip_nulls != StripNulls::ObjectsAndArrays || item.get() != "null"
            });
            for (i, child) in items.enumerate() {
                if i > 0 {
                    out.push_str(if binary { ", " } else { "," });
                }
                write_value(child, out, depth + 1, strip_nulls, binary)?;
            }
            out.push(']');
        }
        b'"' => quoted(&serde_json::from_str::<String>(raw)?, out)?,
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
    let (_, fraction) = mantissa.split_once('.').unwrap_or((mantissa, ""));
    let scale = fraction.len() as i64 - i64::from(exp);
    let digits = mantissa.replace('.', "");
    let significant = digits.trim_start_matches('0');
    let point = significant.len() as i64 - scale;
    if scale > 16_383 || (!significant.is_empty() && point > 131_072) {
        return Err(Error::NumberRange);
    }
    if significant.is_empty() {
        out.push('0');
        if scale > 0 {
            out.push('.');
            out.extend(std::iter::repeat_n('0', scale as usize));
        }
        return Ok(());
    }
    if raw.starts_with('-') {
        out.push('-');
    }
    if point <= 0 {
        out.push_str("0.");
        out.extend(std::iter::repeat_n('0', (-point) as usize));
        out.push_str(significant);
    } else if scale <= 0 {
        out.push_str(significant);
        out.extend(std::iter::repeat_n('0', (-scale) as usize));
    } else {
        let (before, after) = significant.split_at(point as usize);
        out.push_str(before);
        out.push('.');
        out.push_str(after);
    }
    Ok(())
}

/// Uncompressed PostgreSQL datum length of a normalized jsonb value. Object
/// keys precede all values, with one four-byte JEntry for each key and value.
/// Root scalars are stored in a one-element container.
pub fn binary_size(input: &str) -> Result<usize, Error> {
    let raw: &RawValue = serde_json::from_str(input)?;
    let start = if matches!(raw.get().as_bytes()[0], b'{' | b'[') { 4 } else { 12 };
    end_offset(raw, start, 0)
}

/// The keyvalue() method exposes container identities relative to the
/// start of the root JsonbContainer, excluding the varlena header.
pub fn binary_children(input: &str, base: u64) -> Result<Vec<(Option<String>, &str, u64)>, Error> {
    let (mut offset,fields) = if input.starts_with('{') {
        let members = serde_json::Deserializer::from_str(input).deserialize_map(ObjectFields)?;
        let header = 4 + 8 * members.len() + members.iter().map(|(k,_)| k.len()).sum::<usize>();
        (header, members.into_iter().map(|(k,v)| (Some(k),v)).collect::<Vec<_>>())
    } else {
        let array: Vec<&RawValue> = serde_json::from_str(input)?;
        (4 + 4 * array.len(), array.into_iter().map(|v| (None,v)).collect())
    };
    let mut elements = Vec::with_capacity(fields.len());
    for (key,child) in fields {
        let id = base + offset.next_multiple_of(4) as u64;
        elements.push((key,child.get(),id));
        offset = end_offset(child,offset,1)?;
    }
    Ok(elements)
}

fn end_offset(value: &RawValue, offset: usize, depth: u32) -> Result<usize, Error> {
    if depth > super::DEFAULT_MAX_DEPTH {
        return Err(Error::Depth);
    }
    let raw = value.get();
    match raw.as_bytes()[0] {
        b'{' => {
            let fields = serde_json::Deserializer::from_str(raw).deserialize_map(ObjectFields)?;
            let mut end = offset.next_multiple_of(4) + 4 + fields.len() * 8;
            end += fields.iter().map(|(key, _)| key.len()).sum::<usize>();
            for (_, child) in fields {
                end = end_offset(child, end, depth + 1)?;
            }
            Ok(end)
        }
        b'[' => {
            let items: Vec<&RawValue> = serde_json::from_str(raw)?;
            let mut end = offset.next_multiple_of(4) + 4 + items.len() * 4;
            for child in items {
                end = end_offset(child, end, depth + 1)?;
            }
            Ok(end)
        }
        b'"' => Ok(offset + serde_json::from_str::<String>(raw)?.len()),
        b't' | b'f' | b'n' => Ok(offset),
        _ => Ok(offset.next_multiple_of(4) + numeric_size(raw)),
    }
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
