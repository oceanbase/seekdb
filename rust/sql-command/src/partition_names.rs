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

use std::collections::{hash_map::Entry, HashMap};

#[derive(Clone, Copy)]
pub(crate) struct Collation {
    pub hash: fn(&[u8]) -> u64,
    pub equal: fn(&[u8], &[u8]) -> bool,
}

#[derive(Clone, Copy)]
pub(crate) enum Group {
    Partitions,
    Template,
    Children(usize),
}

#[derive(Clone, Copy)]
pub(crate) struct Slot {
    pub group: Group,
    pub index: usize,
}

#[derive(Clone, Copy)]
pub(crate) enum Operation {
    Create,
    Alter,
    Other,
}

pub(crate) enum Subpartitions {
    None,
    Template,
    Individual,
}

pub(crate) enum Count {
    Aggregate(i64),
    Template { parents: i64, children: i64 },
}

pub(crate) struct Layout {
    pub count: Count,
    pub partitioned: bool,
    pub subpartitions: Subpartitions,
}

pub(crate) enum Error<E> {
    ReadOrWrite(E),
    Duplicate(Vec<u8>),
    DuplicateChild(Vec<u8>),
    DuplicateParent,
    Limit,
    MissingLayout,
}

pub(crate) trait Catalog {
    type Error;

    fn count(&self, group: Group) -> Result<usize, Self::Error>;
    fn read(&self, slot: Slot) -> Result<Option<Vec<u8>>, Self::Error>;
    fn current_max_partition_index(&self) -> Result<i64, Self::Error>;
    fn set(&mut self, slot: Slot, name: &[u8]) -> Result<(), Self::Error>;
}

enum InsertError {
    Duplicate,
    Limit,
}

struct Names<T> {
    buckets: HashMap<u64, (T, Vec<T>)>,
    count: usize,
    limit: usize,
    collation: Collation,
}

impl<T: AsRef<[u8]>> Names<T> {
    fn new(limit: usize, collation: Collation) -> Self {
        Self {
            buckets: HashMap::new(),
            count: 0,
            limit,
            collation,
        }
    }

    fn insert(&mut self, name: T) -> Result<&[u8], (T, InsertError)> {
        let hash = (self.collation.hash)(name.as_ref());
        let full = self.count == self.limit;
        let registered = match self.buckets.entry(hash) {
            Entry::Vacant(slot) => {
                if full {
                    return Err((name, InsertError::Limit));
                }
                &slot.insert((name, Vec::new())).0
            }
            Entry::Occupied(slot) => {
                let (first, other) = slot.into_mut();
                if std::iter::once(&*first)
                    .chain(other.iter())
                    .any(|entry| (self.collation.equal)(entry.as_ref(), name.as_ref()))
                {
                    return Err((name, InsertError::Duplicate));
                }
                if full {
                    return Err((name, InsertError::Limit));
                }
                other.push(name);
                other.last().expect("inserted name")
            }
        };
        self.count += 1;
        Ok(registered.as_ref())
    }
}

pub(crate) fn preflight<'a, E>(
    entries: impl Iterator<Item = &'a [u8]>,
    limit: usize,
    collation: Collation,
) -> Result<(), Error<E>> {
    let mut names = Names::new(limit, collation);
    for name in entries {
        match names.insert(name) {
            Ok(_) => (),
            Err((name, InsertError::Duplicate)) => return Err(Error::Duplicate(name.to_vec())),
            Err((_, InsertError::Limit)) => return Err(Error::Limit),
        }
    }
    Ok(())
}

pub(crate) struct Naming {
    pub limit: usize,
    pub first_generated: i64,
    pub collation: Collation,
    pub operation: Operation,
}

impl Naming {
    pub(crate) fn finalize<C: Catalog>(
        &self,
        catalog: &mut C,
        layout: Layout,
        max_count: i64,
    ) -> Result<(), Error<C::Error>> {
        let count = match layout.count {
            Count::Template { parents, children } => {
                parents.checked_mul(children).ok_or(Error::Limit)?
            }
            Count::Aggregate(count) => count,
        };
        if count > max_count {
            return Err(Error::Limit);
        }
        if !layout.partitioned {
            return Err(Error::MissingLayout);
        }
        self.level(catalog, Group::Partitions)?;
        match layout.subpartitions {
            Subpartitions::Template => self.level(catalog, Group::Template),
            Subpartitions::Individual => self.individual(catalog),
            Subpartitions::None => Ok(()),
        }
    }

    pub(crate) fn level<C: Catalog>(
        &self,
        catalog: &mut C,
        group: Group,
    ) -> Result<(), Error<C::Error>> {
        let mut names = Names::new(self.limit, self.collation);
        let mut unnamed = Vec::new();
        let count = catalog.count(group).map_err(Error::ReadOrWrite)?;
        self.scan(catalog, group, count, &mut names, &mut unnamed)?;
        if matches!(self.operation, Operation::Create) {
            self.fill(catalog, &mut names, unnamed, self.first_generated)?;
        }
        Ok(())
    }

    pub(crate) fn individual<C: Catalog>(&self, catalog: &mut C) -> Result<(), Error<C::Error>> {
        let mut names = Names::new(self.limit, self.collation);
        let mut unnamed = Vec::new();
        for parent in 0..catalog
            .count(Group::Partitions)
            .map_err(Error::ReadOrWrite)?
        {
            let children = Group::Children(parent);
            let count = catalog.count(children).map_err(Error::ReadOrWrite)?;
            if let Some(name) = catalog
                .read(Slot {
                    group: Group::Partitions,
                    index: parent,
                })
                .map_err(Error::ReadOrWrite)?
            {
                match names.insert(name) {
                    Ok(_) => (),
                    Err((_, InsertError::Duplicate)) => return Err(Error::DuplicateParent),
                    Err((_, InsertError::Limit)) => return Err(Error::Limit),
                }
            }
            self.scan(catalog, children, count, &mut names, &mut unnamed)?;
        }
        if !unnamed.is_empty() {
            let seed = match self.operation {
                Operation::Alter => self
                    .first_generated
                    .checked_add(
                        catalog
                            .current_max_partition_index()
                            .map_err(Error::ReadOrWrite)?,
                    )
                    .ok_or(Error::Limit)?,
                Operation::Create => self.first_generated,
                Operation::Other => return Ok(()),
            };
            self.fill(catalog, &mut names, unnamed, seed)?;
        }
        Ok(())
    }

    fn scan<C: Catalog>(
        &self,
        catalog: &C,
        group: Group,
        count: usize,
        names: &mut Names<Vec<u8>>,
        unnamed: &mut Vec<Slot>,
    ) -> Result<(), Error<C::Error>> {
        for index in 0..count {
            let slot = Slot { group, index };
            let Some(name) = catalog.read(slot).map_err(Error::ReadOrWrite)? else {
                unnamed.push(slot);
                continue;
            };
            match names.insert(name) {
                Ok(_) => (),
                Err((_, InsertError::Limit)) => return Err(Error::Limit),
                Err((name, InsertError::Duplicate)) => {
                    return Err(if matches!(group, Group::Children(_)) {
                        Error::DuplicateChild(name)
                    } else {
                        Error::Duplicate(name)
                    })
                }
            }
        }
        Ok(())
    }

    fn fill<C: Catalog>(
        &self,
        catalog: &mut C,
        names: &mut Names<Vec<u8>>,
        unnamed: Vec<Slot>,
        mut suffix: i64,
    ) -> Result<(), Error<C::Error>> {
        for slot in unnamed {
            loop {
                let name = format!("P{suffix}").into_bytes();
                suffix = suffix.checked_add(1).ok_or(Error::Limit)?;
                match names.insert(name) {
                    Ok(name) => {
                        catalog.set(slot, name).map_err(Error::ReadOrWrite)?;
                        break;
                    }
                    Err((_, InsertError::Duplicate)) => (),
                    Err((_, InsertError::Limit)) => return Err(Error::Limit),
                }
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_duplicate_at_capacity_keeps_its_duplicate_diagnostic() {
        let collation = Collation {
            hash: |_| 0,
            equal: |left, right| left.eq_ignore_ascii_case(right),
        };
        let duplicates = [b"first".as_slice(), b"second", b"FIRST"];
        let result = preflight::<()>(duplicates.into_iter(), 2, collation);
        assert!(matches!(result, Err(Error::Duplicate(name)) if name == b"FIRST"));

        let distinct = [b"first".as_slice(), b"second", b"third"];
        assert!(matches!(
            preflight::<()>(distinct.into_iter(), 2, collation),
            Err(Error::Limit)
        ));
    }
}
