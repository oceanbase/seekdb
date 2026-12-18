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

//! Record B-tree order compares fields in descriptor order, with null
//! fields last. The outer key owns the null marker for the record itself.
use super::Error;
use sql_types::Oid;
use std::{cmp::Ordering, sync::Arc};
use values::Decimal;

#[derive(Clone, PartialEq)]
pub struct RecordKey {
    fields: Arc<[Oid]>,
    array: bool,
}

impl RecordKey {
    pub fn new(fields: Vec<Oid>) -> Result<Self, Error> {
        if fields.iter().any(|ty| {
            !matches!(
                *ty,
                Oid::INT2
                    | Oid::INT4
                    | Oid::INT8
                    | Oid::NUMERIC
                    | Oid::BOOL
                    | Oid::BYTEA
                    | Oid::TEXT
                    | Oid::VARCHAR
            )
        }) {
            return Err(Error::Unsupported);
        }
        Ok(Self {
            fields: fields.into(),
            array: false,
        })
    }

    pub fn into_array(mut self) -> Self {
        self.array = true;
        self
    }

    pub(super) fn heap_bytes(&self) -> usize {
        size_of_val(&*self.fields)
    }

    pub fn compare(&self, left: &[u8], right: &[u8]) -> Result<Ordering, Error> {
        let mut a = Vec::new();
        let mut b = Vec::new();
        self.append(&mut a, left)?;
        self.append(&mut b, right)?;
        Ok(a.cmp(&b))
    }

    pub(super) fn append(&self, key: &mut Vec<u8>, record: &[u8]) -> Result<(), Error> {
        if !self.array {
            return self.append_record(key, record);
        }
        let text = std::str::from_utf8(record).map_err(|_| Error::InvalidRow)?;
        let array =
            sql_types::postgres::Array::parse(text, Oid::TEXT_ARRAY).ok_or(Error::InvalidRow)?;
        // The end marker precedes any next element. NULL elements sort last.
        // Equal-length arrays with equal elements compare by lower bound.
        for item in array.elements {
            if let Some(value) = item {
                key.push(1);
                self.append_record(key, value.as_bytes())?;
            } else {
                key.push(2);
            }
        }
        key.push(0);
        key.extend_from_slice(&crate::key(array.dimensions.len() as i64));
        for d in &array.dimensions {
            key.extend_from_slice(&crate::key(i64::from(d.len)));
        }
        for d in &array.dimensions {
            key.extend_from_slice(&crate::key(i64::from(d.lower)));
        }
        Ok(())
    }

    /// A GIN posting is per distinct element, independent of its position
    /// and the array lower bound. Reserve separate keys for nulls and empties.
    pub(super) fn postings(&self, bytes: Option<&[u8]>) -> Result<Vec<Vec<u8>>, Error> {
        if !self.array {
            return Err(Error::InvalidRow);
        }
        let Some(bytes) = bytes else { return Ok(vec![vec![3]]) };
        let text = std::str::from_utf8(bytes).map_err(|_| Error::InvalidRow)?;
        let array = sql_types::postgres::Array::parse(text, Oid::TEXT_ARRAY).ok_or(Error::InvalidRow)?;
        if array.elements.is_empty() {
            return Ok(vec![vec![2]]);
        }
        let mut keys = Vec::with_capacity(array.elements.len());
        for element in array.elements {
            let mut key = Vec::new();
            if let Some(value) = element {
                key.push(0);
                self.append_record(&mut key, value.as_bytes())?;
            } else {
                key.push(1);
            }
            keys.push(key);
        }
        keys.sort_unstable();
        keys.dedup();
        Ok(keys)
    }

    fn append_record(&self, key: &mut Vec<u8>, record: &[u8]) -> Result<(), Error> {
        let values = values::record::parse(record).map_err(|_| Error::InvalidRow)?;
        if values.len() != self.fields.len() {
            return Err(Error::InvalidRow);
        }
        for (field, ty) in values.into_iter().zip(self.fields.iter()) {
            let Some(bytes) = field else {
                key.push(1);
                continue;
            };
            key.push(0);
            match *ty {
                Oid::INT2 | Oid::INT4 | Oid::INT8 => {
                    let n = std::str::from_utf8(&bytes)
                        .ok()
                        .and_then(|s| s.parse::<i64>().ok())
                        .ok_or(Error::InvalidRow)?;
                    key.extend_from_slice(&crate::key(n));
                }
                Oid::NUMERIC => {
                    let n = Decimal::from_sql_text(&bytes).map_err(|_| Error::InvalidRow)?;
                    super::decimal_key(key, &n);
                }
                // Canonical bool (f/t) and bytea (fixed prefix, lowercase hex)
                // sort in byte order, as do text fields under C collation.
                _ => super::append_bytes(key, &bytes),
            }
        }
        Ok(())
    }
}
