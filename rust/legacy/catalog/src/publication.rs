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

//! Publish one complete catalog change under the native writer lease.

use std::sync::{Condvar, Mutex};
use std::time::{Duration, Instant};

use catalog_metadata::change::{DatabaseDefinition, ObjectId, RelationDefinition, RelationRemoval};
use catalog_metadata::name_matches;
use transactions::{SavepointStatement, WriteTransaction};

use table_access::catalog::{
    committed_schema_version, finish_catalog_change, reserve_tablet_id, visit_databases,
};
use crate::write::{database, relation};
use crate::StagedRelation;
use table_access::tables::{visit_definitions, visit_indexes};
use table_access::{Error, Result, Statement};

const STALE: Error = Error::Engine(-5627);
pub const DATABASE_EXISTS: Error = Error::Engine(-5158);
const TABLE_EXISTS: Error = Error::Engine(-5020);
const INDEX_EXISTS: Error = Error::Engine(-5025);

static WRITER: Mutex<bool> = Mutex::new(false);
static AVAILABLE: Condvar = Condvar::new();

pub struct CatalogWriter {
    _private: (),
}

impl CatalogWriter {
    pub fn acquire(deadline: Instant, check_cancelled: impl Fn() -> Result<()>) -> Result<Self> {
        let mut held = WRITER.lock().unwrap();
        loop {
            check_cancelled()?;
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Err(Error::Engine(-4012));
            }
            if !*held {
                *held = true;
                return Ok(Self { _private: () });
            }
            (held, _) = AVAILABLE
                .wait_timeout(held, left.min(Duration::from_millis(5)))
                .unwrap();
        }
    }

    pub fn publish(
        &mut self,
        deadline: i64,
        mut allocate_revision: impl FnMut() -> Result<i64>,
        edit: impl FnOnce(&mut CatalogEdit<'_, '_>) -> Result<()>,
        before_commit: impl FnOnce() -> Result<()>,
    ) -> Result<i64> {
        let mut transaction = WriteTransaction::begin(deadline)?;
        let mut statement = transaction.savepoint_statement()?;
        let result = (|| {
            let base_version =
                committed_schema_version(&Statement::from_handle(statement.handle()).reader())?;
            let mut catalog = CatalogEdit {
                statement: &mut statement,
                allocate_revision: &mut allocate_revision,
                base_version,
                version: base_version,
            };
            edit(&mut catalog)?;
            let end = catalog.next_revision()?;
            finish_catalog_change(&mut Statement::from_handle(statement.handle()), end)?;
            Ok::<_, Error>(end)
        })();
        let finished = statement.finish(result.is_ok());
        let version = result?;
        finished?;
        if let Err(error) = before_commit() {
            transaction.rollback()?;
            return Err(error);
        }
        transaction.commit()?;
        Ok(version)
    }
}

/// Storage still requires a durable reservation before creating any tablets.
pub fn reserve_tablets(count: usize, deadline: i64) -> Result<Vec<u64>> {
    let mut transaction = WriteTransaction::begin(deadline)?;
    let mut tablets = Vec::with_capacity(count);
    for _ in 0..count {
        tablets.push(reserve_tablet_id(&mut Statement::from_handle(
            transaction.statement()?,
        ))?);
    }
    transaction.commit()?;
    Ok(tablets)
}

pub struct CatalogEdit<'a, 'tx> {
    statement: &'a mut SavepointStatement<'tx>,
    allocate_revision: &'a mut dyn FnMut() -> Result<i64>,
    base_version: i64,
    version: i64,
}

impl<'tx> CatalogEdit<'_, 'tx> {
    pub fn statement(&mut self) -> &mut SavepointStatement<'tx> {
        self.statement
    }

    pub fn require_database(&mut self, id: u64, expected: i64) -> Result<()> {
        let mut found = false;
        let statement = Statement::from_handle(self.statement.handle());
        visit_databases(
            &statement.reader(),
            self.base_version,
            Some(&[id]),
            |database| {
                found = !database.recycled && database.version == expected;
                Ok(())
            },
        )?;
        if found {
            Ok(())
        } else {
            Err(STALE)
        }
    }

    pub fn require_table(&mut self, id: ObjectId, expected: i64) -> Result<()> {
        let mut found = false;
        let statement = Statement::from_handle(self.statement.handle());
        visit_definitions(
            &statement.reader(),
            self.base_version,
            Some(&[id.0]),
            |table| {
                found = table.is_user_table() && !table.is_recycled() && table.version == expected;
                Ok(())
            },
        )?;
        if found {
            Ok(())
        } else {
            Err(STALE)
        }
    }

    pub fn create_database(
        &mut self,
        id: ObjectId,
        definition: &DatabaseDefinition<'_>,
        case_sensitive: bool,
    ) -> Result<()> {
        let statement = Statement::from_handle(self.statement.handle());
        visit_databases(&statement.reader(), self.base_version, None, |current| {
            if !current.recycled && name_matches(case_sensitive, current.name, definition.name) {
                return Err(DATABASE_EXISTS);
            }
            Ok(())
        })?;
        let revision = self.next_revision()?;
        database::create(
            &mut Statement::from_handle(self.statement.handle()),
            definition,
            id.0,
            revision,
        )
    }

    pub fn create_relation<'def>(
        &mut self,
        id: ObjectId,
        tablet: u64,
        definition: &'def RelationDefinition,
        case_sensitive: bool,
    ) -> Result<StagedRelation<'def>> {
        let statement = Statement::from_handle(self.statement.handle());
        let reader = statement.reader();
        if let Some(base) = definition.base {
            visit_indexes(&reader, base.0, self.base_version, |table| {
                let name = table.index_name().ok_or(Error::InvalidData)?;
                if name_matches(false, name, &definition.name) {
                    return Err(INDEX_EXISTS);
                }
                Ok(())
            })?;
        } else {
            visit_definitions(&reader, self.base_version, None, |table| {
                if table.database == definition.database_id
                    && !table.is_user_hidden()
                    && !table.is_recycled()
                    && !table.is_index()
                    && name_matches(case_sensitive, table.name, &definition.name)
                {
                    return Err(TABLE_EXISTS);
                }
                Ok(())
            })?;
        }
        let revision = self.next_revision()?;
        let relation = StagedRelation {
            table_id: id.0,
            tablet_id: tablet,
            revision,
            definition,
        };
        relation::create(
            &mut Statement::from_handle(self.statement.handle()),
            &relation,
        )?;
        Ok(relation)
    }

    /// Stage deletion of one ordinary table and its local indexes.
    /// The caller must remove the resulting tablets in this same transaction.
    pub fn drop_table(&mut self, id: ObjectId, expected: i64, sql: &[u8]) -> Result<Vec<u64>> {
        use table_access::relations::Relation;
        use table_access::tables::{auxiliary_tables, AuxiliaryTableKind};

        self.require_table(id, expected)?;
        let statement = Statement::from_handle(self.statement.handle());
        let reader = statement.reader();
        for relation in [Relation::ForeignKey, Relation::Constraint, Relation::Trigger] {
            relation.visit_live(&reader, id.0, self.base_version, |_| Err(Error::Unsupported))?;
        }

        let auxiliaries = auxiliary_tables(&reader, id.0, self.base_version)?;
        if auxiliaries.iter().any(|table| !matches!(table.kind, AuxiliaryTableKind::Index) || table.index_type != 1) {
            return Err(Error::Unsupported);
        }
        let mut ids: Vec<_> = auxiliaries.into_iter().map(|table| table.id).collect();
        ids.push(id.0);
        let mut objects = Vec::with_capacity(ids.len());
        visit_definitions(&reader, self.base_version, Some(&ids), |table| {
            let supported = if table.id == id.0 {
                table.is_index_organized()
            } else {
                table.is_available_index() && table.data_table == id.0
            };
            if !supported || table.is_partitioned() || table.is_user_hidden() || table.tablet == 0 {
                return Err(Error::Unsupported);
            }
            objects.push(RelationRemoval {
                id: ObjectId(table.id),
                database: table.database,
                base: (table.id != id.0).then_some(id),
                name: table.name.to_vec(),
                tablet: table.tablet,
            });
            Ok(())
        })?;
        if objects.len() != ids.len() {
            return Err(STALE);
        }
        objects.sort_by_key(|object| object.id == id);

        let mut tablets = Vec::with_capacity(objects.len());
        for object in objects {
            self.remove_relation(&object, sql)?;
            tablets.push(object.tablet);
        }
        Ok(tablets)
    }

    /// Stage one available local index and return its tablet for removal.
    pub fn drop_index(&mut self, base: ObjectId, id: ObjectId, expected: i64, sql: &[u8]) -> Result<u64> {
        let statement = Statement::from_handle(self.statement.handle());
        let mut target = None;
        visit_definitions(&statement.reader(), self.base_version, Some(&[id.0]), |index| {
            if index.version != expected || index.data_table != base.0 {
                return Err(STALE);
            }
            if !index.is_ordinary_local_index() || !index.is_available_index()
                || index.is_partitioned() || index.is_user_hidden() || index.tablet == 0
            {
                return Err(Error::Unsupported);
            }
            target = Some(RelationRemoval {
                id,
                database: index.database,
                base: Some(base),
                name: index.name.to_vec(),
                tablet: index.tablet,
            });
            Ok(())
        })?;
        let target = target.ok_or(STALE)?;
        self.remove_relation(&target, sql)?;
        Ok(target.tablet)
    }

    /// Stage the catalog deletion of one relation resolved by the caller at
    /// this publication's base version. The caller owns dependency checks and
    /// must register tablet removal in the same transaction.
    pub fn remove_relation(&mut self, target: &RelationRemoval, sql: &[u8]) -> Result<()> {
        let revision = self.next_revision()?;
        relation::remove(&mut Statement::from_handle(self.statement.handle()), target, revision, sql)
    }

    /// Stage the removal of a database already resolved by the caller.
    /// The caller owns its membership and dependency decisions.
    pub fn remove_database(&mut self, id: ObjectId, sql: &[u8]) -> Result<()> {
        let revision = self.next_revision()?;
        database::remove(&mut Statement::from_handle(self.statement.handle()), id.0, revision, sql)
    }

    fn next_revision(&mut self) -> Result<i64> {
        let next = (self.allocate_revision)()?;
        if next <= self.version {
            return Err(STALE);
        }
        self.version = next;
        Ok(next)
    }
}

impl Drop for CatalogWriter {
    fn drop(&mut self) {
        *WRITER.lock().unwrap() = false;
        AVAILABLE.notify_one();
    }
}
