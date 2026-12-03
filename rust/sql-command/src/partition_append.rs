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


#[derive(Clone, Copy)]
pub(crate) enum Family {
    Range,
    List,
    Unsupported,
}

pub(crate) struct Facts {
    pub partitioned: bool,
    pub composite: bool,
    pub family: Family,
    pub has_existing: bool,
    pub has_proposed: bool,
    pub existing_count: i64,
    pub proposed_count: i64,
    pub total: i64,
    pub limit: i64,
}

pub(crate) struct Parent<'a> {
    pub name: &'a [u8],
    pub child_count: i64,
    pub has_children: bool,
}

#[derive(Clone, Copy)]
pub(crate) enum Group {
    Partitions,
    Children { existing: i64, proposed: i64 },
}

pub(crate) trait Catalog {
    type Error;

    fn parent(&self, proposed: bool, slot: i64) -> Result<Parent<'_>, Self::Error>;
    fn child(&self, proposed: bool, parent: i64, slot: i64) -> Result<&[u8], Self::Error>;
    fn range_pair(&self, group: Group, previous_proposed: bool, previous: i64, next: i64) -> Result<bool, Self::Error>;
    fn list_values(&self, group: Group) -> Result<(), Self::Error>;
}

pub(crate) trait IndexCatalog: Catalog {
    fn max_parent_index(&self) -> Result<i64, Self::Error>;
    fn existing_parent_indexes(&self, slot: i64) -> Result<ExistingParent, Self::Error>;
    fn proposed_child_index(&self, parent: i64, child: i64) -> Result<i64, Self::Error>;
}

pub(crate) struct ExistingParent {
    pub id: i64,
    pub max_child_index: i64,
}

pub(crate) enum IndexLayout {
    NewParents { requests: i64, composite: bool },
    ExistingParents { requests: i64, existing: i64 },
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct IndexAssignment {
    pub parent: i64,
    pub children: Vec<i64>,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Error<E> {
    Catalog(E),
    InvalidLayout,
    NotPartitioned,
    RequiresRangeOrList,
    Limit,
    DuplicateParent(Vec<u8>),
    DuplicateChild(Vec<u8>),
    UnknownParent,
    RangeOrder,
}

pub(crate) fn plan_indexes<C: IndexCatalog>(
    catalog: &C, layout: IndexLayout, equal: impl Fn(&[u8], &[u8]) -> bool,
) -> Result<Vec<IndexAssignment>, Error<C::Error>> {
    use crate::partition_definition::{visit_catalog_partition_targets, CatalogRemovalError, RemovalNameSource};

    let mut assignments = Vec::new();
    match layout {
        IndexLayout::NewParents { requests, composite } => {
            let max = catalog.max_parent_index().map_err(Error::Catalog)?;
            for slot in 0..requests {
                let parent = catalog.parent(true, slot).map_err(Error::Catalog)?;
                let mut children = Vec::new();
                if composite {
                    for child in 0..parent.child_count {
                        let index = catalog.proposed_child_index(slot, child).map_err(Error::Catalog)?;
                        if index >= 0 && index != child {
                            return Err(Error::InvalidLayout);
                        }
                        children.push(child);
                    }
                }
                let parent = next_index(max, slot).ok_or(Error::InvalidLayout)?;
                assignments.push(IndexAssignment { parent, children });
            }
        }
        IndexLayout::ExistingParents { requests, existing } => {
            let mut parents = Vec::new();
            visit_catalog_partition_targets(
                requests, existing,
                |source, slot| catalog.parent(matches!(source, RemovalNameSource::Requested), slot).map(|parent| parent.name),
                equal, |slot| parents.push(slot),
            ).map_err(|error| match error {
                CatalogRemovalError::Read(error) => Error::Catalog(error),
                CatalogRemovalError::UnknownPartition => Error::UnknownParent,
                _ => Error::InvalidLayout,
            })?;
            for (slot, existing) in (0..requests).zip(parents) {
                let parent = catalog.existing_parent_indexes(existing).map_err(Error::Catalog)?;
                let count = catalog.parent(true, slot).map_err(Error::Catalog)?.child_count;
                let mut children = Vec::new();
                for child in 0..count {
                    catalog.proposed_child_index(slot, child).map_err(Error::Catalog)?;
                    children.push(next_index(parent.max_child_index, child).ok_or(Error::InvalidLayout)?);
                }
                assignments.push(IndexAssignment { parent: parent.id, children });
            }
        }
    }
    Ok(assignments)
}

fn next_index(max: i64, slot: i64) -> Option<i64> {
    max.checked_add(slot)?.checked_add(1)
}

pub(crate) fn validate<C: Catalog>(
    catalog: &C, facts: Facts, subpartition: bool, equal: impl Fn(&[u8], &[u8]) -> bool,
) -> Result<(), Error<C::Error>> {
    if !facts.has_proposed || (!subpartition && !facts.has_existing) {
        return Err(Error::InvalidLayout);
    }
    let mut added = facts.proposed_count;
    if subpartition {
        added = 0;
        for proposed in 0..facts.proposed_count {
            added += catalog.parent(true, proposed).map_err(Error::Catalog)?.child_count;
        }
    }
    if !facts.partitioned {
        return Err(Error::NotPartitioned);
    }
    if matches!(facts.family, Family::Unsupported) {
        return Err(Error::RequiresRangeOrList);
    }
    if facts.total + added > facts.limit {
        return Err(Error::Limit);
    }

    let mut existing_parents = Vec::new();
    for proposed_slot in 0..facts.proposed_count {
        let proposed = catalog.parent(true, proposed_slot).map_err(Error::Catalog)?;
        if subpartition && (!proposed.has_children || proposed.child_count == 0) {
            return Err(Error::InvalidLayout);
        }
        for existing_slot in 0..facts.existing_count {
            let existing = catalog.parent(false, existing_slot).map_err(Error::Catalog)?;
            if equal(existing.name, proposed.name) {
                if subpartition {
                    existing_parents.push(existing_slot);
                } else {
                    return Err(Error::DuplicateParent(proposed.name.to_vec()));
                }
            }
            if subpartition || facts.composite {
                if !proposed.has_children || proposed.child_count == 0 {
                    return Err(Error::InvalidLayout);
                }
                for child_index in 0..proposed.child_count {
                    // ADD PARTITION only reads a proposed child when there is a pair to compare.
                    if !subpartition && existing.child_count <= 0 {
                        break;
                    }
                    let child = catalog.child(true, proposed_slot, child_index).map_err(Error::Catalog)?;
                    if subpartition && equal(existing.name, child) {
                        return Err(Error::DuplicateChild(child.to_vec()));
                    }
                    for index in 0..existing.child_count {
                        let name = catalog.child(false, existing_slot, index).map_err(Error::Catalog)?;
                        if equal(name, child) {
                            return Err(Error::DuplicateChild(name.to_vec()));
                        }
                    }
                }
            }
        }
        if subpartition && existing_parents.is_empty() {
            return Err(Error::UnknownParent);
        }
    }

    if subpartition {
        if existing_parents.len() as i64 != facts.proposed_count {
            return Err(Error::InvalidLayout);
        }
        for (proposed, existing) in (0..facts.proposed_count).zip(existing_parents) {
            let existing_count = catalog.parent(false, existing).map_err(Error::Catalog)?.child_count;
            let proposed_count = catalog.parent(true, proposed).map_err(Error::Catalog)?.child_count;
            check_bounds(catalog, facts.family, Group::Children { existing, proposed }, existing_count, proposed_count)?;
        }
    } else {
        check_bounds(catalog, facts.family, Group::Partitions, facts.existing_count, facts.proposed_count)?;
    }
    Ok(())
}

fn check_bounds<C: Catalog>(
    catalog: &C, family: Family, group: Group, existing: i64, proposed: i64,
) -> Result<(), Error<C::Error>> {
    match family {
        Family::List => catalog.list_values(group).map_err(Error::Catalog),
        Family::Range => {
            if existing <= 0 {
                return Err(Error::InvalidLayout);
            }
            for next in 0..proposed {
                let previous = if next == 0 { existing - 1 } else { next - 1 };
                if !catalog.range_pair(group, next > 0, previous, next).map_err(Error::Catalog)? {
                    return Err(Error::RangeOrder);
                }
            }
            Ok(())
        }
        Family::Unsupported => Err(Error::RequiresRangeOrList),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn append_indexes_advance_from_catalog_maxima_and_keep_explicit_child_positions() {
        struct Indexes { child: i64 }
        impl Catalog for Indexes {
            type Error = ();

            fn parent(&self, proposed: bool, slot: i64) -> Result<Parent<'_>, ()> {
                let names: [&[u8]; 2] = [b"p0", b"p1"];
                Ok(Parent { name: names[slot as usize], child_count: if proposed { 2 } else { 4 }, has_children: true })
            }
            fn child(&self, _: bool, _: i64, _: i64) -> Result<&[u8], ()> { Err(()) }
            fn range_pair(&self, _: Group, _: bool, _: i64, _: i64) -> Result<bool, ()> { Err(()) }
            fn list_values(&self, _: Group) -> Result<(), ()> { Err(()) }
        }
        impl IndexCatalog for Indexes {
            fn max_parent_index(&self) -> Result<i64, ()> { Ok(8) }
            fn existing_parent_indexes(&self, slot: i64) -> Result<ExistingParent, ()> {
                Ok(ExistingParent { id: 101 + slot, max_child_index: 11 + slot })
            }
            fn proposed_child_index(&self, _: i64, child: i64) -> Result<i64, ()> {
                Ok(if child == 0 { self.child } else { 1 })
            }
        }
        let new_parents = IndexLayout::NewParents { requests: 2, composite: true };
        assert_eq!(plan_indexes(&Indexes { child: -1 }, new_parents, <[u8]>::eq_ignore_ascii_case), Ok(vec![
            IndexAssignment { parent: 9, children: vec![0, 1] },
            IndexAssignment { parent: 10, children: vec![0, 1] },
        ]));
        let existing = IndexLayout::ExistingParents { requests: 2, existing: 2 };
        assert_eq!(plan_indexes(&Indexes { child: -1 }, existing, <[u8]>::eq_ignore_ascii_case), Ok(vec![
            IndexAssignment { parent: 101, children: vec![12, 13] },
            IndexAssignment { parent: 102, children: vec![13, 14] },
        ]));
        let new_parent = IndexLayout::NewParents { requests: 1, composite: true };
        assert_eq!(plan_indexes(&Indexes { child: 1 }, new_parent, <[u8]>::eq_ignore_ascii_case), Err(Error::InvalidLayout));
    }

    struct RangeCatalog<'a> {
        existing: &'a [(&'a [u8], i32)],
        proposed: &'a [(&'a [u8], i32)],
    }

    impl Catalog for RangeCatalog<'_> {
        type Error = ();

        fn parent(&self, proposed: bool, slot: i64) -> Result<Parent<'_>, ()> {
            let parts = if proposed { self.proposed } else { self.existing };
            Ok(Parent { name: parts[slot as usize].0, child_count: 0, has_children: false })
        }

        fn child(&self, _: bool, _: i64, _: i64) -> Result<&[u8], ()> {
            Err(())
        }

        fn range_pair(&self, _: Group, previous_proposed: bool, previous: i64, next: i64) -> Result<bool, ()> {
            let parts = if previous_proposed { self.proposed } else { self.existing };
            Ok(parts[previous as usize].1 < self.proposed[next as usize].1)
        }

        fn list_values(&self, _: Group) -> Result<(), ()> {
            Err(())
        }
    }

    #[test]
    fn duplicate_names_precede_range_errors_and_each_new_bound_advances_the_boundary() {
        let existing: [(&[u8], i32); 2] = [(b"p0", 10), (b"p1", 20)];
        let append = |proposed: &[(&[u8], i32)]| {
            validate(
                &RangeCatalog { existing: &existing, proposed },
                Facts {
                    partitioned: true,
                    composite: false,
                    family: Family::Range,
                    has_existing: true,
                    has_proposed: true,
                    existing_count: existing.len() as i64,
                    proposed_count: proposed.len() as i64,
                    total: 2,
                    limit: 10,
                },
                false,
                <[u8]>::eq_ignore_ascii_case,
            )
        };
        assert_eq!(append(&[(b"lower", 15), (b"P1", 25)]), Err(Error::DuplicateParent(b"P1".to_vec())));
        assert_eq!(append(&[(b"first", 30), (b"second", 25)]), Err(Error::RangeOrder));
        assert_eq!(append(&[(b"first", 25), (b"second", 30)]), Ok(()));
    }
}
