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

//! Intersect ordered scalar postings on one pinned index snapshot.
//! Every stream is necessary. Only matching payloads in *all* streams
//! prove containment, even if two different paths hash to the same term.

use engine::{ScannedRows, TabletRead};
use json::postgres::gin::{contains_field, proves};
use physical_plan::PostingProof;
use row_store::{Error, IndexTarget, RowCodec};
use storage_row::RowScan;

// Bound live storage cursors independently of the size of the query document.
pub(in crate::rows) const MAX_TERMS: usize = 8;

// A contradiction outranks an absent field. Only a positive answer
// for every remaining leaf permits a direct return.
fn remaining_fields(payload: &[u8], proofs: &[PostingProof]) -> Option<bool> {
    let mut complete = Some(true);
    for proof in proofs {
        match contains_field(payload, &proof.witness) {
            Some(false) => return Some(false),
            None => complete = None,
            Some(true) => (),
        }
    }
    complete
}

struct Cursor<'a> {
    rows: ScannedRows,
    witness: &'a [u8],
    key: Vec<u8>,
    head: Option<(i64, bool)>,
    probing: bool,
}

impl Cursor<'_> {
    fn pull(&mut self, count: &mut u64) -> Result<Option<(i64, bool)>, Error> {
        self.rows
            .next_with(|key, value| {
                *count += 1;
                Ok((
                    RowCodec::signed_posting(key)?,
                    proves(value.bytes(), self.witness),
                ))
            })
            .map_err(Error::Engine)?
            .transpose()
    }

    fn point(
        &mut self,
        index: &TabletRead,
        id: i64,
        count: &mut u64,
    ) -> Result<Option<bool>, Error> {
        let prefix = self.key.len();
        self.key.extend_from_slice(&row_store::key(id));
        let mut rows = index
            .get_many(&[&self.key])
            .map_err(|e| Error::Engine(e.into()))?;
        self.key.truncate(prefix);
        let row = rows.pop().ok_or(Error::InvalidRow)?;
        *count += u64::from(row.is_some());
        Ok(row.map(|row| proves(row.value.as_ref(), self.witness)))
    }
}

pub(in crate::rows) struct Intersection<'a> {
    index: &'a TabletRead,
    proofs: &'a [PostingProof],
    cursors: Vec<Cursor<'a>>,
    count: &'a mut u64,
}

impl<'a> Intersection<'a> {
    pub(in crate::rows) fn open(
        index: &'a TabletRead,
        target: &IndexTarget,
        proofs: &'a [PostingProof],
        count: &'a mut u64,
        charge: &mut executor::Reservation,
    ) -> error::Result<Self> {
        if proofs.is_empty() || proofs.len() > MAX_TERMS {
            return Err(sql_error::invalid_row());
        }
        charge.grow(proofs.len() * std::mem::size_of::<Cursor>())?;
        let mut cursors = Vec::with_capacity(proofs.len());
        for proof in proofs {
            if proof.witness.is_empty() {
                return Err(sql_error::invalid_row());
            }
            let mut key = Vec::new();
            if proofs.len() > 1 {
                target.key_format(0).append(&mut key, &proof.term)?;
                key.reserve(8);
                charge.grow(key.capacity())?;
            }
            cursors.push(Cursor {
                rows: super::entries(index, target, &proof.term)?,
                witness: &proof.witness,
                head: None,
                probing: false,
                key,
            });
        }
        Ok(Self {
            index,
            proofs,
            cursors,
            count,
        })
    }

    pub(in crate::rows) fn next(
        &mut self,
        check: &mut dyn FnMut() -> error::Result<()>,
    ) -> Result<Option<(i64, bool)>, Error> {
        if let [only] = self.cursors.as_mut_slice() {
            return only.pull(self.count);
        }
        'align: loop {
            check().map_err(Error::Engine)?;
            // A fresh leading locator is beyond every previously consumed
            // hit. It may prove the whole query without opening other streams.
            let first = &mut self.cursors[0];
            let mut rejected = None;
            if first.head.is_none() {
                let hit = first
                    .rows
                    .next_with(|key, value| {
                        *self.count += 1;
                        let id = RowCodec::signed_posting(key)?;
                        let payload = value.bytes();
                        let exact = proves(payload, first.witness);
                        let verdict = if exact && payload.len() > first.witness.len() {
                            remaining_fields(payload, &self.proofs[1..])
                        } else {
                            None
                        };
                        Ok::<_, Error>((id, exact, verdict))
                    })
                    .map_err(Error::Engine)?
                    .transpose()?;
                let Some((id, exact, verdict)) = hit else {
                    return Ok(None);
                };
                match verdict {
                    Some(true) => return Ok(Some((id, true))),
                    Some(false) => rejected = Some(id),
                    None => (),
                }
                first.head = Some((id, exact));
            }
            let mut target = i64::MIN;
            for cursor in &mut self.cursors {
                if cursor.head.is_none() {
                    cursor.head = cursor.pull(self.count)?;
                }
                let Some((id, _)) = cursor.head else {
                    return Ok(None);
                };
                target = target.max(id);
            }
            // All heads at or below a disproved leader are spent. Still
            // prime the other streams above so a rarer term can take over.
            if rejected == Some(target) {
                for cursor in &mut self.cursors {
                    cursor.head = None;
                    cursor.probing = false;
                }
                continue;
            }
            let mut exact = true;
            let mut hit = true;
            for cursor in &mut self.cursors {
                // Nearby streams merge in order. Across large gaps probe the
                // leading locator directly, leaving the dense cursor behind.
                // Resume sequential progress on a miss if the skew reverses.
                for _ in 0..4 {
                    if cursor.probing || cursor.head.is_some_and(|(id, _)| id >= target) {
                        break;
                    }
                    cursor.head = cursor.pull(self.count)?;
                    if cursor.head.is_none() {
                        return Ok(None);
                    }
                }
                let Some((id, proven)) = cursor.head else {
                    return Ok(None);
                };
                if id > target {
                    continue 'align;
                }
                if id == target {
                    exact &= proven;
                } else {
                    let found = cursor.point(self.index, target, self.count)?;
                    cursor.probing = found.is_some();
                    match found {
                        Some(proven) => exact &= proven,
                        None => {
                            hit = false;
                            break;
                        }
                    }
                }
            }
            // The leading cursor always advances, including on point misses.
            for cursor in &mut self.cursors {
                if cursor.head.is_some_and(|(id, _)| id == target) {
                    cursor.head = None;
                }
            }
            if hit {
                return Ok(Some((target, exact)));
            }
        }
    }
}
