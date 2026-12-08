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

use catalog_metadata::change::{BaseRelation, ChangeSet, ObjectChange, Precondition};
use catalog_metadata::name_matches;
use transactions::{SavepointStatement, WriteTransaction};

use crate::catalog::{committed_schema_version, finish_catalog_change, reserve_tablet_id, visit_databases};
use crate::table_create::{self, StagedRelation};
use crate::tables::{visit_definitions, visit_indexes};
use crate::{Error, ReadStatement, Result, Statement};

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
            (held, _) = AVAILABLE.wait_timeout(held, left.min(Duration::from_millis(5))).unwrap();
        }
    }

    /// Ensure the physical callback uses the very same transaction as the staged
    /// definitions. The returned version has committed even if a cache consumer fails later.
    pub fn publish(
        &mut self,
        deadline: i64,
        changes: &ChangeSet<'_>,
        mut allocate_revision: impl FnMut() -> Result<i64>,
        mut create_storage: impl FnMut(&mut SavepointStatement<'_>, &StagedRelation<'_, '_>) -> Result<()>,
        before_commit: impl FnOnce() -> Result<()>,
    ) -> Result<i64> {
        validate_batch(changes)?;
        let mut tablet_ids = vec![None; changes.objects.len()];
        if changes.objects.iter().any(|item| matches!(item, ObjectChange::CreateRelation(_))) {
            // A queued tablet cleanup may outlive failure. Never recycle its reservation.
            let mut reservations = WriteTransaction::begin(deadline)?;
            for (change, tablet) in changes.objects.iter().zip(&mut tablet_ids) {
                if matches!(change, ObjectChange::CreateRelation(_)) {
                    *tablet = Some(reserve_tablet_id(
                        &mut Statement::from_handle(reservations.statement()?),
                    )?);
                }
            }
            reservations.commit()?;
        }
        let mut ids = Vec::with_capacity(changes.objects.len());
        for tablet in tablet_ids {
            ids.push((crate::object_ids::allocate(1, deadline)?, tablet));
        }

        let mut transaction = WriteTransaction::begin(deadline)?;
        let mut statement = transaction.savepoint_statement()?;
        let result = (|| {
            let mut version = {
                let catalog = Statement::from_handle(statement.handle());
                let reader = catalog.reader();
                let version = committed_schema_version(&reader)?;
                validate(&reader, version, changes)?;
                version
            };
            let mut relations = Vec::with_capacity(ids.len());
            for (change, &(table_id, tablet_id)) in changes.objects.iter().zip(&ids) {
                let revision = next_revision(&mut allocate_revision, &mut version)?;
                let definition = match change {
                    ObjectChange::CreateDatabase(database) => {
                        crate::database_create::stage(
                            &mut Statement::from_handle(statement.handle()), database, table_id, revision,
                        )?;
                        continue;
                    }
                    ObjectChange::CreateRelation(relation) => relation,
                };
                let tablet_id = tablet_id.ok_or(Error::Unexpected)?;
                let (index_base_id, new_base_tablet_id) = match definition.base {
                    None => (None, None),
                    Some(BaseRelation::Existing(id)) => (Some(id), None),
                    Some(BaseRelation::Created(slot)) => (Some(ids[slot].0), Some(ids[slot].1.ok_or(Error::Unexpected)?)),
                };
                let relation = StagedRelation {
                    table_id, tablet_id, revision, definition, index_base_id, new_base_tablet_id,
                };
                table_create::stage(&mut Statement::from_handle(statement.handle()), &relation)?;
                relations.push(relation);
            }
            for relation in &relations {
                create_storage(&mut statement, relation)?;
            }
            let end = next_revision(&mut allocate_revision, &mut version)?;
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

impl Drop for CatalogWriter {
    fn drop(&mut self) {
        *WRITER.lock().unwrap() = false;
        AVAILABLE.notify_one();
    }
}

fn next_revision(allocate: &mut impl FnMut() -> Result<i64>, previous: &mut i64) -> Result<i64> {
    let next = allocate()?;
    if next <= *previous {
        return Err(STALE);
    }
    *previous = next;
    Ok(next)
}

fn validate(statement: &ReadStatement<'_>, version: i64, changes: &ChangeSet<'_>) -> Result<()> {
    for condition in changes.preconditions {
        let mut matches = false;
        match *condition {
            Precondition::DatabaseVersion { id, version: expected } => {
                visit_databases(statement, version, Some(&[id]), |database| {
                    matches = !database.recycled && database.version == expected;
                    Ok(())
                })?;
            }
            Precondition::TableVersion { id, version: expected } => {
                visit_definitions(statement, version, Some(&[id]), |table| {
                    matches = table.is_user_table() && !table.is_recycled() && table.version == expected;
                    Ok(())
                })?;
            }
        }
        if !matches {
            return Err(STALE);
        }
    }

    for change in changes.objects {
        let definition = match change {
            ObjectChange::CreateDatabase(database) => {
                visit_databases(statement, version, None, |current| {
                    if !current.recycled && name_matches(changes.case_sensitive, current.name, database.name) {
                        return Err(DATABASE_EXISTS);
                    }
                    Ok(())
                })?;
                continue;
            }
            ObjectChange::CreateRelation(relation) => relation,
        };
        if let Some(BaseRelation::Existing(base)) = definition.base {
            visit_indexes(statement, base, version, |table| {
                let name = table.index_name().ok_or(Error::InvalidData)?;
                if name_matches(false, name, definition.name) {
                    return Err(INDEX_EXISTS);
                }
                Ok(())
            })?;
        } else if definition.base.is_none() {
            visit_definitions(statement, version, None, |table| {
                if table.database == definition.database_id && !table.is_user_hidden() && !table.is_recycled()
                    && !table.is_index() && name_matches(changes.case_sensitive, table.name, definition.name) {
                    return Err(TABLE_EXISTS);
                }
                Ok(())
            })?;
        }
    }
    Ok(())
}


fn validate_batch(changes: &ChangeSet<'_>) -> Result<()> {
    if changes.objects.is_empty() {
        return Err(Error::InvalidArgument);
    }
    for (index, change) in changes.objects.iter().enumerate() {
        let definition = match change {
            ObjectChange::CreateDatabase(database) => {
                if changes.objects[..index].iter().any(|other| {
                    matches!(other, ObjectChange::CreateDatabase(other)
                        if name_matches(changes.case_sensitive, other.name, database.name))
                }) {
                    return Err(DATABASE_EXISTS);
                }
                continue;
            }
            ObjectChange::CreateRelation(relation) => relation,
        };
        if !changes.preconditions.iter().any(|condition| {
            matches!(condition, Precondition::DatabaseVersion { id, .. } if *id == definition.database_id)
        }) {
            return Err(Error::InvalidArgument);
        }
        match definition.base {
            None => {}
            Some(BaseRelation::Existing(base)) => {
                if !changes.preconditions.iter().any(|condition| {
                    matches!(condition, Precondition::TableVersion { id, .. } if *id == base)
                }) {
                    return Err(Error::InvalidArgument);
                }
            }
            Some(BaseRelation::Created(slot)) => {
                let Some(ObjectChange::CreateRelation(owner)) = changes.objects[..index].get(slot) else {
                    return Err(Error::InvalidArgument);
                };
                if owner.base.is_some() || owner.database_id != definition.database_id {
                    return Err(Error::InvalidArgument);
                }
            }
        }
        for previous in &changes.objects[..index] {
            let ObjectChange::CreateRelation(previous) = previous else { continue };
            if previous.database_id == definition.database_id && previous.base == definition.base
                && name_matches(definition.base.is_none() && changes.case_sensitive, previous.name, definition.name)
            {
                return Err(if definition.base.is_some() { INDEX_EXISTS } else { TABLE_EXISTS });
            }
        }
    }
    Ok(())
}
