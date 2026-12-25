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

//! Split a PostgreSQL record without losing quoted empty strings or escapes.
#[derive(Debug, Clone, Copy)]
pub struct InvalidRecord;

pub fn parse(input: &[u8]) -> Result<Vec<Option<Vec<u8>>>, InvalidRecord> {
    let body = input
        .strip_prefix(b"(")
        .and_then(|s| s.strip_suffix(b")"))
        .ok_or(InvalidRecord)?;
    parse_fields(body)
}

pub fn parse_typed(input: &[u8], width: usize) -> Result<Vec<Option<Vec<u8>>>, &'static str> {
    let raw = input.trim_ascii();
    let rest = raw.strip_prefix(b"(").ok_or("Missing left parenthesis.")?;
    let mut quoted = false;
    let mut escaped = false;
    let mut end = None;
    for (i, &byte) in rest.iter().enumerate() {
        if escaped {
            escaped = false;
            continue;
        }
        match byte {
            b'\\' => escaped = true,
            b'"' => quoted = !quoted,
            b')' if !quoted => {
                end = Some(i);
                break;
            }
            _ => {}
        }
    }
    let end = end.ok_or("Unexpected end of input.")?;
    let fields = if end == 0 && width == 0 {
        Vec::new()
    } else {
        parse_fields(&rest[..end]).map_err(|_| "Unexpected end of input.")?
    };
    match fields.len().cmp(&width) {
        std::cmp::Ordering::Less => Err("Too few columns."),
        std::cmp::Ordering::Greater => Err("Too many columns."),
        _ if end + 1 != rest.len() => Err("Junk after right parenthesis."),
        _ => Ok(fields),
    }
}

/// Record fields and range bounds use the same double-quote and escape rules.
pub fn parse_fields(body: &[u8]) -> Result<Vec<Option<Vec<u8>>>, InvalidRecord> {
    let mut fields = Vec::new();
    let mut chars = body.iter().copied().peekable();
    loop {
        let mut value = Vec::new();
        let mut quoted = false;
        let mut present = false;
        let mut more = false;
        while let Some(b) = chars.next() {
            match b {
                b',' if !quoted => {
                    more = true;
                    break;
                }
                b'\\' => value.push(chars.next().ok_or(InvalidRecord)?),
                b'"' if quoted && chars.next_if_eq(&b'"').is_some() => value.push(b'"'),
                b'"' => quoted = !quoted,
                b'(' | b')' if !quoted => return Err(InvalidRecord),
                b => value.push(b),
            }
            present = true;
        }
        if quoted {
            return Err(InvalidRecord);
        }
        fields.push(present.then_some(value));
        if !more {
            break;
        }
    }
    Ok(fields)
}
