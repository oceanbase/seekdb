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

//! Versioned table definitions used by catalog refresh.

use crate::{CatalogTable, Error, ProjectedRow, ReadStatement, Result};

pub struct Partition<'a> {
    pub function: i64,
    pub count: i64,
    pub expression: &'a [u8],
}

pub struct TableDefinition<'a> {
    pub id: u64,
    pub version: i64,
    pub name: &'a [u8],
    pub database: u64,
    pub data_table: u64,
    pub table_type: i64,
    pub table_mode: i32,
    pub index_type: i64,
    pub index_status: i64,
    pub partition_level: i64,
    pub partition_status: i64,
    pub partition_version: i64,
    pub partition: Partition<'a>,
    pub subpartition: Partition<'a>,
    pub subpartition_template: i64,
    pub session: u64,
    pub association: u64,
    pub dependency_version: i64,
    pub tablet: u64,
    pub object_status: i64,
    pub truncate_version: i64,
}

impl TableDefinition<'_> {
    pub fn is_user_table(&self) -> bool {
        // __all_table_history.table_type uses the persisted ObTableType value.
        self.table_type == 3
    }

    pub fn is_index(&self) -> bool {
        self.table_type == AuxiliaryTableKind::Index as i64
    }

    pub fn is_ordinary_local_index(&self) -> bool {
        self.is_index() && self.index_type == 1
    }

    pub fn is_available_index(&self) -> bool {
        self.is_index() && self.index_status == 2
    }

    pub fn index_name(&self) -> Option<&[u8]> {
        let suffix = self.name.strip_prefix(b"__idx_")?;
        let separator = suffix.iter().position(|byte| !byte.is_ascii_digit())?;
        let name = suffix[separator..].strip_prefix(b"_")?;
        (!name.is_empty()).then_some(name)
    }

    pub fn is_user_hidden(&self) -> bool {
        // The hidden flag is bit 1 of the table state packed at offset 12.
        self.table_mode & (2 << 12) != 0
    }

    pub fn is_recycled(&self) -> bool {
        // Tables in the built-in recycle-bin schema are invisible to name binding.
        self.database == 201_004
    }

    pub fn is_partitioned(&self) -> bool {
        self.partition_level != 0
    }

    pub fn is_index_organized(&self) -> bool {
        // Organization is bit 22 of the persisted mode. Zero is index-organized.
        self.table_mode & (1 << 22) == 0
    }
}

/// Count physical history rows, including obsolete definitions and tombstones.
pub fn history_count(statement: &ReadStatement<'_>) -> Result<i64> {
    let mut count: i64 = 0;
    statement.scan(CatalogTable::TableHistory, &["table_id"], |_| {
        count = count.checked_add(1).ok_or(Error::Unexpected)?;
        Ok(())
    })?;
    Ok(count)
}

/// Calculate the refresh budget with one interval for every 70,000 physical rows, plus one.
pub fn refresh_timeout(count: i64, interval: i64) -> Result<i64> {
    if count < 0 || interval <= 0 {
        return Err(Error::InvalidArgument);
    }
    (count / 70_000 + 1)
        .checked_mul(interval)
        .ok_or(Error::InvalidArgument)
}

/// Publish live definitions at the cutoff. The refresh skips the core table on a full
/// load, and incremental loads resolve only the requested IDs at that same cutoff.
pub fn visit_definitions(
    statement: &ReadStatement<'_>,
    cutoff: i64,
    ids: Option<&[u64]>,
    mut consume: impl FnMut(TableDefinition<'_>) -> Result<()>,
) -> Result<()> {
    const FIELDS: &[&str] = &[
        "table_id",
        "schema_version",
        "is_deleted",
        "table_type",
        "database_id",
        "data_table_id",
        "part_num",
        "sub_part_num",
        "part_level",
        "index_status",
        "partition_status",
        "partition_schema_version",
        "index_type",
        "session_id",
        "table_mode",
        "part_func_type",
        "part_func_expr",
        "sub_part_func_type",
        "sub_part_func_expr",
        "table_name",
        "sub_part_template_flags",
        "association_table_id",
        "max_dependency_version",
        "tablet_id",
        "object_status",
        "truncate_version",
    ];

    if let Some(ids) = ids {
        let mut keys = ids.to_vec();
        keys.sort_unstable();
        keys.dedup();
        for id in keys.into_iter().rev() {
            let Ok(key) = i64::try_from(id) else { continue };
            find_table_revision(statement, key, cutoff, FIELDS, |row| {
                let revision = row.integer(1)?.ok_or(Error::NullValue)?;
                if row.integer(2)?.ok_or(Error::NullValue)? == 0 {
                    consume(decode_definition(id, revision, &row)?)?;
                }
                // A deletion is the selected revision and must end the physical search.
                Ok(())
            })?;
        }
    } else {
        let mut previous = None;
        statement.scan_descending(CatalogTable::TableHistory, None, FIELDS, |row| {
            let revision = row.integer(1)?.ok_or(Error::NullValue)?;
            if revision > cutoff {
                return Ok(());
            }
            let id = row.integer(0)?.ok_or(Error::NullValue)? as u64;
            if previous.replace(id) != Some(id)
                && id != CatalogTable::CoreCells as u64
                // The full-load SQL only selected live rows. NULL did not match is_deleted = 0.
                && row.integer(2)? == Some(0)
            {
                consume(decode_definition(id, revision, &row)?)?;
            }
            Ok(())
        })?;
    }
    Ok(())
}

pub(crate) fn find_table_revision<T>(
    statement: &ReadStatement<'_>,
    key: i64,
    cutoff: i64,
    fields: &[&str],
    mut decode: impl FnMut(ProjectedRow<'_>) -> Result<T>,
) -> Result<Option<T>> {
    statement.find_latest(CatalogTable::TableHistory, key, fields, |row| {
        if row.integer(1)?.ok_or(Error::NullValue)? > cutoff {
            Ok(None)
        } else {
            decode(row).map(Some)
        }
    })
}

/// Resolve the currently published physical table layout in this snapshot.
pub(crate) fn live_table_version(
    statement: &ReadStatement<'_>,
    table: CatalogTable,
) -> Result<i64> {
    const FIELDS: &[&str] = &["table_id", "schema_version", "is_deleted"];
    find_table_revision(statement, table as i64, i64::MAX, FIELDS, |row| {
        if row.integer(2)?.ok_or(Error::NullValue)? != 0 {
            return Ok(None);
        }
        row.integer(1)
    })?
    .flatten()
    .ok_or(Error::TableNotExist)
}

#[repr(i64)]
pub enum AuxiliaryTableKind {
    Index = 5,
    LobPiece = 12,
    LobMeta = 13,
}

pub struct AuxiliaryTable {
    pub id: u64,
    pub kind: AuxiliaryTableKind,
    pub index_type: i64,
}

/// Resolve auxiliary tables from one catalog snapshot. The index discovers
/// identities across all revisions. Each identity's latest visible definition
/// decides whether it is still live at the requested schema cutoff.
pub fn auxiliary_tables(
    statement: &ReadStatement<'_>,
    owner: u64,
    cutoff: i64,
) -> Result<Vec<AuxiliaryTable>> {
    let Ok(owner) = i64::try_from(owner) else {
        return Ok(Vec::new());
    };
    if cutoff <= 0 {
        return Ok(Vec::new());
    }
    let mut ids = Vec::new();
    statement.scan_integer_prefix(
        CatalogTable::TableHistoryByDataTable,
        owner,
        &["table_id"],
        |row| {
            let id = row.integer(0)?.ok_or(Error::NullValue)?;
            if ids.last() != Some(&id) {
                ids.try_reserve(1).map_err(|_| Error::OutOfMemory)?;
                ids.push(id);
            }
            Ok(())
        },
    )?;
    const FIELDS: &[&str] = &[
        "table_id",
        "schema_version",
        "is_deleted",
        "table_type",
        "index_type",
    ];
    let mut tables = Vec::new();
    // The index orders the identities within a data-table prefix by table ID.
    for id in ids {
        let record = find_table_revision(statement, id, cutoff, FIELDS, |row| {
            if row.integer(2)? != Some(0) {
                return Ok(None);
            }
            let kind = match row.integer(3)?.ok_or(Error::NullValue)? {
                5 => AuxiliaryTableKind::Index,
                12 => AuxiliaryTableKind::LobPiece,
                13 => AuxiliaryTableKind::LobMeta,
                _ => return Ok(None),
            };
            Ok(Some(AuxiliaryTable {
                id: id as u64,
                kind,
                index_type: row.integer(4)?.ok_or(Error::NullValue)?,
            }))
        })?;
        if let Some(Some(record)) = record {
            tables.try_reserve(1).map_err(|_| Error::OutOfMemory)?;
            tables.push(record);
        }
    }
    Ok(tables)
}

/// Read indexes for a data table using the inverse catalog key and the visible definitions.
pub fn visit_indexes(
    statement: &ReadStatement<'_>,
    owner: u64,
    cutoff: i64,
    mut visit: impl FnMut(TableDefinition<'_>) -> Result<()>,
) -> Result<()> {
    let ids: Vec<_> = auxiliary_tables(statement, owner, cutoff)?
        .into_iter()
        .filter(|table| matches!(table.kind, AuxiliaryTableKind::Index))
        .map(|table| table.id)
        .collect();
    visit_definitions(statement, cutoff, Some(&ids), |table| {
        if table.data_table == owner && table.is_index() {
            visit(table)?;
        }
        Ok(())
    })
}

fn decode_definition<'a>(
    id: u64,
    revision: i64,
    row: &'a ProjectedRow<'_>,
) -> Result<TableDefinition<'a>> {
    let required = |index| row.integer(index)?.ok_or(Error::NullValue);
    let text = |index| row.bytes(index)?.ok_or(Error::NullValue);
    Ok(TableDefinition {
        id,
        version: revision,
        table_type: required(3)?,
        database: required(4)? as u64,
        data_table: required(5)? as u64,
        partition_level: required(8)?,
        index_status: required(9)?,
        partition_status: row.integer(10)?.unwrap_or_default(),
        partition_version: row.integer(11)?.unwrap_or_default(),
        index_type: required(12)?,
        session: row.integer(13)?.unwrap_or_default() as u64,
        table_mode: row.integer(14)?.unwrap_or_default() as i32,
        partition: Partition {
            function: required(15)?,
            count: required(6)?,
            expression: text(16)?,
        },
        subpartition: Partition {
            function: required(17)?,
            count: required(7)?,
            expression: text(18)?,
        },
        name: text(19)?,
        subpartition_template: row.integer(20)?.unwrap_or(1),
        association: row.integer(21)?.map_or(u64::MAX, |value| value as u64),
        dependency_version: row.integer(22)?.unwrap_or(-1),
        tablet: row.integer(23)?.unwrap_or_default() as u64,
        object_status: row.integer(24)?.unwrap_or(1),
        truncate_version: row.integer(25)?.unwrap_or(-1),
    })
}

#[cfg(test)]
mod tests {
    use super::refresh_timeout;
    use crate::Error;

    #[test]
    fn refresh_budget_advances_at_each_history_threshold() {
        let interval = 30_000_000;
        for (rows, intervals) in [(0, 1), (69_999, 1), (70_000, 2), (139_999, 2), (140_000, 3)] {
            assert_eq!(refresh_timeout(rows, interval), Ok(interval * intervals));
        }
        assert_eq!(
            refresh_timeout(70_000, i64::MAX),
            Err(Error::InvalidArgument)
        );
    }
}
