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
use super::component::{append_record, append_records};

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
        if self.array {
            append_records(key, record, &self.fields)
        } else {
            append_record(key, record, &self.fields)
        }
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
                append_record(&mut key, value.as_bytes(), &self.fields)?;
            } else {
                key.push(1);
            }
            keys.push(key);
        }
        keys.sort_unstable();
        keys.dedup();
        Ok(keys)
    }
}
