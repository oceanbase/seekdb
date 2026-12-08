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

//! The synchronous storage contract for ordinary rows and local index keys.

pub mod index_search;

/// A physical field read from a pinned row or supplied as part of a row image.
/// A byte slice is valid only while its row or caller-owned buffer is borrowed.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Cell<'row> {
    Null,
    Signed(i64),
    Bytes(&'row [u8]),
}

impl<'row> TryFrom<row_data::ValueRef<'row>> for Cell<'row> {
    type Error = row_data::Error;

    fn try_from(value: row_data::ValueRef<'row>) -> Result<Self, Self::Error> {
        use row_data::ValueRef;
        match value {
            ValueRef::Null => Ok(Self::Null),
            ValueRef::Signed(integer) => Ok(Self::Signed(integer)),
            ValueRef::Text(bytes, _) | ValueRef::Binary(bytes) => Ok(Self::Bytes(bytes)),
            _ => Err(row_data::Error::InvalidRow),
        }
    }
}

/// Decode the engine's normalized in-memory signed value, shared by its
/// supported physical signed integer column widths.
pub fn decode_signed(bytes: &[u8]) -> Option<i64> {
    Some(i64::from_ne_bytes(bytes.try_into().ok()?))
}

/// The no-NULL prefix of an equality scan over one secondary index column.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum IndexKey<'key> {
    Signed(i64),
    Bytes(&'key [u8]),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum KeyPart<'key> {
    Value(IndexKey<'key>),
    Minimum,
    Maximum,
}

/// A bounded local-index scan over (index key, primary key).
/// Both limits are inclusive. MIN/MAX span all primary-key suffixes.
pub struct IndexRange<'key> {
    start: [KeyPart<'key>; 2],
    end: [KeyPart<'key>; 2],
}

impl<'key> IndexRange<'key> {
    pub fn prefix(value: IndexKey<'key>) -> Self {
        Self {
            start: [KeyPart::Value(value), KeyPart::Minimum],
            end: [KeyPart::Value(value), KeyPart::Maximum],
        }
    }

    pub fn start(&self) -> &[KeyPart<'key>; 2] {
        &self.start
    }

    pub fn end(&self) -> &[KeyPart<'key>; 2] {
        &self.end
    }
}

/// A request borrows key bytes through synchronous cursor creation. The
/// cursor retains its own end points for the scan's entire lifetime.
pub enum Scan<'key> {
    All,
    Point(i64),
    PrimaryRange { first: i64, last: i64 },
    Index(IndexRange<'key>),
}

pub struct ScanRequest<'key> {
    pub table_id: u64,
    pub tablet_id: u64,
    pub catalog_version: i64,
    pub table_version: i64,
    pub scan: Scan<'key>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn index_bounds_span_primary_key_suffixes_and_preserve_bytes() {
        let key = IndexKey::Bytes(b"\0\xff");
        let range = IndexRange::prefix(key);
        assert_eq!(*range.start(), [KeyPart::Value(key), KeyPart::Minimum]);
        assert_eq!(*range.end(), [KeyPart::Value(key), KeyPart::Maximum]);
    }
}
