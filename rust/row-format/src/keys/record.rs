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
pub struct RecordKey(Arc<[Oid]>);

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
        Ok(Self(fields.into()))
    }

    pub(super) fn heap_bytes(&self) -> usize {
        size_of_val(&*self.0)
    }

    pub fn compare(&self, left: &[u8], right: &[u8]) -> Result<Ordering, Error> {
        let mut a = Vec::new();
        let mut b = Vec::new();
        self.append(&mut a, left)?;
        self.append(&mut b, right)?;
        Ok(a.cmp(&b))
    }

    pub(super) fn append(&self, key: &mut Vec<u8>, record: &[u8]) -> Result<(), Error> {
        let values = values::record::parse(record).map_err(|_| Error::InvalidRow)?;
        if values.len() != self.0.len() {
            return Err(Error::InvalidRow);
        }
        for (field, ty) in values.into_iter().zip(self.0.iter()) {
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
