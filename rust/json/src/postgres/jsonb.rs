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

//! Versioned, self-contained JSONB. Container entries are little-endian end
//! offsets relative to the payload. Objects store sorted keys before values.
//! Scalars retain their exact JSON spelling so reading a decimal never rounds it.
use super::{Error, ObjectFields, Subscript};
use serde::Deserializer;
use serde_json::value::RawValue;
use std::collections::BTreeMap;

const VERSION: u8 = 1;
const NULL: u8 = 0;
const FALSE: u8 = 1;
const TRUE: u8 = 2;
const NUMBER: u8 = 3;
const STRING: u8 = 4;
const ARRAY: u8 = 5;
const OBJECT: u8 = 6;

fn word(bytes: &[u8], at: usize) -> Result<usize, Error> {
    let raw = bytes
        .get(at..)
        .and_then(|b| b.first_chunk())
        .ok_or(Error::Syntax)?;
    Ok(u32::from_le_bytes(*raw) as usize)
}

fn size(n: usize) -> Result<[u8; 4], Error> {
    Ok(u32::try_from(n)
        .map_err(|_| Error::NumberRange)?
        .to_le_bytes())
}

pub fn encode(input: &str) -> Result<Vec<u8>, Error> {
    let mut out = vec![VERSION];
    let result = serde_json::from_str::<&RawValue>(input)
        .map_err(Error::from)
        .and_then(|root| write(root, &mut out, 0));
    if let Err(e) = result {
        super::escape::check(input, true)?;
        return Err(e);
    }
    Ok(out)
}

struct Directory {
    slot: usize,
    base: usize,
}

impl Directory {
    fn start(out: &mut Vec<u8>, kind: u8, count: usize) -> Result<Self, Error> {
        out.push(kind);
        out.extend_from_slice(&size(count)?);
        let slot = out.len();
        let width = if kind == OBJECT { 8 } else { 4 };
        let base = slot + width * count;
        out.resize(base, 0);
        Ok(Self { slot, base })
    }

    fn finish_child(&mut self, out: &mut [u8]) -> Result<(), Error> {
        let end = size(out.len() - self.base)?;
        out[self.slot..self.slot + 4].copy_from_slice(&end);
        self.slot += 4;
        Ok(())
    }
}

fn write(value: &RawValue, out: &mut Vec<u8>, depth: u32) -> Result<(), Error> {
    if depth > crate::DEFAULT_MAX_DEPTH {
        return Err(Error::Depth);
    }
    let raw = value.get();
    match raw.as_bytes()[0] {
        b'{' => {
            let fields = serde_json::Deserializer::from_str(raw).deserialize_map(ObjectFields)?;
            let mut sorted = BTreeMap::new();
            for (key, child) in fields {
                if key.contains('\0') {
                    return Err(Error::NullCharacter);
                }
                if let Some(previous) = sorted.insert((key.len(), key), child) {
                    // An invalid overwritten value must still reject the input.
                    let mark = out.len();
                    write(previous, out, depth + 1)?;
                    out.truncate(mark);
                }
            }
            let mut dir = Directory::start(out, OBJECT, sorted.len())?;
            for (_, key) in sorted.keys() {
                out.extend_from_slice(key.as_bytes());
                dir.finish_child(out)?;
            }
            for child in sorted.into_values() {
                write(child, out, depth + 1)?;
                dir.finish_child(out)?;
            }
        }
        b'[' => {
            let items = serde_json::from_str::<Vec<&RawValue>>(raw)?;
            let mut dir = Directory::start(out, ARRAY, items.len())?;
            for child in items {
                write(child, out, depth + 1)?;
                dir.finish_child(out)?;
            }
        }
        b'n' => out.push(NULL),
        b'f' => out.push(FALSE),
        b't' => out.push(TRUE),
        b'"' => {
            out.push(STRING);
            let s: std::borrow::Cow<'_, str> = serde_json::from_str(raw)?;
            if s.contains('\0') {
                return Err(Error::NullCharacter);
            }
            serde_json::to_writer(out, &s)?;
        }
        _ => {
            out.push(NUMBER);
            let mut n = String::new();
            super::write_number(raw, &mut n)?;
            out.extend_from_slice(n.as_bytes());
        }
    }
    Ok(())
}

#[derive(Clone, Copy, Debug)]
pub struct Node<'a> {
    tag: u8,
    data: &'a [u8],
    count: usize,
}

impl<'a> Node<'a> {
    pub fn root(bytes: &'a [u8]) -> Result<Self, Error> {
        Self::read(bytes.strip_prefix(&[VERSION]).ok_or(Error::Syntax)?)
    }

    fn read(raw: &'a [u8]) -> Result<Self, Error> {
        let (&tag, data) = raw.split_first().ok_or(Error::Syntax)?;
        let count = match tag {
            ARRAY | OBJECT => {
                let n = word(data, 0)?;
                let width = if tag == OBJECT { 8 } else { 4 };
                if n > (data.len() - 4) / width {
                    return Err(Error::Syntax);
                }
                n
            }
            NULL | FALSE | TRUE if data.is_empty() => 0,
            NUMBER | STRING if !data.is_empty() => 0,
            _ => return Err(Error::Syntax),
        };
        Ok(Self { tag, data, count })
    }

    pub fn kind(self) -> &'static str {
        match self.tag {
            OBJECT => "object",
            ARRAY => "array",
            STRING => "string",
            NUMBER => "number",
            NULL => "null",
            _ => "boolean",
        }
    }

    pub fn count(self) -> usize {
        self.count
    }

    pub fn scalar(self) -> Result<Option<&'a str>, Error> {
        Ok(match self.tag {
            OBJECT | ARRAY => None,
            NULL => Some("null"),
            FALSE => Some("false"),
            TRUE => Some("true"),
            _ => Some(std::str::from_utf8(self.data).map_err(|_| Error::Syntax)?),
        })
    }

    fn entry(self, i: usize) -> Result<&'a [u8], Error> {
        let slots = if self.tag == OBJECT {
            self.count * 2
        } else {
            self.count
        };
        if i >= slots {
            return Err(Error::Syntax);
        }
        let start = if i == 0 { 0 } else { word(self.data, i * 4)? };
        let end = word(self.data, (i + 1) * 4)?;
        self.data[4 + slots * 4..]
            .get(start..end)
            .ok_or(Error::Syntax)
    }

    pub fn key(self, index: usize) -> Result<&'a str, Error> {
        if self.tag != OBJECT || index >= self.count {
            return Err(Error::Syntax);
        }
        std::str::from_utf8(self.entry(index)?).map_err(|_| Error::Syntax)
    }

    pub fn child(self, i: usize) -> Result<Self, Error> {
        if i >= self.count {
            return Err(Error::Syntax);
        }
        Self::read(self.entry(if self.tag == OBJECT {
            self.count + i
        } else {
            i
        })?)
    }

    pub fn get(self, selector: Subscript<'_>) -> Result<Option<Self>, Error> {
        match selector {
            Subscript::Field(key) if self.tag == OBJECT => {
                let (mut lo, mut hi) = (0, self.count);
                while lo < hi {
                    let mid = lo + (hi - lo) / 2;
                    let s = self.key(mid)?;
                    match (s.len(), s).cmp(&(key.len(), key)) {
                        std::cmp::Ordering::Equal => return self.child(mid).map(Some),
                        std::cmp::Ordering::Less => lo = mid + 1,
                        std::cmp::Ordering::Greater => hi = mid,
                    }
                }
                Ok(None)
            }
            Subscript::Element(i) if self.tag == ARRAY => {
                let i = if i < 0 { self.count as i64 + i } else { i };
                if (0..self.count as i64).contains(&i) {
                    self.child(i as usize).map(Some)
                } else {
                    Ok(None)
                }
            }
            _ => Ok(None),
        }
    }

    /// A text path segment is interpreted relative to its current parent.
    /// In particular, an integer-looking object key is still a field name.
    pub fn at(self, key: &str) -> Result<Option<Self>, Error> {
        match self.tag {
            OBJECT => self.get(Subscript::Field(key)),
            ARRAY => {
                let Ok(i) = key
                    .trim_start_matches(|c: char| c.is_ascii_whitespace())
                    .parse::<i32>()
                else {
                    return Ok(None);
                };
                self.get(Subscript::Element(i64::from(i)))
            }
            _ => Ok(None),
        }
    }

    pub fn exists(self, key: &str) -> Result<bool, Error> {
        match self.tag {
            OBJECT => Ok(self.get(Subscript::Field(key))?.is_some()),
            ARRAY => {
                for i in 0..self.count {
                    let item = self.child(i)?;
                    if item.tag == STRING && item.exists(key)? {
                        return Ok(true);
                    }
                }
                Ok(false)
            }
            STRING => Ok(serde_json::from_slice::<String>(self.data)? == key),
            _ => Ok(false),
        }
    }

    pub fn extract_text(self) -> Result<Option<String>, Error> {
        match self.tag {
            NULL => Ok(None),
            STRING => Ok(Some(serde_json::from_slice(self.data)?)),
            _ => self.text().map(Some),
        }
    }

    /// PostgreSQL's uncompressed size is observable through pg_column_size
    /// and the IDs produced by keyvalue(). Its JEntries precede all values,
    /// and numeric and nested container data begin on four-byte boundaries.
    pub fn pg_size(self) -> Result<usize, Error> {
        self.pg_end(if matches!(self.tag, OBJECT | ARRAY) {
            4
        } else {
            12
        })
    }

    pub fn pg_values_start(self, offset: usize) -> Result<usize, Error> {
        let header = offset.next_multiple_of(4) + 4;
        match self.tag {
            OBJECT => {
                let keys = if self.count == 0 {
                    0
                } else {
                    word(self.data, self.count * 4)?
                };
                Ok(header + self.count * 8 + keys)
            }
            ARRAY => Ok(header + self.count * 4),
            _ => Err(Error::Syntax),
        }
    }

    pub fn pg_end(self, offset: usize) -> Result<usize, Error> {
        self.pg_end_at(offset, 0)
    }

    fn pg_end_at(self, offset: usize, depth: u32) -> Result<usize, Error> {
        if depth > crate::DEFAULT_MAX_DEPTH {
            return Err(Error::Depth);
        }
        match self.tag {
            OBJECT | ARRAY => {
                let mut end = self.pg_values_start(offset)?;
                for i in 0..self.count {
                    end = self.child(i)?.pg_end_at(end, depth + 1)?;
                }
                Ok(end)
            }
            NUMBER => Ok(offset.next_multiple_of(4)
                + super::numeric_size(self.scalar()?.ok_or(Error::Syntax)?)),
            STRING => Ok(offset + serde_json::from_slice::<String>(self.data)?.len()),
            _ => Ok(offset),
        }
    }

    pub fn to_bytes(self) -> Vec<u8> {
        let mut out = Vec::with_capacity(self.data.len() + 2);
        out.extend_from_slice(&[VERSION, self.tag]);
        out.extend_from_slice(self.data);
        out
    }

    pub fn text(self) -> Result<String, Error> {
        let mut out = String::new();
        self.render(&mut out, 0)?;
        Ok(out)
    }

    fn render(self, out: &mut String, depth: u32) -> Result<(), Error> {
        if depth > crate::DEFAULT_MAX_DEPTH {
            return Err(Error::Depth);
        }
        if let Some(s) = self.scalar()? {
            out.push_str(s);
            return Ok(());
        }
        let object = self.tag == OBJECT;
        out.push(if object { '{' } else { '[' });
        for i in 0..self.count {
            if i > 0 {
                out.push_str(", ");
            }
            if object {
                super::quoted(self.key(i)?, out)?;
                out.push_str(": ");
            }
            self.child(i)?.render(out, depth + 1)?;
        }
        out.push(if object { '}' } else { ']' });
        Ok(())
    }
}

/// Within a generated keyvalue() object the fields in storage order are
/// "id", "key", "value". Only the last can itself contain another object.
pub fn pair_value_offset(id: &str, key: &str) -> usize {
    let header = 4usize + 3 * 8 + "idkeyvalue".len();
    (header.next_multiple_of(4) + super::numeric_size(id) + key.len()).next_multiple_of(4)
}
