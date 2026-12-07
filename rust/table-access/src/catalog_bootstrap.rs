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

pub(crate) mod defaults;
pub(crate) mod identity;
pub(crate) mod system_variables;

use std::collections::HashMap;
use std::pin::Pin;
use std::time::{Duration, Instant};

use crate::bridge::ffi::{
    check_bootstrap_catalog_batch, prepare_next_transaction_id, BootstrapRowGroup,
    BootstrapVariableRow, BuiltinDefinition, BuiltinObjectKind, CatalogBootstrap,
    RuntimeCatalogStorage, RuntimeVariableInputs,
};
use crate::catalog::{publish_bootstrap_versions, DdlOperation, JournalLayout};
use crate::{checked, CatalogTable, Error, Result, Statement};

pub(crate) fn provisional_system_variables(
    inputs: &RuntimeVariableInputs,
    rows: &mut Vec<crate::bridge::ffi::BootstrapVariableRow>,
) -> i32 {
    match system_variables::provisional_rows(inputs) {
        Ok(prepared) => {
            *rows = prepared;
            0
        }
        Err(error) => error.code(),
    }
}

pub(crate) fn bootstrap_system_catalog(
    storage: Pin<&mut CatalogBootstrap>,
    initial_version: i64,
    timeout_us: i64,
    variables: &RuntimeVariableInputs,
) -> i32 {
    initialize(storage, initial_version, timeout_us, variables).map_or_else(Error::code, |()| 0)
}

fn initialize(
    mut storage: Pin<&mut CatalogBootstrap>,
    initial_version: i64,
    timeout_us: i64,
    variables: &RuntimeVariableInputs,
) -> Result<()> {
    const ALREADY_INITIALIZED: i32 = -4005;
    let mut version = 0;
    checked(storage.as_mut().read_catalog_version(&mut version))?;
    if version != initial_version {
        return Err(Error::Engine(ALREADY_INITIALIZED));
    }

    let variables = system_variables::initial_rows(variables)?;
    wait_for_transaction_id(timeout_us)?;
    checked(storage.as_mut().create_core_tablets())?;
    checked(storage.as_mut().enter_catalog_bootstrap())?;
    crate::catalog::seed_bootstrap_global_catalog(initial_version)?;
    checked(storage.as_mut().prepare_system_definitions())?;
    checked(storage.as_mut().publish_system_definitions())?;

    // Tablet creation can overlap the physical writes to the core catalog.
    checked(storage.as_mut().start_system_tablets())?;
    load_system_definitions(storage.as_mut())?;
    checked(storage.as_mut().join_system_tablets())?;

    checked(storage.as_mut().seed_runtime_catalog(&variables))?;
    checked(storage.refresh_system_catalog())
}

fn load_system_definitions(mut storage: Pin<&mut CatalogBootstrap>) -> Result<()> {
    let mut definitions = Vec::new();
    let mut groups = Vec::new();
    checked(
        storage
            .as_mut()
            .system_catalog_rows(&mut definitions, &mut groups),
    )?;
    load_builtin_rows(storage.as_ref().get_ref(), &definitions, &groups)
}

fn load_builtin_rows(
    storage: &CatalogBootstrap,
    definitions: &[BuiltinDefinition],
    groups: &[BootstrapRowGroup],
) -> Result<()> {
    use CatalogTable::{
        ColumnDefinitions, ColumnHistory, CoreCells, DdlOperations, DdlOperationsByType,
        TableDefinitions, TableHistory,
    };
    const ROWS_PER_BATCH: usize = 1000;
    const ROWS_PER_STATEMENT: usize = 100;

    let objects: HashMap<_, _> = definitions
        .iter()
        .map(|object| (object.id, object))
        .collect();
    let groups_by_table: HashMap<_, _> = groups.iter().map(|group| (group.table, group)).collect();
    if objects.len() != definitions.len() || groups_by_table.len() != groups.len() {
        return Err(Error::Unexpected);
    }
    let journal = JournalLayout {
        data_version: objects
            .get(&(DdlOperations as u64))
            .ok_or(Error::Unexpected)?
            .version,
        index_version: objects
            .get(&(DdlOperationsByType as u64))
            .ok_or(Error::Unexpected)?
            .version,
    };
    let operations = definitions
        .iter()
        .map(builtin_ddl_operation)
        .collect::<Result<Vec<_>>>()?;
    let mut selection = Vec::new();
    for table in [
        CoreCells,
        DdlOperations,
        TableDefinitions,
        TableHistory,
        ColumnDefinitions,
        ColumnHistory,
    ] {
        if table == DdlOperations {
            for batch in operations.chunks(ROWS_PER_BATCH) {
                checked(check_bootstrap_catalog_batch())?;
                journal.append_batch(batch.iter().copied(), ROWS_PER_STATEMENT)?;
            }
            continue;
        }
        let group = groups_by_table
            .get(&(table as u64))
            .ok_or(Error::Unexpected)?;
        selection.clear();
        for (position, source) in group.sources.iter().enumerate() {
            if *source == CoreCells as u64 || objects.contains_key(source) {
                selection.push(i64::try_from(position).map_err(|_| Error::Unexpected)?);
            }
        }
        for batch in selection.chunks(ROWS_PER_BATCH) {
            checked(check_bootstrap_catalog_batch())?;
            checked(storage.write_system_catalog_rows(
                table as u64,
                batch,
                ROWS_PER_STATEMENT as i64,
            ))?;
        }
    }

    let core = definitions
        .iter()
        .filter(|object| object.core)
        .map(|object| object.version)
        .max();
    let system = definitions
        .iter()
        .filter(|object| object.system)
        .map(|object| object.version)
        .max();
    publish_bootstrap_versions(core.unwrap_or_default(), system.unwrap_or_default())
}

fn builtin_ddl_operation(object: &BuiltinDefinition) -> Result<DdlOperation<'static>> {
    // Operation codes are persisted by the system catalog.
    let kind = match object.kind {
        BuiltinObjectKind::Table => 4,
        BuiltinObjectKind::View => 21,
        BuiltinObjectKind::LocalIndex => 20,
        BuiltinObjectKind::GlobalIndex => 40,
        _ => return Err(Error::Unexpected),
    };
    Ok(DdlOperation {
        version: object.version,
        kind,
        // The catalog stores the unsigned ID in an SQL BIGINT, including the
        // all-ones ID used for objects that have no database.
        database: object.database as i64,
        table: object.id as i64,
        ..Default::default()
    })
}

/// Seed the runtime catalog using one borrowed statement. The storage owner
/// commits the transaction only if all catalog writes and the commit marker succeed.
pub(crate) fn seed_runtime_in(
    statement: &mut Statement<'_>,
    storage: &RuntimeCatalogStorage,
    collation: i64,
    variables: &[BootstrapVariableRow],
) -> Result<i64> {
    let initial_revision = next_runtime_revision(storage)?;
    system_variables::seed_in(statement, initial_revision, variables)?;

    let mut revisions = [0; identity::DATABASE_REVISION_COUNT];
    for revision in &mut revisions {
        *revision = next_runtime_revision(storage)?;
    }
    identity::seed_databases(statement, collation, &revisions)?;
    defaults::seed_optimizer_preferences(statement)?;

    let administrator_revision = next_runtime_revision(storage)?;
    identity::seed_administrator(statement, administrator_revision)?;
    checked(storage.seed_freeze())?;
    defaults::seed_spatial_reference(statement)?;
    crate::catalog::seed_initial_id_counters(statement)?;
    checked(storage.seed_merge())?;

    let final_revision = next_runtime_revision(storage)?;
    crate::catalog::finish_catalog_change(statement, final_revision)?;
    Ok(initial_revision)
}

fn next_runtime_revision(storage: &RuntimeCatalogStorage) -> Result<i64> {
    let mut revision = 0;
    checked(storage.next_revision(&mut revision))?;
    Ok(revision)
}

fn wait_for_transaction_id(timeout_us: i64) -> Result<()> {
    const RETRY_INTERVAL: Duration = Duration::from_millis(1);
    const TIMEOUT: i32 = -4012;
    let timeout = u64::try_from(timeout_us)
        .map(Duration::from_micros)
        .map_err(|_| Error::InvalidArgument)?;
    let started = Instant::now();
    loop {
        let mut ready = false;
        checked(prepare_next_transaction_id(&mut ready))?;
        if ready {
            return Ok(());
        }
        let remaining = timeout.saturating_sub(started.elapsed());
        if remaining.is_zero() {
            return Err(Error::Engine(TIMEOUT));
        }
        std::thread::sleep(remaining.min(RETRY_INTERVAL));
    }
}
