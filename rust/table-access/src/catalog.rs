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

//! Catalog version publication during serialized bootstrap.

use crate::{write_transaction, Error, Result};

/// Each version becomes durable before the following one is attempted.
pub fn publish_bootstrap_versions(core: i64, system: i64) -> Result<()> {
    for (name, version) in [
        ("core_schema_version", core),
        ("sys_schema_version", system),
        ("normal_schema_version", system),
    ] {
        if version <= 0 {
            return Err(Error::InvalidArgument);
        }
        write_transaction(|statement| {
            statement.advance_integer("__all_global_stat", 1, name, version)
        })?;
    }
    Ok(())
}
