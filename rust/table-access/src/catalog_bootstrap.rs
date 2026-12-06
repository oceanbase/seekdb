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

use std::pin::Pin;
use std::time::{Duration, Instant};

use crate::bridge::ffi::{
    prepare_next_transaction_id, BootstrapVariableRow, CatalogBootstrap, RuntimeCatalogStorage,
    RuntimeVariableInputs,
};
use crate::{checked, Error, Result, Statement};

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
    checked(storage.as_mut().load_system_definitions())?;
    checked(storage.as_mut().join_system_tablets())?;

    checked(storage.as_mut().seed_runtime_catalog(&variables))?;
    checked(storage.refresh_system_catalog())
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
    crate::catalog::finish_runtime_bootstrap(statement, final_revision)?;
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
