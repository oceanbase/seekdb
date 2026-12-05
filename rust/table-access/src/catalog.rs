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

//! Versioned system catalog reads and bootstrap publication.

use crate::{write_transaction, CatalogTable, Error, ReadStatement, Result};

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

/// Database facts valid for the duration of one row visit.
pub struct Database<'a> {
    pub id: u64,
    pub version: i64,
    pub name: &'a [u8],
    pub recycled: bool,
}

/// Select the newest revision at or below the requested version for each ID.
/// A tombstone hides all earlier revisions, including an earlier use of a name.
/// Selected IDs share the statement snapshot. None requests the complete catalog.
pub fn visit_databases(
    statement: &ReadStatement<'_>,
    version: i64,
    ids: Option<&[u64]>,
    mut visit: impl FnMut(Database<'_>) -> Result<()>,
) -> Result<()> {
    let fields = [
        "database_id",
        "schema_version",
        "is_deleted",
        "database_name",
        "in_recyclebin",
    ];
    let mut previous = None;
    let mut scan = |prefix| {
        statement.scan_descending(CatalogTable::DatabaseHistory, prefix, &fields, |row| {
            let revision = row.integer(1)?.ok_or(Error::NullValue)?;
            if revision > version {
                return Ok(());
            }
            let id = row.integer(0)?.ok_or(Error::NullValue)? as u64;
            let deleted = row.integer(2)?.ok_or(Error::NullValue)? != 0;
            let first = previous.replace(id) != Some(id);
            if !deleted {
                // The catalog diagnoses malformed visible history even below a newer revision.
                let name = row.bytes(3)?.ok_or(Error::NullValue)?;
                if first {
                    visit(Database {
                        id,
                        version: revision,
                        name,
                        recycled: row.integer(4)?.unwrap_or_default() != 0,
                    })?;
                }
            }
            Ok(())
        })
    };
    if let Some(ids) = ids {
        let mut keys = ids.to_vec();
        keys.sort_unstable();
        keys.dedup();
        for key in keys.into_iter().rev() {
            if let Ok(key) = i64::try_from(key) {
                scan(Some(key))?;
            }
        }
        Ok(())
    } else {
        scan(None)
    }
}
