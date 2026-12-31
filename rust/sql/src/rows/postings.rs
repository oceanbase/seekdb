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

//! Combine posting lists before visiting the heap. Each temporary bitmap
//! owns its memory reservation until its locators are merged or discarded.
use executor::{MemoryBudget, Reservation};
use physical_plan::PostingQuery;
use row_store::LocatorBitmap;
use storage_row::RowScan;

struct Hits {
    bitmap: LocatorBitmap,
    charge: Reservation,
}

impl Hits {
    fn new(memory: &MemoryBudget) -> Self {
        Self {
            bitmap: LocatorBitmap::default(),
            charge: memory.reserve(),
        }
    }
}

struct TermScan<'a, Rows> {
    value: &'a values::ScalarValue,
    rows: Rows,
    hits: Hits,
}

struct Scan<'a, R> {
    read: &'a R,
    target: &'a row_store::IndexTarget,
    codec: &'a row_store::RowCodec,
    memory: &'a MemoryBudget,
    check: &'a mut dyn FnMut() -> error::Result<()>,
}

impl<R: storage_row::RowRead> Scan<'_, R> {
    fn entries(&mut self, value: &values::ScalarValue) -> error::Result<R::Rows> {
        (self.check)()?;
        let prefix = Some(std::slice::from_ref(value));
        Ok(row_store::tuple_range(
            self.read,
            self.target,
            prefix,
            prefix,
        )?)
    }

    // Only an exhausted posting list may restrict the candidate bitmap.
    fn collect(&mut self, rows: &mut R::Rows, hits: &mut Hits, limit: u64) -> error::Result<bool> {
        for _ in 0..limit {
            (self.check)()?;
            let bytes = rows.next_with(|key, value| {
                hits.bitmap.insert_posting(self.codec, key, value.bytes())
            })?;
            let Some(bytes) = bytes else {
                return Ok(true);
            };
            hits.charge.grow(bytes?)?;
        }
        Ok(false)
    }

    fn term<'a>(&mut self, value: &'a values::ScalarValue) -> error::Result<TermScan<'a, R::Rows>> {
        Ok(TermScan {
            value,
            rows: self.entries(value)?,
            hits: Hits::new(self.memory),
        })
    }

    // Term order says nothing about selectivity. Alternate small batches
    // until one direct conjunct is complete. Only two cursors are live.
    fn pair(&mut self, a: &values::ScalarValue, b: &values::ScalarValue) -> error::Result<Hits> {
        let mut left = self.term(a)?;
        let mut right = self.term(b)?;
        let (mut first, mut other) = (&mut left, &mut right);
        while !self.collect(&mut first.rows, &mut first.hits, 64)? {
            std::mem::swap(&mut first, &mut other);
        }
        if !first.hits.bitmap.is_empty() {
            self.restrict(&mut first.hits.bitmap, other)?;
            first
                .hits
                .charge
                .resize(first.hits.bitmap.retained_bytes())?;
        }
        Ok(std::mem::replace(&mut first.hits, Hits::new(self.memory)))
    }

    fn add(&mut self, query: &PostingQuery, output: &mut Hits) -> error::Result<()> {
        match query {
            PostingQuery::Term(value) => {
                let mut rows = self.entries(value)?;
                self.collect(&mut rows, output, u64::MAX)?;
            }
            PostingQuery::Range(lo, hi) => {
                (self.check)()?;
                let mut rows = row_store::tuple_range(
                    self.read,
                    self.target,
                    Some(std::slice::from_ref(lo)),
                    Some(std::slice::from_ref(hi)),
                )?;
                self.collect(&mut rows, output, u64::MAX)?;
            }
            PostingQuery::Any(items) => {
                for item in items {
                    self.add(item, output)?;
                }
            }
            PostingQuery::All(items) => {
                let (mut matches, rest) = match items.as_slice() {
                    [PostingQuery::Term(a), PostingQuery::Term(b), rest @ ..] => {
                        (self.pair(a, b)?, rest)
                    }
                    [first, rest @ ..] => {
                        let mut hits = Hits::new(self.memory);
                        self.add(first, &mut hits)?;
                        (hits, rest)
                    }
                    [] => return Err(sql_error::invalid_row()),
                };
                for item in rest {
                    if matches.bitmap.is_empty() {
                        break;
                    }
                    self.intersect(item, &mut matches.bitmap)?;
                    matches.charge.resize(matches.bitmap.retained_bytes())?;
                }
                if output.bitmap.is_empty() {
                    *output = matches;
                } else {
                    output.bitmap.union(matches.bitmap);
                    drop(matches.charge);
                    output.charge.resize(output.bitmap.retained_bytes())?;
                }
            }
        }
        Ok(())
    }

    fn restrict(
        &mut self,
        bitmap: &mut LocatorBitmap,
        other: &mut TermScan<'_, R::Rows>,
    ) -> error::Result<()> {
        if bitmap.small() {
            // Every posting ends with its complete primary key. Reuse the
            // encoded term and the scan snapshot for the remaining IDs.
            let mut key = Vec::new();
            self.target.key_format(0).append(&mut key, other.value)?;
            let prefix = key.len();
            return bitmap.retain_keys(|locator| {
                (self.check)()?;
                key.truncate(prefix);
                key.extend_from_slice(locator);
                self.read.contains_key(&key)
            });
        }
        // A broad conjunct can cost more than rechecking the current
        // candidates. Never intersect with a partial bitmap. The heap
        // always rechecks the entire JSON predicate, including this term.
        if self.collect(
            &mut other.rows,
            &mut other.hits,
            bitmap.cardinality().saturating_mul(4),
        )? {
            bitmap.intersect(&other.hits.bitmap);
        }
        Ok(())
    }

    fn intersect(&mut self, query: &PostingQuery, bitmap: &mut LocatorBitmap) -> error::Result<()> {
        if let PostingQuery::Term(value) = query {
            let mut term = self.term(value)?;
            return self.restrict(bitmap, &mut term);
        }
        let mut other = Hits::new(self.memory);
        self.add(query, &mut other)?;
        bitmap.intersect(&other.bitmap);
        Ok(())
    }
}

pub(super) fn scan<R: storage_row::RowRead>(
    read: &R,
    leaf: &catalog::Relation,
    id: catalog::Oid,
    query: &PostingQuery,
    memory: &MemoryBudget,
    check: &mut dyn FnMut() -> error::Result<()>,
) -> error::Result<(LocatorBitmap, Reservation)> {
    let mut scan = Scan {
        read,
        target: leaf.index_target(id)?,
        codec: leaf.codec(),
        memory,
        check,
    };
    let mut hits = Hits::new(memory);
    scan.add(query, &mut hits)?;
    Ok((hits.bitmap, hits.charge))
}
