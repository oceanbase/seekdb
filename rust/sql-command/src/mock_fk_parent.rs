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

use std::collections::{HashMap, HashSet};

pub(crate) struct NamedColumn<'a> {
    pub name: &'a [u8],
    pub id: u64,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum BindMode {
    CreateTable,
    AlterTable,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum BindError {
    MissingCatalogColumns,
    DuplicateColumn(usize),
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum BindingOperation {
    CreateParent,
    AddColumns,
    Version,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct ColumnBinding {
    pub id: u64,
    pub insert: bool,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct BindingPlan {
    pub operation: BindingOperation,
    pub columns: Vec<ColumnBinding>,
}

pub(crate) fn bind_columns<'a>(
    mode: BindMode,
    existing: bool,
    staged: &[NamedColumn<'a>],
    original: Option<&[NamedColumn<'a>]>,
    requested: impl Iterator<Item = &'a [u8]>,
) -> Result<BindingPlan, BindError> {
    let mut last_id = if let Some(column) = staged.last() {
        column.id
    } else if existing {
        original
            .and_then(<[NamedColumn<'_>]>::last)
            .ok_or(BindError::MissingCatalogColumns)?
            .id
    } else {
        0
    };
    let mut pending = HashMap::new();
    for column in staged {
        pending.entry(column.name).or_insert(column.id);
    }
    let original_by_name = original.map(|columns| {
        let mut names = HashMap::with_capacity(columns.len());
        for column in columns {
            names.entry(column.name).or_insert(column.id);
        }
        names
    });
    let mut bindings = Vec::new();
    let mut adds_columns = !staged.is_empty();
    let reuse_pending = mode == BindMode::CreateTable || !existing;
    for (slot, name) in requested.enumerate() {
        let id = if let Some(id) = pending.get(name).copied() {
            if mode == BindMode::AlterTable && !existing {
                return Err(BindError::DuplicateColumn(slot));
            }
            Some(id)
        } else if existing {
            original_by_name
                .as_ref()
                .ok_or(BindError::MissingCatalogColumns)?
                .get(name)
                .copied()
        } else {
            None
        };
        if let Some(id) = id {
            bindings.push(ColumnBinding { id, insert: false });
        } else {
            last_id = last_id.wrapping_add(1);
            if reuse_pending {
                pending.insert(name, last_id);
            }
            bindings.push(ColumnBinding {
                id: last_id,
                insert: true,
            });
            adds_columns = true;
        }
    }
    let operation = if !existing {
        BindingOperation::CreateParent
    } else if adds_columns {
        BindingOperation::AddColumns
    } else {
        BindingOperation::Version
    };
    Ok(BindingPlan {
        operation,
        columns: bindings,
    })
}

pub(crate) struct RemovedKey {
    pub parent: u64,
    pub id: u64,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum StagingLookup {
    Pending,
    Absent,
    Invalid,
}

pub(crate) trait CreateStaging {
    type Error;

    fn read_previous(&mut self, id: u64) -> Result<bool, Self::Error>;
    fn lookup_staged(&mut self) -> Result<StagingLookup, Self::Error>;
    fn allocate(&mut self) -> Result<(), Self::Error>;
    fn clone_previous(&mut self) -> Result<(), Self::Error>;
    fn initialize_new(&mut self) -> Result<(), Self::Error>;
    fn register(&mut self) -> Result<(), Self::Error>;
    fn bind_columns(&mut self) -> Result<(), Self::Error>;
}

#[derive(Debug, Eq, PartialEq)]
pub(crate) enum StagingError<E> {
    Catalog(E),
    MissingPrevious,
    InvalidMock,
}

pub(crate) fn stage_created_parent<C: CreateStaging>(
    catalog: &mut C,
    is_mock: bool,
    previous: Option<u64>,
) -> Result<(), StagingError<C::Error>> {
    use StagingError::{Catalog, InvalidMock, MissingPrevious};

    if !is_mock {
        return Err(InvalidMock);
    }
    if let Some(id) = previous {
        if !catalog.read_previous(id).map_err(Catalog)? {
            return Err(MissingPrevious);
        }
    }
    match catalog.lookup_staged().map_err(Catalog)? {
        StagingLookup::Pending => (),
        StagingLookup::Invalid => return Err(InvalidMock),
        StagingLookup::Absent => {
            catalog.allocate().map_err(Catalog)?;
            if previous.is_some() {
                catalog.clone_previous().map_err(Catalog)?;
            } else {
                catalog.initialize_new().map_err(Catalog)?;
            }
            catalog.register().map_err(Catalog)?;
        }
    }
    catalog.bind_columns().map_err(Catalog)
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum PublicationOperation {
    Insert,
    Alter,
    Replace,
    Unsupported,
}

pub(crate) struct VersionTarget {
    pub id: u64,
    pub offline_ddl_allowed: bool,
}

pub(crate) trait PublicationCatalog {
    type Error;

    fn prepare(&mut self, slot: usize) -> Result<Option<PublicationOperation>, Self::Error>;
    fn insert(&mut self, slot: usize) -> Result<(), Self::Error>;
    fn alter(&mut self, slot: usize) -> Result<(), Self::Error>;
    fn replace(&mut self, slot: usize, previous: u64) -> Result<Option<usize>, Self::Error>;
    fn child_version(&mut self, slot: usize, child: usize) -> Result<Option<VersionTarget>, Self::Error>;
    fn refresh_version(&mut self, table: VersionTarget) -> Result<(), Self::Error>;
}

#[derive(Debug, Eq, PartialEq)]
pub(crate) enum PublicationError<E> {
    Catalog(E),
    MissingSchema,
    Unsupported,
}

pub(crate) fn publish<C: PublicationCatalog>(
    catalog: &mut C,
    count: usize,
    replacement: Option<u64>,
    parent: u64,
) -> Result<(), PublicationError<C::Error>> {
    use PublicationError::{Catalog, MissingSchema, Unsupported};
    use PublicationOperation::*;

    for slot in 0..count {
        match catalog.prepare(slot).map_err(Catalog)?.ok_or(MissingSchema)? {
            Insert => catalog.insert(slot).map_err(Catalog)?,
            Alter => catalog.alter(slot).map_err(Catalog)?,
            Replace => {
                let previous = replacement.ok_or(MissingSchema)?;
                let children = catalog.replace(slot, previous).map_err(Catalog)?.ok_or(MissingSchema)?;
                for child in 0..children {
                    let child = catalog.child_version(slot, child).map_err(Catalog)?.ok_or(MissingSchema)?;
                    catalog.refresh_version(child).map_err(Catalog)?;
                }
                catalog.refresh_version(VersionTarget { id: parent, offline_ddl_allowed: false }).map_err(Catalog)?;
            }
            PublicationOperation::Unsupported => return Err(Unsupported),
        }
    }
    Ok(())
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Update {
    Version(Vec<usize>),
    DropParent,
    DropColumns(Vec<usize>),
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum RemovalError<E> {
    Catalog(E),
    MissingColumn(u64),
}

pub(crate) trait Catalog {
    type Error;

    fn removed_key(&self, slot: usize) -> Result<RemovedKey, Self::Error>;
    fn load_parent(&mut self, parent: u64) -> Result<(), Self::Error>;
    fn original_keys(&self, slot: usize) -> Vec<u64>;
    fn retain_keys(&mut self, slot: usize, keys: &[usize]) -> Result<(), Self::Error>;
    fn original_columns(&self, slot: usize) -> Vec<u64>;
    fn key_columns(&self, slot: usize, key: usize) -> Vec<u64>;
    fn stage_update(&mut self, slot: usize, update: Update) -> Result<(), Self::Error>;
}

fn project_columns(
    original: Vec<u64>,
    references: impl Iterator<Item = u64>,
) -> Result<Update, u64> {
    let mut slots = HashMap::with_capacity(original.len());
    for (slot, column) in original.iter().copied().enumerate() {
        slots.entry(column).or_insert(slot);
    }
    let mut seen = HashSet::new();
    let mut projection = Vec::new();
    for column in references {
        if seen.insert(column) {
            projection.push(*slots.get(&column).ok_or(column)?);
        }
    }
    if projection.len() == original.len() {
        Ok(Update::Version(projection))
    } else if projection.is_empty() {
        Ok(Update::DropParent)
    } else {
        let removed = original
            .into_iter()
            .enumerate()
            .filter_map(|(slot, id)| (!seen.contains(&id)).then_some(slot))
            .collect();
        Ok(Update::DropColumns(removed))
    }
}

pub(crate) fn remove_keys<C: Catalog>(
    catalog: &mut C,
    count: usize,
) -> Result<(), RemovalError<C::Error>> {
    let mut parent_slots = HashMap::new();
    let mut removed_keys = Vec::<HashSet<u64>>::new();
    for slot in 0..count {
        let key = catalog.removed_key(slot).map_err(RemovalError::Catalog)?;
        let group = match parent_slots.entry(key.parent) {
            std::collections::hash_map::Entry::Occupied(entry) => *entry.get(),
            std::collections::hash_map::Entry::Vacant(entry) => {
                catalog
                    .load_parent(key.parent)
                    .map_err(RemovalError::Catalog)?;
                let group = removed_keys.len();
                entry.insert(group);
                removed_keys.push(HashSet::new());
                group
            }
        };
        removed_keys[group].insert(key.id);
    }

    for (slot, removed) in removed_keys.iter().enumerate() {
        let keys = catalog.original_keys(slot);
        let retained: Vec<_> = keys
            .into_iter()
            .enumerate()
            .filter_map(|(i, id)| (!removed.contains(&id)).then_some(i))
            .collect();
        catalog
            .retain_keys(slot, &retained)
            .map_err(RemovalError::Catalog)?;
        let references = retained
            .into_iter()
            .flat_map(|key| catalog.key_columns(slot, key));
        let update = project_columns(catalog.original_columns(slot), references)
            .map_err(RemovalError::MissingColumn)?;
        catalog
            .stage_update(slot, update)
            .map_err(RemovalError::Catalog)?;
    }
    Ok(())
}

pub(crate) struct DropKey {
    pub self_reference: bool,
    pub child_is_dropping: bool,
    pub child_is_target: bool,
}

pub(crate) enum DropRejection {
    Referenced,
    MultipleTables,
    CrossDatabase,
}

pub(crate) trait DropCatalog {
    type Error;

    fn key(&self, slot: usize) -> DropKey;
    fn lookup_child(&mut self, slot: usize) -> Result<bool, Self::Error>;
    fn reject(&self, reason: DropRejection) -> Self::Error;
    fn begin_parent(&mut self) -> Result<(), Self::Error>;
    fn add_key(&mut self, slot: usize) -> Result<(), Self::Error>;
    fn key_columns(&self, slot: usize) -> Vec<u64>;
    fn add_column(&mut self, column: u64) -> Result<(), Self::Error>;
}

pub(crate) fn prepare_parent_for_drop<C: DropCatalog>(
    catalog: &mut C,
    key_count: usize,
    is_child: bool,
    foreign_key_checks: bool,
    multiple_tables: bool,
) -> Result<bool, C::Error> {
    let Some((violated, key)) = (0..key_count)
        .map(|slot| (slot, catalog.key(slot)))
        .find(|(_, key)| !(key.child_is_dropping || is_child && key.child_is_target))
    else {
        return Ok(false);
    };
    let same_database = catalog.lookup_child(violated)?;
    if foreign_key_checks {
        return Err(catalog.reject(DropRejection::Referenced));
    }
    if multiple_tables {
        return Err(catalog.reject(DropRejection::MultipleTables));
    }
    if !same_database {
        return Err(catalog.reject(DropRejection::CrossDatabase));
    }
    catalog.begin_parent()?;
    if key.child_is_target {
        return Ok(true);
    }
    let mut seen = HashSet::new();
    for slot in 0..key_count {
        let key = catalog.key(slot);
        if key.child_is_dropping || key.self_reference {
            continue;
        }
        catalog.add_key(slot)?;
        for column in catalog.key_columns(slot) {
            if seen.insert(column) {
                catalog.add_column(column)?;
            }
        }
    }
    Ok(true)
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum ReplacementReference {
    Primary,
    Unique(u64),
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum ReplacementError<E> {
    Catalog(E),
    NoMatchingKey,
}

pub(crate) struct UniqueKey {
    pub id: u64,
    pub columns: Vec<u64>,
}

pub(crate) trait ReplacementCatalog {
    type Error;

    fn referenced_columns(&self, slot: usize) -> Vec<u64>;
    fn real_column(&self, mock_column: u64) -> Result<u64, Self::Error>;
    fn primary_columns(&self) -> Result<Vec<u64>, Self::Error>;
    fn unique_key(&self, slot: usize) -> Result<Option<UniqueKey>, Self::Error>;
    fn stage(
        &mut self,
        slot: usize,
        columns: &[u64],
        reference: ReplacementReference,
    ) -> Result<(), Self::Error>;
}

pub(crate) fn bind_replacement<C: ReplacementCatalog>(
    catalog: &mut C,
    foreign_key_count: usize,
    index_count: usize,
) -> Result<(), ReplacementError<C::Error>> {
    use ReplacementError::{Catalog, NoMatchingKey};

    for slot in 0..foreign_key_count {
        let columns = catalog
            .referenced_columns(slot)
            .into_iter()
            .map(|column| catalog.real_column(column))
            .collect::<Result<Vec<_>, _>>()
            .map_err(Catalog)?;
        let mut sorted = columns.clone();
        sorted.sort_unstable();
        let matches = |mut candidate: Vec<u64>| {
            if sorted.is_empty() || sorted.len() != candidate.len() {
                return false;
            }
            candidate.sort_unstable();
            candidate == sorted
        };
        let reference = if matches(catalog.primary_columns().map_err(Catalog)?) {
            ReplacementReference::Primary
        } else {
            let mut reference = None;
            for index in 0..index_count {
                let Some(key) = catalog.unique_key(index).map_err(Catalog)? else {
                    continue;
                };
                if matches(key.columns) {
                    reference = Some(ReplacementReference::Unique(key.id));
                    break;
                }
            }
            reference.ok_or(NoMatchingKey)?
        };
        catalog.stage(slot, &columns, reference).map_err(Catalog)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Staging {
        previous_exists: bool,
        lookup: StagingLookup,
        calls: Vec<&'static str>,
    }

    impl CreateStaging for Staging {
        type Error = ();

        fn read_previous(&mut self, id: u64) -> Result<bool, ()> {
            assert_eq!(id, 9);
            self.calls.push("read catalog");
            Ok(self.previous_exists)
        }

        fn lookup_staged(&mut self) -> Result<StagingLookup, ()> {
            self.calls.push("lookup");
            Ok(self.lookup)
        }

        fn allocate(&mut self) -> Result<(), ()> {
            self.calls.push("allocate");
            Ok(())
        }

        fn clone_previous(&mut self) -> Result<(), ()> {
            self.calls.push("clone");
            Ok(())
        }

        fn initialize_new(&mut self) -> Result<(), ()> {
            self.calls.push("initialize");
            Ok(())
        }

        fn register(&mut self) -> Result<(), ()> {
            self.calls.push("register");
            Ok(())
        }

        fn bind_columns(&mut self) -> Result<(), ()> {
            self.calls.push("bind");
            Ok(())
        }
    }

    #[test]
    fn create_staging_resolves_previous_before_reusing_or_initializing() {
        let mut catalog = Staging {
            previous_exists: false,
            lookup: StagingLookup::Pending,
            calls: vec![],
        };
        assert_eq!(stage_created_parent(&mut catalog, true, Some(9)), Err(StagingError::MissingPrevious));
        assert_eq!(catalog.calls, ["read catalog"]);
        catalog.calls.clear();
        catalog.previous_exists = true;
        assert_eq!(stage_created_parent(&mut catalog, true, Some(9)), Ok(()));
        assert_eq!(catalog.calls, ["read catalog", "lookup", "bind"]);
        catalog.calls.clear();
        catalog.lookup = StagingLookup::Absent;
        assert_eq!(stage_created_parent(&mut catalog, true, Some(9)), Ok(()));
        assert_eq!(catalog.calls, ["read catalog", "lookup", "allocate", "clone", "register", "bind"]);
        catalog.calls.clear();
        assert_eq!(stage_created_parent(&mut catalog, true, None), Ok(()));
        assert_eq!(catalog.calls, ["lookup", "allocate", "initialize", "register", "bind"]);
    }

    #[derive(Debug, PartialEq, Eq)]
    enum PublicationCall {
        Prepare(usize),
        Insert(usize),
        Alter(usize),
        Replace(usize, u64),
        Child(usize, usize),
        Refresh(u64, bool),
    }

    #[derive(Default)]
    struct Publication {
        calls: Vec<PublicationCall>,
        fail_refresh: bool,
    }

    impl PublicationCatalog for Publication {
        type Error = &'static str;

        fn prepare(&mut self, slot: usize) -> Result<Option<PublicationOperation>, Self::Error> {
            self.calls.push(PublicationCall::Prepare(slot));
            Ok(Some([PublicationOperation::Insert, PublicationOperation::Replace, PublicationOperation::Alter][slot]))
        }

        fn insert(&mut self, slot: usize) -> Result<(), Self::Error> {
            self.calls.push(PublicationCall::Insert(slot));
            Ok(())
        }

        fn alter(&mut self, slot: usize) -> Result<(), Self::Error> {
            self.calls.push(PublicationCall::Alter(slot));
            Ok(())
        }

        fn replace(&mut self, slot: usize, previous: u64) -> Result<Option<usize>, Self::Error> {
            self.calls.push(PublicationCall::Replace(slot, previous));
            Ok(Some(2))
        }

        fn child_version(&mut self, slot: usize, child: usize) -> Result<Option<VersionTarget>, Self::Error> {
            self.calls.push(PublicationCall::Child(slot, child));
            Ok(Some(VersionTarget { id: 7, offline_ddl_allowed: true }))
        }

        fn refresh_version(&mut self, table: VersionTarget) -> Result<(), Self::Error> {
            self.calls.push(PublicationCall::Refresh(table.id, table.offline_ddl_allowed));
            if self.fail_refresh {
                return Err("version");
            }
            Ok(())
        }
    }

    #[test]
    fn publication_preserves_staged_and_child_order_and_refreshes_parent_last() {
        use PublicationCall::*;
        let mut catalog = Publication::default();
        assert_eq!(publish(&mut catalog, 3, Some(9), 8), Ok(()));
        assert_eq!(catalog.calls, [
            Prepare(0), Insert(0), Prepare(1), Replace(1, 9), Child(1, 0), Refresh(7, true),
            Child(1, 1), Refresh(7, true), Refresh(8, false), Prepare(2), Alter(2),
        ]);

        let mut catalog = Publication { fail_refresh: true, ..Publication::default() };
        assert_eq!(publish(&mut catalog, 3, Some(9), 8), Err(PublicationError::Catalog("version")));
        assert_eq!(catalog.calls, [Prepare(0), Insert(0), Prepare(1), Replace(1, 9), Child(1, 0), Refresh(7, true)]);
    }

    #[derive(Default)]
    struct Replacement {
        primary: Vec<u64>,
        indexes: Vec<Result<Option<UniqueKey>, &'static str>>,
        staged: Vec<(usize, Vec<u64>, ReplacementReference)>,
    }

    impl ReplacementCatalog for Replacement {
        type Error = &'static str;

        fn referenced_columns(&self, slot: usize) -> Vec<u64> {
            if slot == 0 {
                vec![2, 1]
            } else {
                vec![3, 2]
            }
        }

        fn real_column(&self, column: u64) -> Result<u64, Self::Error> {
            Ok(column + 10)
        }

        fn primary_columns(&self) -> Result<Vec<u64>, Self::Error> {
            Ok(self.primary.clone())
        }

        fn unique_key(&self, slot: usize) -> Result<Option<UniqueKey>, Self::Error> {
            self.indexes[slot].as_ref().map_err(|error| *error).map(|key| {
                key.as_ref().map(|key| UniqueKey {
                    id: key.id,
                    columns: key.columns.clone(),
                })
            })
        }

        fn stage(
            &mut self,
            slot: usize,
            columns: &[u64],
            reference: ReplacementReference,
        ) -> Result<(), Self::Error> {
            self.staged.push((slot, columns.to_vec(), reference));
            Ok(())
        }
    }

    #[test]
    fn replacement_binds_primary_then_first_unique_without_reordering_reference_columns() {
        let mut catalog = Replacement {
            primary: vec![11, 12],
            indexes: vec![
                Ok(None),
                Ok(Some(UniqueKey { id: 41, columns: vec![12, 13] })),
                Err("unreadable index"),
            ],
            ..Default::default()
        };
        assert_eq!(bind_replacement(&mut catalog, 1, 3), Ok(()));
        assert_eq!(
            catalog.staged,
            [(0, vec![12, 11], ReplacementReference::Primary)]
        );
        catalog.staged.clear();
        assert_eq!(bind_replacement(&mut catalog, 2, 3), Ok(()));
        assert_eq!(
            catalog.staged,
            [
                (0, vec![12, 11], ReplacementReference::Primary),
                (1, vec![13, 12], ReplacementReference::Unique(41)),
            ]
        );
    }

    #[test]
    fn replacement_rejects_partial_keys_and_keeps_catalog_failure_order() {
        let mut catalog = Replacement {
            primary: vec![11],
            indexes: vec![
                Ok(Some(UniqueKey { id: 41, columns: vec![11, 12, 13] })),
                Err("unreadable index"),
            ],
            ..Default::default()
        };
        assert_eq!(
            bind_replacement(&mut catalog, 1, 1),
            Err(ReplacementError::NoMatchingKey)
        );
        assert_eq!(
            bind_replacement(&mut catalog, 1, 2),
            Err(ReplacementError::Catalog("unreadable index"))
        );
        assert!(catalog.staged.is_empty());
    }

    #[derive(Debug, PartialEq, Eq)]
    enum DropEvent {
        Child(usize),
        Begin,
        Key(usize),
        Column(u64),
    }

    struct DropWriter {
        child: Result<bool, &'static str>,
        events: Vec<DropEvent>,
    }

    impl DropCatalog for DropWriter {
        type Error = &'static str;

        fn key(&self, slot: usize) -> DropKey {
            DropKey {
                self_reference: slot == 1,
                child_is_dropping: slot == 0,
                child_is_target: slot == 1,
            }
        }

        fn lookup_child(&mut self, slot: usize) -> Result<bool, Self::Error> {
            self.events.push(DropEvent::Child(slot));
            self.child
        }

        fn reject(&self, reason: DropRejection) -> Self::Error {
            match reason {
                DropRejection::Referenced => "referenced",
                DropRejection::MultipleTables => "multiple tables",
                DropRejection::CrossDatabase => "cross database",
            }
        }

        fn begin_parent(&mut self) -> Result<(), Self::Error> {
            self.events.push(DropEvent::Begin);
            Ok(())
        }

        fn add_key(&mut self, slot: usize) -> Result<(), Self::Error> {
            self.events.push(DropEvent::Key(slot));
            Ok(())
        }

        fn key_columns(&self, slot: usize) -> Vec<u64> {
            if slot == 2 {
                vec![17, 16]
            } else {
                vec![16, 17, 18]
            }
        }

        fn add_column(&mut self, column: u64) -> Result<(), Self::Error> {
            self.events.push(DropEvent::Column(column));
            Ok(())
        }
    }

    #[test]
    fn drop_parent_preserves_first_violating_key_and_diagnostic_priority() {
        for (child, checks, multiple, expected) in [
            (Err("lookup failed"), true, true, "lookup failed"),
            (Ok(false), true, true, "referenced"),
            (Ok(false), false, true, "multiple tables"),
            (Ok(false), false, false, "cross database"),
        ] {
            let mut writer = DropWriter {
                child,
                events: Vec::new(),
            };
            assert_eq!(
                prepare_parent_for_drop(&mut writer, 4, true, checks, multiple),
                Err(expected)
            );
            assert_eq!(writer.events, [DropEvent::Child(2)]);
        }
    }

    #[test]
    fn drop_parent_retains_only_surviving_key_columns_in_first_reference_order() {
        use DropEvent::*;
        let mut writer = DropWriter {
            child: Ok(true),
            events: Vec::new(),
        };
        assert_eq!(
            prepare_parent_for_drop(&mut writer, 2, true, false, false),
            Ok(false)
        );
        assert!(writer.events.is_empty());
        assert_eq!(
            prepare_parent_for_drop(&mut writer, 4, true, false, false),
            Ok(true)
        );
        assert_eq!(
            writer.events,
            [Child(2), Begin, Key(2), Column(17), Column(16), Key(3), Column(18)]
        );
    }

    const REMOVED: [(u64, u64); 4] = [(200, 12), (100, 10), (200, 13), (300, 40)];

    #[test]
    fn create_table_reuses_columns_added_by_previous_foreign_keys() {
        let original = [NamedColumn { name: b"a", id: 1 }];
        let staged = [NamedColumn { name: b"b", id: 3 }];
        let plan = bind_columns(
            BindMode::CreateTable,
            true,
            &staged,
            Some(&original),
            [b"a", b"b", b"c", b"c"]
                .into_iter()
                .map(|name| name.as_slice()),
        )
        .unwrap();
        assert_eq!(plan.operation, BindingOperation::AddColumns);
        assert_eq!(
            plan.columns,
            [
                ColumnBinding {
                    id: 1,
                    insert: false
                },
                ColumnBinding {
                    id: 3,
                    insert: false
                },
                ColumnBinding {
                    id: 4,
                    insert: true
                },
                ColumnBinding {
                    id: 4,
                    insert: false
                },
            ]
        );
    }

    #[test]
    fn alter_binding_uses_catalog_names_when_the_parent_exists() {
        let original = [
            NamedColumn { name: b"a", id: 1 },
            NamedColumn { name: b"b", id: 2 },
        ];
        let plan = bind_columns(
            BindMode::AlterTable,
            true,
            &[],
            Some(&original),
            [b"a", b"c", b"c"].into_iter().map(|name| name.as_slice()),
        )
        .unwrap();
        assert_eq!(plan.operation, BindingOperation::AddColumns);
        assert_eq!(
            plan.columns,
            [
                ColumnBinding {
                    id: 1,
                    insert: false
                },
                ColumnBinding {
                    id: 3,
                    insert: true
                },
                ColumnBinding {
                    id: 4,
                    insert: true
                },
            ]
        );
        let reuse = bind_columns(
            BindMode::AlterTable,
            true,
            &[],
            Some(&original),
            [b"b".as_slice()].into_iter(),
        )
        .unwrap();
        assert_eq!(reuse.operation, BindingOperation::Version);
        assert_eq!(
            reuse.columns,
            [ColumnBinding {
                id: 2,
                insert: false
            }]
        );
    }

    #[test]
    fn duplicate_new_column_matches_the_ddl_path() {
        let names = [b"a".as_slice(), b"a".as_slice()];
        assert_eq!(
            bind_columns(BindMode::AlterTable, false, &[], None, names.into_iter()),
            Err(BindError::DuplicateColumn(1))
        );
        let plan =
            bind_columns(BindMode::CreateTable, false, &[], None, names.into_iter()).unwrap();
        assert_eq!(plan.operation, BindingOperation::CreateParent);
        assert_eq!(
            plan.columns,
            [
                ColumnBinding {
                    id: 1,
                    insert: true
                },
                ColumnBinding {
                    id: 1,
                    insert: false
                },
            ]
        );
        assert_eq!(
            bind_columns(BindMode::CreateTable, true, &[], None, names.into_iter()),
            Err(BindError::MissingCatalogColumns)
        );
    }

    #[derive(Default)]
    struct Writer {
        loaded: Vec<u64>,
        retained: Vec<Vec<usize>>,
        updates: Vec<(usize, Update)>,
        fail_loading: Option<u64>,
    }

    impl Catalog for Writer {
        type Error = u64;

        fn removed_key(&self, slot: usize) -> Result<RemovedKey, u64> {
            let (parent, id) = REMOVED[slot];
            Ok(RemovedKey { parent, id })
        }

        fn load_parent(&mut self, parent: u64) -> Result<(), u64> {
            if self.fail_loading == Some(parent) {
                return Err(parent);
            }
            self.loaded.push(parent);
            Ok(())
        }

        fn original_keys(&self, slot: usize) -> Vec<u64> {
            match self.loaded[slot] {
                200 => vec![11, 12, 13],
                100 => vec![10, 20],
                300 => vec![40],
                parent => panic!("unexpected parent {parent}"),
            }
        }

        fn retain_keys(&mut self, slot: usize, keys: &[usize]) -> Result<(), u64> {
            assert_eq!(slot, self.retained.len());
            self.retained.push(keys.to_vec());
            Ok(())
        }

        fn original_columns(&self, slot: usize) -> Vec<u64> {
            match self.loaded[slot] {
                200 => vec![21, 22],
                100 => vec![11],
                300 => vec![31],
                parent => panic!("unexpected parent {parent}"),
            }
        }

        fn key_columns(&self, slot: usize, key: usize) -> Vec<u64> {
            match (self.loaded[slot], key) {
                (200, 0) => vec![22],
                (100, 1) => vec![11],
                pair => panic!("unexpected retained key {pair:?}"),
            }
        }

        fn stage_update(&mut self, slot: usize, update: Update) -> Result<(), u64> {
            self.updates.push((slot, update));
            Ok(())
        }
    }

    #[test]
    fn groups_in_statement_order_and_stages_only_the_relevant_columns() {
        let mut writer = Writer::default();
        assert_eq!(remove_keys(&mut writer, REMOVED.len()), Ok(()));
        assert_eq!(writer.loaded, [200, 100, 300]);
        assert_eq!(writer.retained, [vec![0], vec![1], vec![]]);
        assert_eq!(
            writer.updates,
            [
                (0, Update::DropColumns(vec![0])),
                (1, Update::Version(vec![0])),
                (2, Update::DropParent),
            ]
        );
    }

    #[test]
    fn stops_before_updates_when_a_parent_cannot_be_loaded() {
        let mut writer = Writer {
            fail_loading: Some(100),
            ..Writer::default()
        };
        assert_eq!(
            remove_keys(&mut writer, REMOVED.len()),
            Err(RemovalError::Catalog(100))
        );
        assert_eq!(writer.loaded, [200]);
        assert!(writer.retained.is_empty());
        assert!(writer.updates.is_empty());
    }

    #[test]
    fn projects_distinct_columns_in_first_reference_order() {
        assert_eq!(
            project_columns(vec![10, 20, 30], [30, 10, 30, 20, 10].into_iter()),
            Ok(Update::Version(vec![2, 0, 1]))
        );
        assert_eq!(
            project_columns(vec![10, 20, 30, 40], [30, 10, 30].into_iter()),
            Ok(Update::DropColumns(vec![1, 3]))
        );
    }

    #[test]
    fn detects_references_absent_from_the_original_parent() {
        assert_eq!(project_columns(vec![10, 20], [20, 30].into_iter()), Err(30));
        assert_eq!(
            project_columns(vec![], [].into_iter()),
            Ok(Update::Version(vec![]))
        );
    }
}
