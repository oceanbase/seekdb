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

use crate::bridge::ffi::{prepare_next_transaction_id, CatalogBootstrap, RuntimeVariableInputs};
use crate::{checked, Error, Result};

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
