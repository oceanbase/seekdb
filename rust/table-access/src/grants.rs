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

//! Versioned database and table grants in the committed catalog.

use std::collections::{HashMap, HashSet};

use crate::read::copy_text;
use crate::{CatalogTable, Error, ProjectedRow, ReadStatement, Result};

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Scope {
    Database,
    Table,
}

impl Scope {
    fn history(self) -> CatalogTable {
        match self {
            Self::Database => CatalogTable::DatabasePrivilegeHistory,
            Self::Table => CatalogTable::TablePrivilegeHistory,
        }
    }
}

#[derive(Clone, Copy, Eq, Hash, PartialEq)]
pub struct GrantKey<'a> {
    pub user: u64,
    pub database: &'a [u8],
    pub table: &'a [u8],
}

pub struct Grant {
    pub user: u64,
    pub database: Vec<u8>,
    pub table: Vec<u8>,
    pub version: i64,
    pub privileges: i64,
}

// Column order and bit positions in the schema cache's ObPrivSet representation.
const FIELDS: &[&str] = &[
    "user_id",
    "database_name",
    "schema_version",
    "is_deleted",
    "priv_alter",
    "priv_create",
    "priv_delete",
    "priv_drop",
    "priv_grant_option",
    "priv_insert",
    "priv_update",
    "priv_select",
    "priv_index",
    "priv_create_view",
    "priv_show_view",
    "priv_others",
    "table_name",
];
const PRIVILEGE_BITS: [u32; 11] = [1, 2, 4, 5, 6, 7, 8, 9, 10, 11, 12];
// Packed priv_others bit → schema privilege bit.
const TABLE_EXTRAS: &[(u32, u32)] = &[(6, 22), (9, 37)];
const DATABASE_EXTRAS: &[(u32, u32)] = &[(0, 23), (1, 30), (2, 31), (10, 38)];

fn privileges(row: &ProjectedRow<'_>, scope: Scope) -> Result<i64> {
    let mut mask = 0;
    for (column, bit) in PRIVILEGE_BITS.into_iter().enumerate() {
        if row.integer(4 + column)?.ok_or(Error::NullValue)? == 1 {
            mask |= 1 << bit;
        }
    }
    let extras = row.integer(15)?.unwrap_or_default();
    let additional = if scope == Scope::Database {
        DATABASE_EXTRAS
    } else {
        &[]
    };
    for &(disk, cache) in TABLE_EXTRAS.iter().chain(additional) {
        if extras & (1 << disk) != 0 {
            mask |= 1 << cache;
        }
    }
    Ok(mask)
}

/// None reads all grants. A key set selects only those binary names. The most recent revision
/// at the cutoff wins. Storage collation order can differ from binary cache order.
pub fn grants_at(
    statement: &ReadStatement<'_>,
    scope: Scope,
    version: i64,
    keys: Option<&HashSet<GrantKey<'_>>>,
) -> Result<Vec<Grant>> {
    if keys.is_some_and(HashSet::is_empty) {
        return Ok(Vec::new());
    }
    let prefix = keys.and_then(|keys| {
        let first = keys.iter().next()?;
        keys.iter()
            .all(|key| key.user == first.user)
            .then_some(first.user as i64)
    });
    let fields = if scope == Scope::Table {
        FIELDS
    } else {
        &FIELDS[..16]
    };
    let mut latest = HashMap::new();
    statement.scan_descending(scope.history(), prefix, fields, |row| {
        let Some(revision) = row.integer(2)? else {
            return Ok(());
        };
        if revision > version {
            return Ok(());
        }
        let id = row.integer(0)?.ok_or(Error::NullValue)?;
        let db = row.bytes(1)?.ok_or(Error::NullValue)?;
        let table = if scope == Scope::Table {
            row.bytes(16)?.ok_or(Error::NullValue)?
        } else {
            &[]
        };
        let key = GrantKey {
            user: id as u64,
            database: db,
            table,
        };
        if keys.is_some_and(|keys| !keys.contains(&key)) {
            return Ok(());
        }
        let deleted = row.integer(3)?.ok_or(Error::NullValue)? != 0;
        let mask = if deleted {
            None
        } else {
            Some(privileges(&row, scope)?)
        };
        latest.try_reserve(1).map_err(|_| Error::OutOfMemory)?;
        let current = latest
            .entry((id, copy_text(db)?, copy_text(table)?))
            .or_insert((revision, mask));
        if revision > current.0 {
            *current = (revision, mask);
        }
        Ok(())
    })?;
    let mut grants = Vec::new();
    grants
        .try_reserve(latest.len())
        .map_err(|_| Error::OutOfMemory)?;
    for ((user, database, table), (version, privileges)) in latest {
        if let Some(privileges) = privileges {
            grants.push(Grant {
                user: user as u64,
                database,
                table,
                version,
                privileges,
            });
        }
    }
    grants.sort_unstable_by(|a, b| {
        (b.user as i64, &b.database, &b.table).cmp(&(a.user as i64, &a.database, &a.table))
    });
    Ok(grants)
}
