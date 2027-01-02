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

//! A scalar owns the same binary image as its column. Consumers such as
//! PostgreSQL output, arrays and text casts share a lazily rendered spelling.
use super::{Repr, ScalarValue};
use crate::Error;
use json::postgres::{jsonb, jsonpath};
use sql_types::Oid;
use std::{
    borrow::Cow,
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc, OnceLock,
    },
};

// Five machine words including the tag and length. A one-word cached
// text length keeps the whole scalar allocation at its previous size.
const INLINE_BYTES: usize = 5 * size_of::<usize>() - 2;

#[derive(Debug)]
enum Image {
    Inline { len: u8, bytes: [u8; INLINE_BYTES] },
    Owned(Vec<u8>),
    Field(Arc<[u8]>, std::range::Range<usize>),
}

impl Image {
    fn bytes(&self) -> &[u8] {
        match self {
            Self::Inline { len, bytes } => &bytes[..usize::from(*len)],
            Self::Owned(data) => data,
            Self::Field(row, range) => &row[*range],
        }
    }

    fn retained(&self) -> usize {
        match self {
            Self::Inline { .. } => 0,
            Self::Owned(data) => data.capacity(),
            Self::Field(row, _) => 2 * size_of::<usize>() + row.len(),
        }
    }
}

#[derive(Debug)]
pub(super) struct Packed {
    pub(super) oid: Oid,
    data: Image,
    text_bytes: AtomicUsize,
    text: OnceLock<Result<Box<str>, Error>>,
}

impl PartialEq for Packed {
    fn eq(&self, other: &Self) -> bool {
        self.oid == other.oid && self.data.bytes() == other.data.bytes()
    }
}

impl Packed {
    pub(super) fn text(&self) -> Result<&[u8], Error> {
        self.text
            .get_or_init(|| {
                match self.oid {
                    Oid::JSONB => jsonb::Node::root(self.data.bytes()).and_then(|root| root.text()),
                    Oid::JSONPATH => {
                        jsonpath::program::Program::read(self.data.bytes()).and_then(|p| p.text())
                    }
                    _ => return Err(Error::TypeMismatch),
                }
                .map(String::into_boxed_str)
                .map_err(|_| Error::InvalidRow)
            })
            .as_ref()
            .map(|s| s.as_bytes())
            .map_err(|err| *err)
    }

    pub(super) fn retained(&self) -> usize {
        // Blocking operators can compare a value after reserving it. Charge
        // the same amount on release, even if a comparison needs text.
        // A lateral join retains the document even when no column requests
        // its text. Reserve the potential cache without formatting it.
        // Valid spellings are nonempty. Concurrent readers can compute
        // the same length independently. This number publishes no data.
        let mut text_bytes = self.text_bytes.load(Ordering::Relaxed);
        if text_bytes == 0 {
            text_bytes = if self.oid == Oid::JSONB && self.text.get().is_none() {
                jsonb::Node::root(self.data.bytes())
                    .and_then(jsonb::Node::text_len)
                    .unwrap_or(self.data.bytes().len())
            } else {
                self.text().map_or(0, <[u8]>::len)
            };
            self.text_bytes.store(text_bytes, Ordering::Relaxed);
        }
        size_of::<Self>() + self.data.retained() + text_bytes
    }
}

impl ScalarValue {
    pub fn from_json_storage(oid: Oid, data: Vec<u8>) -> Result<Self, Error> {
        Self::packed_value(oid, Image::Owned(data))
    }

    /// Only a field occupying most of the row may retain its owner.
    /// Missing columns can supply bytes from a schema default instead.
    pub fn from_json_field(oid: Oid, bytes: &[u8], row: &Arc<[u8]>) -> Result<Self, Error> {
        if bytes.len() > row.len() / 2 {
            if let Some(range) = row.subslice_range(bytes) {
                return Self::packed_value(oid, Image::Field(Arc::clone(row), range));
            }
        }
        Self::copy_json_storage(oid, bytes)
    }

    /// A borrowed cell must survive a batch refill. Keep short programs
    /// and documents in the same allocation as their scalar owner.
    pub fn copy_json_storage(oid: Oid, source: &[u8]) -> Result<Self, Error> {
        if source.len() > INLINE_BYTES {
            return Self::from_json_storage(oid, source.to_vec());
        }
        let mut bytes = [0; INLINE_BYTES];
        bytes[..source.len()].copy_from_slice(source);
        Self::packed_value(
            oid,
            Image::Inline {
                len: source.len() as u8,
                bytes,
            },
        )
    }

    fn packed_value(oid: Oid, data: Image) -> Result<Self, Error> {
        match oid {
            Oid::JSONB => {
                jsonb::Node::root(data.bytes()).map_err(|_| Error::InvalidRow)?;
            }
            Oid::JSONPATH => {
                jsonpath::program::Program::read(data.bytes()).map_err(|_| Error::InvalidRow)?;
            }
            _ => return Err(Error::TypeMismatch),
        }
        Ok(Self(Repr::Json(Arc::new(Packed {
            oid,
            data,
            text: OnceLock::new(),
            text_bytes: AtomicUsize::new(0),
        }))))
    }

    /// A rendered JSONB item already has its UTF-8 spelling. Inline
    /// short results without looking up a SQL type or revalidating bytes.
    #[inline]
    pub fn from_jsonb_text(raw: &str) -> Result<Self, Error> {
        if raw.len() <= super::INLINE_BYTE_CAPACITY {
            Ok(Self::copy_bytes(raw.as_bytes()))
        } else {
            Self::from_bytes(&Oid::JSONB.sql_type(), raw.as_bytes())
        }
    }

    #[inline]
    pub fn packed_json(&self, oid: Oid) -> Option<&[u8]> {
        match &self.0 {
            Repr::Json(value) if value.oid == oid => Some(value.data.bytes()),
            _ => None,
        }
    }

    pub fn append_jsonb_equality_key(&self, out: &mut Vec<u8>) -> Result<(), Error> {
        let data = self.json_storage(Oid::JSONB)?;
        jsonb::Node::root(&data)
            .and_then(|node| node.append_equality_key(out))
            .map_err(|_| Error::InvalidRow)
    }

    /// SQL jsonb_cmp exposes the integer result. Ordering operators use its sign.
    pub fn compare_jsonb(&self, other: &Self) -> Result<i32, Error> {
        let left = self.json_storage(Oid::JSONB)?;
        let right = other.json_storage(Oid::JSONB)?;
        jsonb::Node::root(&left)
            .and_then(|a| a.compare(jsonb::Node::root(&right)?))
            .map_err(|_| Error::InvalidRow)
    }

    /// Computed results may arrive as textual scalars. Encode those at
    /// the storage boundary without changing the representation of SQL text.
    pub fn json_storage(&self, oid: Oid) -> Result<Cow<'_, [u8]>, Error> {
        if let Some(bytes) = self.packed_json(oid) {
            return Ok(Cow::Borrowed(bytes));
        }
        let text = std::str::from_utf8(self.as_bytes()?.ok_or(Error::TypeMismatch)?)
            .map_err(|_| Error::InvalidRow)?;
        let bytes = match oid {
            Oid::JSONB => jsonb::encode(text).map_err(|_| Error::InvalidRow)?,
            Oid::JSONPATH => jsonpath::parse(text).map_err(|_| Error::InvalidRow)?,
            _ => return Err(Error::TypeMismatch),
        };
        Ok(Cow::Owned(bytes))
    }
}
