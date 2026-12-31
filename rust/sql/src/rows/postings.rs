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

    fn add(
        &mut self,
        query: &PostingQuery,
        memory: &MemoryBudget,
        probe: &mut impl FnMut(&values::ScalarValue, &mut Self) -> error::Result<()>,
    ) -> error::Result<()> {
        match query {
            PostingQuery::Term(value) => probe(value, self)?,
            PostingQuery::Any(items) => {
                for item in items {
                    self.add(item, memory, probe)?;
                }
            }
            PostingQuery::All(items) => {
                let (first, rest) = items.split_first().ok_or_else(sql_error::invalid_row)?;
                let mut matches = Self::new(memory);
                matches.add(first, memory, probe)?;
                for item in rest {
                    if matches.bitmap.is_empty() {
                        break;
                    }
                    let mut other = Self::new(memory);
                    other.add(item, memory, probe)?;
                    matches.bitmap.intersect(&other.bitmap);
                    matches.charge.resize(matches.bitmap.retained_bytes())?;
                }
                if self.bitmap.is_empty() {
                    *self = matches;
                } else {
                    self.bitmap.union(matches.bitmap);
                    drop(matches.charge);
                    self.charge.resize(self.bitmap.retained_bytes())?;
                }
            }
        }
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
    let target = leaf.index_target(id)?;
    let mut hits = Hits::new(memory);
    hits.add(query, memory, &mut |value, out| {
        check()?;
        let prefix = Some(std::slice::from_ref(value));
        for entry in row_store::tuple_range(read, target, prefix, prefix)? {
            check()?;
            out.charge
                .grow(out.bitmap.insert_entry(leaf.codec(), entry?)?)?;
        }
        Ok(())
    })?;
    Ok((hits.bitmap, hits.charge))
}
