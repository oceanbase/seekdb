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

use crate::{CatalogTable, Error, PrimaryKey, ReadStatement, Result};

#[derive(Clone, Copy)]
pub enum ObjectKind {
    Table,
    Database,
}

pub struct VersionHistory {
    pub descending: Vec<i64>,
    pub newest_deleted: bool,
    pub minimum: Option<i64>,
}

/// Keep only the recent versions needed by the cache, while finding the
/// earliest revision in the entire visible history on this snapshot.
pub fn history(
    statement: &ReadStatement<'_>,
    object: ObjectKind,
    id: u64,
    cutoff: i64,
    limit: usize,
) -> Result<VersionHistory> {
    let mut history = VersionHistory {
        descending: Vec::new(),
        newest_deleted: false,
        minimum: None,
    };
    if limit == 0 {
        return Ok(history);
    }
    let Ok(prefix) = i64::try_from(id) else {
        return Ok(history);
    };
    history
        .descending
        .try_reserve(limit)
        .map_err(|_| Error::OutOfMemory)?;
    let table = match object {
        ObjectKind::Table => CatalogTable::TableHistory,
        ObjectKind::Database => CatalogTable::DatabaseHistory,
    };
    statement.scan_descending(
        table,
        Some(prefix),
        &["schema_version", "is_deleted"],
        |row| {
            let revision = row.integer(0)?.ok_or(Error::NullValue)?;
            if revision <= cutoff {
                if history.descending.is_empty() {
                    history.newest_deleted = row.integer(1)?.ok_or(Error::NullValue)? != 0;
                }
                if history.descending.len() < limit {
                    history.descending.push(revision);
                }
                history.minimum = Some(revision);
            }
            Ok(())
        },
    )?;
    Ok(history)
}

pub enum OriginalVersion {
    Present(i64),
    Invalid(i64),
    Missing,
}

pub fn original_table_version(statement: &ReadStatement<'_>, id: u64) -> Result<OriginalVersion> {
    let Ok(key) = i64::try_from(id) else {
        return Ok(OriginalVersion::Missing);
    };
    let version = statement.get_key(
        CatalogTable::OriginalTableVersion,
        PrimaryKey::Integer(key),
        &["ori_schema_version"],
        |row| row.integer(0),
    )?;
    Ok(match version {
        Some(Some(version)) if version > 0 => OriginalVersion::Present(version),
        Some(version) => OriginalVersion::Invalid(version.unwrap_or(-1)),
        None => OriginalVersion::Missing,
    })
}

pub struct TableVersion {
    pub table: u64,
    pub revision: i64,
    pub deleted: bool,
}

/// At most one result per requested identity, in descending identity order.
/// A recent tombstone is explicit, and a missing history is omitted.
pub fn latest_table_versions(
    statement: &ReadStatement<'_>,
    ids: &[u64],
) -> Result<Vec<TableVersion>> {
    if ids.contains(&u64::MAX) {
        return Err(Error::InvalidArgument);
    }
    let mut ordered = ids.to_vec();
    ordered.sort_unstable();
    ordered.dedup();
    let mut versions = Vec::with_capacity(ordered.len());
    for table in ordered.into_iter().rev() {
        let Ok(key) = i64::try_from(table) else {
            continue;
        };
        let latest = statement.find_latest(
            CatalogTable::TableHistory,
            key,
            &["schema_version", "is_deleted"],
            |row| {
                Ok(Some(TableVersion {
                    table,
                    revision: row.integer(0)?.ok_or(Error::NullValue)?,
                    deleted: row.integer(1)?.ok_or(Error::NullValue)? != 0,
                }))
            },
        )?;
        versions.extend(latest);
    }
    Ok(versions)
}
