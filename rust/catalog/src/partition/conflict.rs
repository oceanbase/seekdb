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

//! Identify the first conflicting partition in bound order, independently
//! of the order in which children were added to the inheritance catalog.
use super::{Bound, Oid, PartitionMap};

#[derive(Debug)]
pub enum Conflict {
    Default(Oid),
    List {
        existing: Oid,
        index: usize,
    },
    Range {
        existing: Oid,
        upper: bool,
        index: usize,
    },
    Hash(Oid),
    Modulus {
        existing: Oid,
        modulus: u32,
    },
}

impl PartitionMap {
    pub(super) fn conflict(&self, candidate: &Bound) -> crate::Result<Option<Conflict>> {
        Ok(match candidate {
            Bound::Default => self.default.map(Conflict::Default),
            Bound::List(items) => {
                for (index, value) in items.iter().enumerate() {
                    for (id, bound) in &self.items {
                        if let Bound::List(other) = bound {
                            if self.list_contains(other, value)? {
                                return Ok(Some(Conflict::List {
                                    existing: *id,
                                    index,
                                }));
                            }
                        }
                    }
                }
                None
            }
            Bound::Range(lo, hi) => self.range_conflict(lo, hi)?,
            Bound::Hash { modulus, remainder } => self.hash_conflict(*modulus, *remainder),
        })
    }

    fn range_conflict(
        &self,
        lo: &[super::Datum],
        hi: &[super::Datum],
    ) -> crate::Result<Option<Conflict>> {
        let mut first: Option<(&[super::Datum], Oid)> = None;
        let mut adjacent = false;
        for (id, bound) in &self.items {
            let Bound::Range(start, end) = bound else {
                continue;
            };
            let lower = self.compare(lo, end)?;
            adjacent |= lower.is_eq();
            if lower.is_lt() && self.compare(start, hi)?.is_lt() {
                if let Some((best, _)) = first {
                    if !self.compare(start, best)?.is_lt() {
                        continue;
                    }
                }
                first = Some((start, *id));
            }
        }
        let Some((start, existing)) = first else {
            return Ok(None);
        };
        let lower = self.compare(lo, start)?;
        let upper = lower.is_lt();
        let probe = if upper { hi } else { lo };
        // Adjacent intervals sharing an endpoint differ at the last key.
        let mut index = if adjacent && lower.is_eq() {
            start.len() - 1
        } else {
            0
        };
        for (i, (a, b)) in start.iter().zip(probe).enumerate() {
            if !self.orders[i].compare(a, b)?.is_eq() {
                index = i;
                break;
            }
        }
        Ok(Some(Conflict::Range {
            existing,
            upper,
            index,
        }))
    }

    fn hash_conflict(&self, modulus: u32, remainder: u32) -> Option<Conflict> {
        let hashes = self.items.iter().filter_map(|(oid, b)| match *b {
            Bound::Hash { modulus, remainder } => Some((modulus, remainder, *oid)),
            _ => None,
        });
        // Existing moduli form a divisibility chain. Only the neighbours
        // of the new modulus need checking before comparing remainders.
        if let Some((m, _, id)) = hashes.clone().filter(|(m, ..)| *m <= modulus).max() {
            if !modulus.is_multiple_of(m) {
                return Some(Conflict::Modulus {
                    existing: id,
                    modulus: m,
                });
            }
        }
        if let Some((m, _, id)) = hashes.clone().filter(|(m, ..)| *m > modulus).min() {
            if !m.is_multiple_of(modulus) {
                return Some(Conflict::Modulus {
                    existing: id,
                    modulus: m,
                });
            }
        }
        hashes
            .filter_map(|(m, r, id)| {
                let unit = m.min(modulus);
                (remainder % unit == r % unit).then_some((remainder.max(r), id))
            })
            .min()
            .map(|(_, id)| Conflict::Hash(id))
    }
}
