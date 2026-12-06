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

use std::pin::Pin;

use crate::bridge::ffi::CatalogBootstrap;
use crate::{checked, Error, Result};

pub(crate) fn bootstrap_system_catalog(
    storage: Pin<&mut CatalogBootstrap>,
    initial_version: i64,
) -> i32 {
    initialize(storage, initial_version).map_or_else(Error::code, |()| 0)
}

fn initialize(mut storage: Pin<&mut CatalogBootstrap>, initial_version: i64) -> Result<()> {
    const ALREADY_INITIALIZED: i32 = -4005;
    let mut version = 0;
    checked(storage.as_mut().read_catalog_version(&mut version))?;
    if version != initial_version {
        return Err(Error::Engine(ALREADY_INITIALIZED));
    }

    checked(storage.as_mut().create_core_tablets())?;
    checked(storage.as_mut().enter_catalog_bootstrap())?;
    checked(storage.as_mut().seed_global_catalog())?;
    checked(storage.as_mut().prepare_system_definitions())?;
    checked(storage.as_mut().publish_system_definitions())?;

    // Tablet creation can overlap the physical writes to the core catalog.
    checked(storage.as_mut().start_system_tablets())?;
    checked(storage.as_mut().load_system_definitions())?;
    checked(storage.as_mut().join_system_tablets())?;

    checked(storage.as_mut().seed_runtime_catalog())?;
    checked(storage.refresh_system_catalog())
}
