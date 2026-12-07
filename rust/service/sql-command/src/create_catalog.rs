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

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Subject {
    Child,
    Parent(usize),
}

pub(crate) struct Table {
    pub id: u64,
    pub version: i64,
    pub internal: bool,
    pub temporary: bool,
}

pub(crate) struct Parent {
    pub same_database: bool,
    pub same_table: bool,
    pub mock: bool,
}

pub(crate) struct DatabaseEntry {
    pub id: u64,
    pub recycle_bin: bool,
}

pub(crate) trait ActiveDatabase {
    type Error;

    fn lookup(&mut self) -> Result<Option<DatabaseEntry>, Self::Error>;
    fn recycled(&mut self, id: u64) -> Result<Option<bool>, Self::Error>;
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum DatabaseError<E> {
    Service(E),
    Missing,
    Recycled,
}

pub(crate) fn active_database<C: ActiveDatabase>(catalog: &mut C) -> Result<u64, DatabaseError<C::Error>> {
    use DatabaseError::*;

    let database = catalog.lookup().map_err(Service)?.ok_or(Missing)?;
    if database.recycle_bin {
        return Err(Recycled);
    }
    match catalog.recycled(database.id).map_err(Service)? {
        Some(true) => Err(Recycled),
        Some(false) => Ok(database.id),
        None => Err(Missing),
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum CopySide {
    Source,
    Destination,
}

#[derive(Debug, Eq, PartialEq)]
pub(crate) struct OccupiedTable {
    pub id: u64,
    pub version: i64,
}

pub(crate) struct CopySource {
    pub recycled: bool,
    pub base_table: bool,
    pub internal: bool,
}

pub(crate) trait CopyCatalog {
    type Error;

    fn database(&mut self, side: CopySide) -> Result<u64, DatabaseError<Self::Error>>;
    fn table(&mut self, side: CopySide, database: u64) -> Result<Option<OccupiedTable>, Self::Error>;
    fn source(&mut self, id: u64) -> Result<Option<CopySource>, Self::Error>;
}

#[derive(Debug, Eq, PartialEq)]
pub(crate) enum CopyError<E> {
    Database(CopySide, DatabaseError<E>),
    Service(E),
    MissingSource,
    InconsistentSource,
    RecycledSource,
    WrongSourceType,
    Occupied(Option<OccupiedTable>),
}

pub(crate) fn admit_copy<C: CopyCatalog>(
    catalog: &mut C,
    if_not_exists: bool,
) -> Result<u64, CopyError<C::Error>> {
    use CopyError::*;
    use CopySide::*;

    let database = catalog.database(Source).map_err(|error| Database(Source, error))?;
    let identity = catalog.table(Source, database).map_err(Service)?.ok_or(MissingSource)?;
    let source = catalog.source(identity.id).map_err(Service)?.ok_or(InconsistentSource)?;
    if source.recycled {
        return Err(RecycledSource);
    }
    if !source.base_table || source.internal {
        return Err(WrongSourceType);
    }
    let destination = catalog.database(Destination).map_err(|error| Database(Destination, error))?;
    if let Some(table) = catalog.table(Destination, destination).map_err(Service)? {
        return Err(Occupied(if_not_exists.then_some(table)));
    }
    Ok(destination)
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum ViewTargetKind {
    UserView,
    SystemView,
    Other,
}

pub(crate) trait ViewNameCatalog {
    type Error;

    fn has_mock_parent(&mut self) -> Result<bool, Self::Error>;
    fn existing_target(&mut self) -> Result<Option<(u64, ViewTargetKind)>, Self::Error>;
    fn may_replace_system_view(&self) -> bool;
}

#[derive(Debug, Eq, PartialEq)]
pub(crate) enum ViewNameError<E> {
    Service(E),
    Occupied,
    Missing,
    WrongObject,
    SystemViewDisabled,
}

pub(crate) fn admit_view_name<C: ViewNameCatalog>(
    catalog: &mut C,
    allow_replacement: bool,
    require_existing: bool,
) -> Result<Option<u64>, ViewNameError<C::Error>> {
    use ViewNameError::*;

    if catalog.has_mock_parent().map_err(Service)? {
        return Err(if require_existing { WrongObject } else { Occupied });
    }
    let Some((id, kind)) = catalog.existing_target().map_err(Service)? else {
        return if require_existing { Err(Missing) } else { Ok(None) };
    };
    if !allow_replacement {
        return Err(Occupied);
    }
    match kind {
        ViewTargetKind::UserView => Ok(Some(id)),
        ViewTargetKind::SystemView if catalog.may_replace_system_view() => Ok(Some(id)),
        ViewTargetKind::SystemView => Err(SystemViewDisabled),
        ViewTargetKind::Other => Err(WrongObject),
    }
}

pub(crate) trait CatalogPrefetch {
    type Error;

    fn database_id(&mut self, subject: Subject) -> Result<Option<u64>, Self::Error>;
    fn database_recycled(&mut self, database: u64) -> Result<Option<bool>, Self::Error>;
    fn table(&mut self, subject: Subject, database: u64) -> Result<Option<Table>, Self::Error>;
    fn mock_parent(&mut self, slot: usize, database: u64) -> Result<Option<u64>, Self::Error>;
    fn parent_request(&self, slot: usize) -> Parent;
    fn set_child_database(&mut self, database: u64);
    fn set_existing_table(&mut self, table: Table);
    fn set_parent(&mut self, slot: usize, database: u64, table: Option<u64>);
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum PrefetchError<E> {
    Service(E),
    MissingDatabase(Subject),
    InconsistentDatabase,
    RecycledDatabase,
    TableExists,
    MissingParent(usize),
    ConcurrentParent,
}

fn resolve_database<C: CatalogPrefetch>(
    catalog: &mut C,
    subject: Subject,
    allow_recycled: bool,
) -> Result<u64, PrefetchError<C::Error>> {
    use PrefetchError::*;
    let database = catalog
        .database_id(subject)
        .map_err(Service)?
        .ok_or(MissingDatabase(subject))?;
    match catalog.database_recycled(database).map_err(Service)? {
        Some(true) if !allow_recycled => Err(RecycledDatabase),
        Some(_) => Ok(database),
        None if subject == Subject::Child => Err(MissingDatabase(subject)),
        None => Err(InconsistentDatabase),
    }
}

pub(crate) fn prefetch<C: CatalogPrefetch>(
    catalog: &mut C,
    temporary: bool,
    inner: bool,
    count: usize,
) -> Result<(), PrefetchError<C::Error>> {
    use PrefetchError::*;
    let child_database = resolve_database(catalog, Subject::Child, inner)?;
    catalog.set_child_database(child_database);
    if let Some(table) = catalog
        .table(Subject::Child, child_database)
        .map_err(Service)?
    {
        if !temporary || table.internal || table.temporary {
            catalog.set_existing_table(table);
            return Err(TableExists);
        }
    }

    for slot in 0..count {
        let parent = catalog.parent_request(slot);
        if parent.same_database && parent.same_table {
            continue;
        }
        let subject = Subject::Parent(slot);
        let database = if parent.same_database {
            child_database
        } else {
            resolve_database(catalog, subject, false)?
        };
        let table = match catalog.table(subject, database).map_err(Service)? {
            Some(_) if parent.mock => return Err(ConcurrentParent),
            Some(table) => Some(table.id),
            None if parent.mock => catalog.mock_parent(slot, database).map_err(Service)?,
            None => return Err(MissingParent(slot)),
        };
        catalog.set_parent(slot, database, table);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    struct ViewCatalog {
        mock: bool,
        target: Option<(u64, ViewTargetKind)>,
        allow_system_ddl: bool,
        targets_read: usize,
    }

    impl ViewNameCatalog for ViewCatalog {
        type Error = ();

        fn has_mock_parent(&mut self) -> Result<bool, ()> {
            Ok(self.mock)
        }

        fn existing_target(&mut self) -> Result<Option<(u64, ViewTargetKind)>, ()> {
            self.targets_read += 1;
            Ok(self.target)
        }

        fn may_replace_system_view(&self) -> bool {
            self.allow_system_ddl
        }
    }

    #[test]
    fn view_name_requires_replacement_and_policy_for_system_views() {
        use ViewNameError::*;

        let mut catalog = ViewCatalog {
            mock: false,
            target: Some((42, ViewTargetKind::SystemView)),
            allow_system_ddl: false,
            targets_read: 0,
        };
        assert_eq!(admit_view_name(&mut catalog, false, false), Err(Occupied));
        assert_eq!(admit_view_name(&mut catalog, true, false), Err(SystemViewDisabled));
        catalog.allow_system_ddl = true;
        assert_eq!(admit_view_name(&mut catalog, true, true), Ok(Some(42)));

        catalog.mock = true;
        assert_eq!(admit_view_name(&mut catalog, true, false), Err(Occupied));
        assert_eq!(admit_view_name(&mut catalog, true, true), Err(WrongObject));
        assert_eq!(catalog.targets_read, 3);
    }

    struct Like {
        source: Option<CopySource>,
        calls: Vec<CopySide>,
    }

    impl CopyCatalog for Like {
        type Error = ();

        fn database(&mut self, side: CopySide) -> Result<u64, DatabaseError<()>> {
            self.calls.push(side);
            Ok(11)
        }

        fn table(&mut self, _: CopySide, _: u64) -> Result<Option<OccupiedTable>, ()> {
            Ok(Some(OccupiedTable { id: 12, version: 23 }))
        }

        fn source(&mut self, _: u64) -> Result<Option<CopySource>, ()> {
            Ok(self.source.take())
        }
    }

    #[test]
    fn like_admits_source_before_considering_destination_occupancy() {
        let mut catalog = Like { source: None, calls: vec![] };
        assert_eq!(admit_copy(&mut catalog, true), Err(CopyError::InconsistentSource));
        assert_eq!(catalog.calls, [CopySide::Source]);

        for (if_not_exists, expected) in [
            (false, None),
            (true, Some(OccupiedTable { id: 12, version: 23 })),
        ] {
            let mut catalog = Like {
                source: Some(CopySource { recycled: false, base_table: true, internal: false }),
                calls: vec![],
            };
            assert_eq!(admit_copy(&mut catalog, if_not_exists), Err(CopyError::Occupied(expected)));
            assert_eq!(catalog.calls, [CopySide::Source, CopySide::Destination]);
        }
    }

    struct Database {
        reserved: bool,
        state: Option<bool>,
        reads: usize,
    }

    impl ActiveDatabase for Database {
        type Error = ();

        fn lookup(&mut self) -> Result<Option<DatabaseEntry>, ()> {
            Ok(Some(DatabaseEntry { id: 9, recycle_bin: self.reserved }))
        }

        fn recycled(&mut self, id: u64) -> Result<Option<bool>, ()> {
            assert_eq!(id, 9);
            self.reads += 1;
            Ok(self.state)
        }
    }

    #[test]
    fn reserved_recycle_bin_is_rejected_before_reading_database_state() {
        let mut catalog = Database { reserved: true, state: None, reads: 0 };
        assert_eq!(active_database(&mut catalog), Err(DatabaseError::Recycled));
        assert_eq!(catalog.reads, 0);
        catalog.reserved = false;
        assert_eq!(active_database(&mut catalog), Err(DatabaseError::Missing));
        assert_eq!(catalog.reads, 1);
    }

    #[derive(Debug, PartialEq, Eq)]
    enum Call {
        Database(Subject),
        DatabaseState(u64),
        Table(Subject, u64),
        Mock(usize, u64),
        SetDatabase(u64),
        Existing(u64, i64),
        SetParent(usize, u64, Option<u64>),
    }

    #[derive(Default)]
    struct Catalog {
        calls: Vec<Call>,
        child_occupied: bool,
        mock_has_real_table: bool,
    }

    impl CatalogPrefetch for Catalog {
        type Error = ();

        fn database_id(&mut self, subject: Subject) -> Result<Option<u64>, ()> {
            self.calls.push(Call::Database(subject));
            Ok(Some(if subject == Subject::Child { 5 } else { 9 }))
        }

        fn database_recycled(&mut self, database: u64) -> Result<Option<bool>, ()> {
            self.calls.push(Call::DatabaseState(database));
            Ok(Some(false))
        }

        fn table(&mut self, subject: Subject, database: u64) -> Result<Option<Table>, ()> {
            self.calls.push(Call::Table(subject, database));
            let present = match subject {
                Subject::Child => self.child_occupied,
                Subject::Parent(1) => self.mock_has_real_table,
                Subject::Parent(_) => true,
            };
            Ok(present.then_some(Table {
                id: 21,
                version: 17,
                internal: false,
                temporary: false,
            }))
        }

        fn mock_parent(&mut self, slot: usize, database: u64) -> Result<Option<u64>, ()> {
            self.calls.push(Call::Mock(slot, database));
            Ok(Some(42))
        }

        fn parent_request(&self, slot: usize) -> Parent {
            Parent {
                same_database: slot != 2,
                same_table: slot == 0,
                mock: slot == 1,
            }
        }

        fn set_child_database(&mut self, database: u64) {
            self.calls.push(Call::SetDatabase(database));
        }

        fn set_existing_table(&mut self, table: Table) {
            self.calls.push(Call::Existing(table.id, table.version));
        }

        fn set_parent(&mut self, slot: usize, database: u64, table: Option<u64>) {
            self.calls.push(Call::SetParent(slot, database, table));
        }
    }

    #[test]
    fn occupied_table_publishes_identity_without_reading_any_parent() {
        let mut catalog = Catalog {
            child_occupied: true,
            ..Catalog::default()
        };
        assert_eq!(
            prefetch(&mut catalog, false, false, 3),
            Err(PrefetchError::TableExists)
        );
        assert_eq!(
            catalog.calls,
            [
                Call::Database(Subject::Child),
                Call::DatabaseState(5),
                Call::SetDatabase(5),
                Call::Table(Subject::Child, 5),
                Call::Existing(21, 17),
            ]
        );
    }

    #[test]
    fn prefetch_uses_mock_after_real_lookup_and_skips_self_reference() {
        let mut catalog = Catalog {
            child_occupied: true,
            ..Catalog::default()
        };
        assert_eq!(prefetch(&mut catalog, true, false, 3), Ok(()));
        assert_eq!(
            catalog.calls,
            [
                Call::Database(Subject::Child),
                Call::DatabaseState(5),
                Call::SetDatabase(5),
                Call::Table(Subject::Child, 5),
                Call::Table(Subject::Parent(1), 5),
                Call::Mock(1, 5),
                Call::SetParent(1, 5, Some(42)),
                Call::Database(Subject::Parent(2)),
                Call::DatabaseState(9),
                Call::Table(Subject::Parent(2), 9),
                Call::SetParent(2, 9, Some(21)),
            ]
        );
    }

    #[test]
    fn different_real_parent_at_mock_name_stops_before_setting_parent() {
        let mut catalog = Catalog {
            mock_has_real_table: true,
            ..Catalog::default()
        };
        assert_eq!(
            prefetch(&mut catalog, false, false, 3),
            Err(PrefetchError::ConcurrentParent)
        );
        assert_eq!(
            catalog.calls.last(),
            Some(&Call::Table(Subject::Parent(1), 5))
        );
    }
}
