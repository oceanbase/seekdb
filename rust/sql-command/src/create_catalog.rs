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
