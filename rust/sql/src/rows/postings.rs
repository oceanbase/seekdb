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

struct Scan<'a, R> {
    read: &'a R,
    target: &'a row_store::IndexTarget,
    codec: &'a row_store::RowCodec,
    memory: &'a MemoryBudget,
    check: &'a mut dyn FnMut() -> error::Result<()>,
}

impl<R: storage_row::RowRead> Scan<'_, R> {
    fn add(&mut self, query: &PostingQuery, output: &mut Hits) -> error::Result<()> {
        match query {
            PostingQuery::Term(value) => {
                (self.check)()?;
                let prefix = Some(std::slice::from_ref(value));
                for entry in row_store::tuple_range(self.read, self.target, prefix, prefix)? {
                    (self.check)()?;
                    output
                        .charge
                        .grow(output.bitmap.insert_entry(self.codec, entry?)?)?;
                }
            }
            PostingQuery::Any(items) => {
                for item in items {
                    self.add(item, output)?;
                }
            }
            PostingQuery::All(items) => {
                let (first, rest) = items.split_first().ok_or_else(sql_error::invalid_row)?;
                let mut matches = Hits::new(self.memory);
                self.add(first, &mut matches)?;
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

    fn intersect(&mut self, query: &PostingQuery, bitmap: &mut LocatorBitmap) -> error::Result<()> {
        if let PostingQuery::Term(value) = query {
            if bitmap.small() {
                // Every posting ends with its complete primary key. Reuse the
                // encoded term and the scan snapshot for the remaining IDs.
                let mut key = Vec::new();
                self.target.key_format(0).append(&mut key, value)?;
                let prefix = key.len();
                return bitmap.retain_keys(|locator| {
                    (self.check)()?;
                    key.truncate(prefix);
                    key.extend_from_slice(locator);
                    self.read.contains_key(&key)
                });
            }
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
