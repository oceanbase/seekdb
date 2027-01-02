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
mod builder;
mod ordering;
pub use ordering::{compare, UnsignedInteger};
use super::{Error, Subscript};
pub use builder::{encode, encode_with_budget, Scalar, ScalarBuilder};

const VERSION: u8 = 2;

// A wide container stores the canonical text length after its last end
// offset. Limit the extra space to one word per 32 or more children.
// Small objects stay compact even inside a large array of records.
const SIZED_CONTAINER: usize = 32;

fn payload_start(count: usize, slots: usize) -> usize {
    (1 + slots + usize::from(count >= SIZED_CONTAINER)) * 4
}

const NULL: u8 = 0;
const FALSE: u8 = 1;
const TRUE: u8 = 2;
const NUMBER: u8 = 3;
const STRING: u8 = 4;
const ARRAY: u8 = 5;
const OBJECT: u8 = 6;

#[inline]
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

#[derive(Clone, Copy, Debug)]
pub struct Node<'a> {
    tag: u8,
    data: &'a [u8],
    count: usize,
}

/// A suspended traversal can retain this span instead of borrowing the
/// document or copying the subtree. Resume against the same binary image.
#[derive(Clone, Copy)]
pub struct Position {
    start: usize,
    end: usize,
}

impl Position {
    #[inline]
    pub fn resume(self, image: &[u8]) -> Result<Node<'_>, Error> {
        Node::read(image.get(self.start..self.end).ok_or(Error::Syntax)?)
    }
}

enum Visit<'a> {
    Value(Node<'a>),
    Child(Node<'a>, usize),
    End(Node<'a>),
}

impl<'a> Node<'a> {
    pub fn root(bytes: &'a [u8]) -> Result<Self, Error> {
        Self::read(bytes.strip_prefix(&[VERSION]).ok_or(Error::Syntax)?)
    }

    #[inline]
    pub fn position(self, image: &[u8]) -> Result<Position, Error> {
        let range = image.subslice_range(self.data).ok_or(Error::Syntax)?;
        Ok(Position {
            start: range.start.checked_sub(1).ok_or(Error::Syntax)?,
            end: range.end,
        })
    }

    #[inline]
    fn read(raw: &'a [u8]) -> Result<Self, Error> {
        let (&tag, data) = raw.split_first().ok_or(Error::Syntax)?;
        let count = match tag {
            ARRAY | OBJECT => {
                let n = word(data, 0)?;
                let width = if tag == OBJECT { 8 } else { 4 };
                if n > (data.len() - 4) / width {
                    return Err(Error::Syntax);
                }
                if n >= SIZED_CONTAINER {
                    let end = word(data, n * width)?;
                    let start = payload_start(n, n * (width / 4));
                    let len = word(data, start - 4)?;
                    // Each child needs at least one byte, plus delimiters
                    // and separators. An escaped key expands at most 6x.
                    if data.len().checked_sub(start) != Some(end)
                        || len < n * 3
                        || len > data.len().saturating_mul(6)
                    {
                        return Err(Error::Syntax);
                    }
                }
                n
            }
            NULL | FALSE | TRUE if data.is_empty() => 0,
            NUMBER | STRING if !data.is_empty() => 0,
            _ => return Err(Error::Syntax),
        };
        Ok(Self { tag, data, count })
    }

    #[inline]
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

    #[inline]
    pub fn count(self) -> usize {
        self.count
    }

    #[inline]
    pub fn scalar(self) -> Result<Option<&'a str>, Error> {
        Ok(match self.tag {
            OBJECT | ARRAY => None,
            NULL => Some("null"),
            FALSE => Some("false"),
            TRUE => Some("true"),
            _ => Some(std::str::from_utf8(self.data).map_err(|_| Error::Syntax)?),
        })
    }

    #[inline]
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
        self.data[payload_start(self.count, slots)..]
            .get(start..end)
            .ok_or(Error::Syntax)
    }

    pub fn key(self, index: usize) -> Result<&'a str, Error> {
        if self.tag != OBJECT || index >= self.count {
            return Err(Error::Syntax);
        }
        std::str::from_utf8(self.entry(index)?).map_err(|_| Error::Syntax)
    }

    #[inline]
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

    /// Search the sorted directory with a decoded key. A compiled path
    /// already checked the UTF-8 when it recorded the key's byte span.
    #[inline]
    pub fn member(self, key: &[u8]) -> Result<Option<Self>, Error> {
        if self.tag != OBJECT {
            return Ok(None);
        }
        // A short directory fits in a few words. Read its end offsets
        // sequentially and compare bytes only for keys of the right length.
        // A larger object still needs logarithmic search.
        if self.count <= 4 {
            let payload = &self.data[payload_start(self.count, 2 * self.count)..];
            let mut start = 0;
            for index in 0..self.count {
                let end = word(self.data, (index + 1) * 4)?;
                let name = payload.get(start..end).ok_or(Error::Syntax)?;
                if name.len() > key.len() {
                    break;
                }
                if name == key {
                    return self.child(index).map(Some);
                }
                start = end;
            }
            return Ok(None);
        }
        let (mut lo, mut hi) = (0, self.count);
        while lo < hi {
            let mid = lo + (hi - lo) / 2;
            let s = self.entry(mid)?;
            match (s.len(), s).cmp(&(key.len(), key)) {
                std::cmp::Ordering::Equal => return self.child(mid).map(Some),
                std::cmp::Ordering::Less => lo = mid + 1,
                std::cmp::Ordering::Greater => hi = mid,
            }
        }
        Ok(None)
    }

    #[inline]
    pub fn get(self, selector: Subscript<'_>) -> Result<Option<Self>, Error> {
        match selector {
            Subscript::Field(key) => self.member(key.as_bytes()),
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
            STRING => Ok(self.string()? == key),
            _ => Ok(false),
        }
    }

    pub fn extract_text(self) -> Result<Option<std::borrow::Cow<'a, str>>, Error> {
        use std::borrow::Cow;
        Ok(match self.tag {
            NULL => None,
            STRING => Some(self.string()?),
            ARRAY | OBJECT => Some(Cow::Owned(self.text()?)),
            _ => self.scalar()?.map(Cow::Borrowed),
        })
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

    pub fn pg_end(self, mut offset: usize) -> Result<usize, Error> {
        self.walk(
            |_| true,
            |event| {
                if let Visit::Value(node) = event {
                    offset = match node.tag {
                        OBJECT | ARRAY => node.pg_values_start(offset)?,
                        NUMBER => {
                            offset.next_multiple_of(4)
                                + super::numeric_size(node.scalar()?.ok_or(Error::Syntax)?)
                        }
                        STRING => offset + node.string()?.len(),
                        _ => offset,
                    };
                }
                Ok(())
            },
        )?;
        Ok(offset)
    }

    fn string(self) -> Result<std::borrow::Cow<'a, str>, Error> {
        let raw = self.scalar()?.ok_or(Error::Syntax)?;
        super::escape::unquote(raw)
    }

    pub fn encoded_len(self) -> usize {
        self.data.len() + 2 // version and tag
    }

    pub fn to_bytes(self) -> Vec<u8> {
        let mut out = Vec::with_capacity(self.encoded_len());
        out.extend_from_slice(&[VERSION, self.tag]);
        out.extend_from_slice(self.data);
        out
    }

    /// Gather selected siblings in result order. The input directory already
    /// delimits each encoded value, including nested objects and decimals.
    /// Return None if the binary result needs more space than the caller has.
    pub fn select_elements(self, indices: &[u32], budget: usize) -> Result<Option<Vec<u8>>, Error> {
        if self.tag != ARRAY {
            return Err(Error::Syntax);
        }
        let count = indices.len();
        let header = 2 + payload_start(count, count);
        let mut len = header;
        // For a dense, ordered subset the parent already has the total
        // display length. Visit only the omitted subtrees to adjust it.
        // A nonempty result loses one separator per omitted value.
        let dense = self.count >= SIZED_CONTAINER
            && count > self.count / 2
            && indices.windows(2).all(|pair| pair[0] < pair[1]);
        let mut text = if dense { self.text_len()? } else { 2 + count.saturating_sub(1) * 2 };
        let mut next = 0;
        let subtract = |total: usize, from, to| {
            (from..to).try_fold(total, |total, i| {
                total.checked_sub(self.child(i)?.text_len()? + 2).ok_or(Error::Syntax)
            })
        };
        for &index in indices {
            let index = index as usize;
            let child = self.child(index)?;
            len = len.checked_add(child.encoded_len() - 1).ok_or(Error::NumberRange)?;
            if len > budget {
                return Ok(None);
            }
            if dense {
                text = subtract(text, next, index)?;
                next = index + 1;
            } else {
                text = text.checked_add(child.text_len()?).ok_or(Error::NumberRange)?;
                if text > budget {
                    return Ok(None);
                }
            }
        }
        if dense {
            text = subtract(text, next, self.count)?;
        }
        if len.max(text) > budget {
            return Ok(None);
        }
        let mut bytes = Vec::with_capacity(len);
        bytes.extend_from_slice(&[VERSION, ARRAY]);
        bytes.extend_from_slice(&size(count)?);
        bytes.resize(header, 0);
        if count >= SIZED_CONTAINER {
            bytes[header - 4..].copy_from_slice(&size(text)?);
        }
        for (i, &index) in indices.iter().enumerate() {
            bytes.extend_from_slice(self.entry(index as usize)?);
            let end = size(bytes.len() - header)?;
            bytes[6 + 4 * i..10 + 4 * i].copy_from_slice(&end);
        }
        Ok(Some(bytes))
    }

    /// Append one self-delimiting equality key. Container sizes count
    /// children, so the result needs neither offsets nor closing markers.
    /// String spellings are canonical. Numeric scale is display metadata.
    pub fn append_equality_key(self, out: &mut Vec<u8>) -> Result<(), Error> {
        fn bytes(out: &mut Vec<u8>, value: &[u8]) -> Result<(), Error> {
            out.extend_from_slice(&size(value.len())?);
            out.extend_from_slice(value);
            Ok(())
        }
        self.walk(
            |_| true,
            |event| {
                match event {
                    Visit::Value(node) => {
                        out.push(node.tag);
                        match node.tag {
                            ARRAY | OBJECT => out.extend_from_slice(&size(node.count)?),
                            STRING => bytes(out, node.data)?,
                            NUMBER => {
                                let raw = node.scalar()?.ok_or(Error::Syntax)?;
                                bytes(out, super::containment::normalized(raw).as_bytes())?;
                            }
                            _ => {}
                        }
                    }
                    Visit::Child(parent, index) if parent.tag == OBJECT => {
                        bytes(out, parent.key(index)?.as_bytes())?;
                    }
                    _ => {}
                }
                Ok(())
            },
        )
    }

    /// Count the bytes a later text projection can retain without creating
    /// that projection. Strings and numbers are already encoded as JSON.
    pub fn text_len(self) -> Result<usize, Error> {
        let mut len = 0usize;
        self.walk(
            |n| n.count < SIZED_CONTAINER,
            |event| {
                let bytes = match event {
                    Visit::Value(n) if n.count >= SIZED_CONTAINER => {
                        let width = if n.tag == OBJECT { 8 } else { 4 };
                        word(n.data, 4 + n.count * width)?
                    }
                    Visit::Value(n) => match n.tag {
                        OBJECT | ARRAY => 2,
                        STRING | NUMBER => n.data.len(),
                        _ => n.scalar()?.ok_or(Error::Syntax)?.len(),
                    },
                    Visit::Child(n, i) => {
                        let separator = if i == 0 { 0 } else { 2 };
                        if n.tag == OBJECT {
                            separator + super::escape::quoted_len(n.key(i)?) + 2
                        } else {
                            separator
                        }
                    }
                    Visit::End(_) => 0,
                };
                len = len.checked_add(bytes).ok_or(Error::NumberRange)?;
                Ok(())
            },
        )?;
        Ok(len)
    }

    pub fn text(self) -> Result<String, Error> {
        let mut out = String::with_capacity(self.data.len());
        self.walk(
            |_| true,
            |event| {
                match event {
                    Visit::Value(n) => match n.scalar()? {
                        Some(s) => out.push_str(s),
                        None => out.push(if n.tag == OBJECT { '{' } else { '[' }),
                    },
                    Visit::Child(n, i) => {
                        if i > 0 {
                            out.push_str(", ");
                        }
                        if n.tag == OBJECT {
                            super::quoted(n.key(i)?, &mut out)?;
                            out.push_str(": ");
                        }
                    }
                    Visit::End(n) => out.push(if n.tag == OBJECT { '}' } else { ']' }),
                }
                Ok(())
            },
        )?;
        Ok(out)
    }

    // Output and PostgreSQL offset calculation must be able to walk any
    // accepted image, including one deeper than the native call stack.
    fn walk(
        self,
        descend: impl Fn(Self) -> bool,
        mut emit: impl FnMut(Visit<'a>) -> Result<(), Error>,
    ) -> Result<(), Error> {
        let mut parents = smallvec::SmallVec::<[(Self, usize); 4]>::new();
        let mut node = self;
        loop {
            emit(Visit::Value(node))?;
            if matches!(node.tag, OBJECT | ARRAY) && descend(node) {
                parents.push((node, 0));
            }
            loop {
                let Some((parent, next)) = parents.last_mut() else {
                    return Ok(());
                };
                if *next == parent.count {
                    emit(Visit::End(*parent))?;
                    parents.pop();
                } else {
                    emit(Visit::Child(*parent, *next))?;
                    node = parent.child(*next)?;
                    *next += 1;
                    break;
                }
            }
        }
    }
}

/// Within a generated keyvalue() object the fields in storage order are
/// "id", "key", "value". Only the last can itself contain another object.
pub fn pair_value_offset(id: &str, key: &str) -> usize {
    let header = 4usize + 3 * 8 + "idkeyvalue".len();
    (header.next_multiple_of(4) + super::numeric_size(id) + key.len()).next_multiple_of(4)
}
