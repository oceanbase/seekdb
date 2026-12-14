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

use crate::{
    write_transaction, CatalogTable, Error, FieldValue, PrimaryKey, ProjectedRow, ReadStatement,
    Result, Statement,
};

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

const GLOBAL_STAT: &str = "__all_global_stat";
const NORMAL_SCHEMA_VERSION: &str = "normal_schema_version";
const BASELINE_SCHEMA_VERSION: &str = "baseline_schema_version";
/// The baseline is unset until the bootstrap journal has been published.
pub const UNSET_BASELINE_SCHEMA_VERSION: i64 = -1;
const TABLET_ID_COUNTER: &str = "ob_max_used_non_primary_key_table_tablet_id";
const UNKNOWN_SCHEMA_STATUS: crate::ffi::SchemaStatusValues = crate::ffi::SchemaStatusValues {
    snapshot_timestamp: -1,
    readable_schema_version: -1,
};

static DDL_ROLE_ACTIVE: AtomicBool = AtomicBool::new(false);

/// Keeps the catalog lifecycle scoped to the instance. The caller drops this
/// guard after catalog workers stop and before the storage runtime closes.
pub struct CatalogRoleLifetime {
    _private: (),
}

pub fn begin_catalog_role() -> CatalogRoleLifetime {
    set_catalog_role_active(false);
    CatalogRoleLifetime { _private: () }
}

impl Drop for CatalogRoleLifetime {
    fn drop(&mut self) {
        set_catalog_role_active(false);
    }
}

pub fn catalog_role_active() -> bool {
    DDL_ROLE_ACTIVE.load(Ordering::Acquire)
}

/// Sets catalog service availability. Physical transaction admission owns the
/// write capability separately, including when the catalog serves a standby.
pub fn set_catalog_role_active(active: bool) {
    DDL_ROLE_ACTIVE.store(active, Ordering::Release);
}

/// Retry the physical catalog refresh during startup while the DDL role remains active.
pub fn retry_bootstrap_refresh<T>(
    storage: &mut T,
    mut active: impl FnMut(&mut T) -> bool,
    mut refresh: impl FnMut(&mut T) -> i32,
    mut wait: impl FnMut(Duration) -> Result<()>,
) -> Result<()> {
    const CANCELED: Error = Error::Engine(-4072);
    const RETRY_INTERVAL: Duration = Duration::from_millis(500);
    while active(storage) {
        let status = refresh(storage);
        if status == 0 {
            return if active(storage) { Ok(()) } else { Err(CANCELED) };
        }
        eprintln!("seekdb: bootstrap catalog refresh failed with storage error {status}");
        wait(RETRY_INTERVAL)?;
    }
    Err(CANCELED)
}

/// Reload the cache from the committed status row. Read and publication are
/// serialized with the persistence path, including the C++ storage consumers.
pub fn reload_schema_status() -> Result<()> {
    const ENTRY_NOT_EXIST: i32 = -4018;
    crate::checked(crate::ffi::with_schema_status_storage(|storage| {
        let mut row = crate::ffi::StoredSchemaStatus {
            id: 0,
            values: UNKNOWN_SCHEMA_STATUS,
        };
        match storage.read(&mut row) {
            ENTRY_NOT_EXIST => 0,
            0 if row.id != 1 => Error::InvalidData.code(),
            0 => {
                let current = storage.current();
                if row.values.snapshot_timestamp == UNKNOWN_SCHEMA_STATUS.snapshot_timestamp
                    || row.values.snapshot_timestamp >= current.snapshot_timestamp
                {
                    storage.publish(&row.values);
                }
                0
            }
            code => code,
        }
    }))
}

pub(crate) fn reset_runtime_schema_status() -> Result<()> {
    crate::checked(crate::ffi::with_schema_status_storage(|mut storage| {
        let status = storage.as_mut().write(&UNKNOWN_SCHEMA_STATUS);
        if status == 0 {
            storage.publish(&UNKNOWN_SCHEMA_STATUS);
        }
        status
    }))
}

/// Initialize the global catalog before published system table layouts exist.
pub(crate) fn seed_bootstrap_global_catalog(initial_version: i64) -> Result<()> {
    const MINIMUM_SNAPSHOT_SCN: i64 = 0;
    const STATE_NOT_MATCH: i32 = -4109;
    let stats = [
        ("core_schema_version", initial_version),
        ("sys_schema_version", initial_version),
        (NORMAL_SCHEMA_VERSION, initial_version),
        (BASELINE_SCHEMA_VERSION, UNSET_BASELINE_SCHEMA_VERSION),
        ("snapshot_gc_scn", MINIMUM_SNAPSHOT_SCN),
        ("gc_schema_version", 0),
        ("ddl_epoch", 0),
        ("change_stream_applied_scn", 0),
        ("change_stream_min_dep_lsn", 0),
        ("change_stream_resume_end_lsn", 0),
        ("change_stream_resume_schema_version", 0),
    ];
    write_transaction(|statement| {
        let mut row_id = None;
        let mut found = stats.map(|_| None);
        statement.reader().scan_text_prefix(
            CatalogTable::CoreCells,
            GLOBAL_STAT.as_bytes(),
            &["row_id", "column_name", "column_value"],
            |row| {
                let id = row.integer(0)?.ok_or(Error::InvalidData)?;
                if id <= 0 || row_id.replace(id).is_some_and(|previous| previous != id) {
                    return Err(Error::Unexpected);
                }
                let name = row.bytes(1)?.ok_or(Error::InvalidData)?;
                if let Some(index) = stats.iter().position(|(column, _)| column.as_bytes() == name)
                {
                    let value = bootstrap_integer(row.bytes(2)?)?;
                    if found[index].replace(value).is_some() {
                        return Err(Error::InvalidData);
                    }
                }
                Ok(())
            },
        )?;
        let row_id = row_id.unwrap_or(1);
        for ((column, value), previous) in stats.into_iter().zip(found) {
            if let Some(previous) = previous {
                if previous != value {
                    return Err(Error::Engine(STATE_NOT_MATCH));
                }
                continue;
            }
            set_bootstrap_integer(statement, GLOBAL_STAT, row_id, column, value)?;
        }
        Ok(())
    })?;

    // The physical cache starts at the same initial status. Write its durable
    // row after the global cells commit, before publishing any table layouts.
    write_transaction(|statement| {
        for (column, value) in [
            ("id", 1),
            ("snapshot_timestamp", UNKNOWN_SCHEMA_STATUS.snapshot_timestamp),
            ("readable_schema_version", UNKNOWN_SCHEMA_STATUS.readable_schema_version),
        ] {
            set_bootstrap_integer(statement, "__all_schema_status", 1, column, value)?;
        }
        Ok(())
    })
}

fn set_bootstrap_integer(
    statement: &mut Statement<'_>,
    table: &str,
    row_id: i64,
    column: &str,
    value: i64,
) -> Result<()> {
    let mut code = 0;
    // The core-cell writer takes its layout from the physical core tablet.
    let mut row = statement
        .engine
        .as_mut()
        .find_cell(table, row_id, column, &mut code);
    crate::checked(code)?;
    if row.is_null() {
        return Err(Error::Unexpected);
    }
    if row.present() {
        let previous = bootstrap_integer((!row.value_is_null()).then(|| row.value_bytes()))?;
        if previous == value {
            return Ok(());
        }
    }
    crate::checked(row.pin_mut().replace_bytes(value.to_string().as_bytes()))
}

fn bootstrap_integer(bytes: Option<&[u8]>) -> Result<i64> {
    let bytes = bytes.ok_or(Error::InvalidData)?;
    std::str::from_utf8(bytes)
        .ok()
        .filter(|text| !text.starts_with('+'))
        .and_then(|text| text.parse().ok())
        .ok_or(Error::InvalidData)
}

/// Read the version published in the same transaction as its catalog changes.
pub fn committed_schema_version(statement: &ReadStatement<'_>) -> Result<i64> {
    statement
        .find_first(
            CatalogTable::CoreCells,
            Some(GLOBAL_STAT.as_bytes()),
            &["row_id", "column_name", "column_value"],
            |row| {
                if row.integer(0)? != Some(1)
                    || !row.text_equals(1, NORMAL_SCHEMA_VERSION.as_bytes())?
                {
                    return Ok(None);
                }
                let value = row.bytes(2)?.ok_or(Error::NullValue)?;
                std::str::from_utf8(value)
                    .ok()
                    .and_then(|text| text.parse::<i64>().ok())
                    .filter(|version| *version > 0)
                    .map(Some)
                    .ok_or(Error::InvalidData)
            },
        )?
        .ok_or(Error::EndOfIteration)
}

pub fn reserve_tablet_id(statement: &mut Statement<'_>) -> Result<u64> {
    reserve_id(statement, TABLET_ID_COUNTER.as_bytes())
}

fn reserve_id(statement: &mut Statement<'_>, name: &[u8]) -> Result<u64> {
    let table = CatalogTable::SystemStatistics;
    let version = crate::tables::live_table_version(&statement.reader(), table)?;
    let now = timestamp_micros()?;
    let (value, data_type, info, created, modified) = statement.reader().get(
        table, name, &["value", "data_type", "info", "gmt_create", "gmt_modified"],
        |row| Ok((
            row.bytes(0)?.ok_or(Error::NullValue)?.to_vec(),
            row.integer(1)?.ok_or(Error::NullValue)?,
            row.bytes(2)?.map(<[u8]>::to_vec),
            row.timestamp_micros(3)?, row.timestamp_micros(4)?,
        )),
    )?.ok_or(Error::InvalidData)?;
    let id = std::str::from_utf8(&value).ok().and_then(|text| text.parse::<u64>().ok())
        .and_then(|previous| previous.checked_add(1)).filter(|id| *id <= i64::MAX as u64)
        .ok_or(Error::InvalidData)?;
    let updated = id.to_string();
    let timestamp = |value: Option<i64>| value.map_or(FieldValue::Null, FieldValue::TimestampMicros);
    statement.update_tuple(table, version, [
        ("name", FieldValue::Bytes(name), FieldValue::Bytes(name)),
        ("data_type", FieldValue::Integer(data_type), FieldValue::Integer(data_type)),
        ("value", FieldValue::Bytes(&value), FieldValue::Bytes(updated.as_bytes())),
        ("info", info.as_deref().map_or(FieldValue::Null, FieldValue::Bytes),
                 info.as_deref().map_or(FieldValue::Null, FieldValue::Bytes)),
        ("gmt_create", timestamp(created), timestamp(created)),
        ("gmt_modified", timestamp(modified), FieldValue::TimestampMicros(now)),
    ])?;
    Ok(id)
}

/// Seed the allocator rows in the transaction publishing the initial catalog.
pub(crate) fn seed_initial_id_counters(statement: &mut Statement<'_>) -> Result<()> {
    const SIGNED_INTEGER_TYPE: i64 = 5;
    const SYSTEM_ROUTINE_ID_FLOOR: i64 = 310000;
    use FieldValue::{Bytes, Integer, TimestampMicros};

    let tablet_floor = positive_catalog_id(crate::bridge::ffi::first_mapped_tablet_id())?;
    let counters: [(&str, &[u8], i64); 4] = [
        ("ob_max_used_server_id", b"max used server id", 0),
        ("ob_max_used_ddl_task_id", b"max used ddl task id", 1),
        (
            TABLET_ID_COUNTER,
            b"ob max used non primary key table tablet id",
            tablet_floor,
        ),
        (
            "ob_max_used_sys_pl_object_id",
            b"max used sys pl object id",
            SYSTEM_ROUTINE_ID_FLOOR,
        ),
    ];
    let table = CatalogTable::SystemStatistics;
    let layout = crate::tables::live_table_version(&statement.reader(), table)?;
    let now = timestamp_micros()?;
    for (name, info, value) in counters {
        let value = value.to_string();
        statement.insert_tuple(table, layout, [
            ("name", Bytes(name.as_bytes())),
            ("data_type", Integer(SIGNED_INTEGER_TYPE)),
            ("value", Bytes(value.as_bytes())),
            ("info", Bytes(info)),
            ("gmt_create", TimestampMicros(now)),
            ("gmt_modified", TimestampMicros(now / 1_000_000 * 1_000_000)),
        ])?;
    }
    Ok(())
}

/// Read a persisted tablet mapping using the caller's transaction and snapshot.
pub fn mapped_table(statement: &ReadStatement<'_>, tablet: i64) -> Result<Option<u64>> {
    statement.get_key(
        CatalogTable::TabletMapping,
        PrimaryKey::Integer(tablet),
        &["table_id"],
        |row| {
            let id = row.integer(0)?.ok_or(Error::NullValue)? as u64;
            if id == u64::MAX {
                return Err(Error::InvalidArgument);
            }
            Ok(id)
        },
    )
}

/// One worker's mappings during one change-stream batch. Each uncached user
/// tablet observes the latest committed mapping, including a missing entry.
#[derive(Default)]
pub struct TabletMappings {
    tables: HashMap<i64, Option<u64>>,
}

impl TabletMappings {
    pub fn lookup(&mut self, tablet: u64) -> Result<Option<u64>> {
        if tablet == 0 {
            return Err(Error::InvalidArgument);
        }
        if tablet < crate::bridge::ffi::first_mapped_tablet_id() {
            return Ok(Some(tablet));
        }
        let Ok(key) = i64::try_from(tablet) else {
            // No signed catalog key can equal this positive tablet ID.
            return Ok(None);
        };
        if let Some(&table) = self.tables.get(&key) {
            return Ok(table);
        }
        let table = crate::read_transaction(|statement| mapped_table(statement, key))?;
        self.tables.try_reserve(1).map_err(|_| Error::OutOfMemory)?;
        self.tables.insert(key, table);
        Ok(table)
    }
}

#[derive(Clone, Copy)]
pub struct TabletMapping {
    pub tablet: u64,
    pub table: u64,
}

const LIVE_TABLETS: CatalogTable = CatalogTable::TabletMapping;
const TABLET_HISTORY: CatalogTable = CatalogTable::TabletMappingHistory;

#[derive(Clone, Copy)]
struct TabletRow {
    owner: FieldValue<'static>,
    created: FieldValue<'static>,
    modified: FieldValue<'static>,
}

impl TabletRow {
    fn find(statement: &ReadStatement<'_>, tablet: i64) -> Result<Option<Self>> {
        use FieldValue::{Integer, Null, TimestampMicros};
        statement.get_key(
            LIVE_TABLETS,
            PrimaryKey::Integer(tablet),
            &["table_id", "gmt_create", "gmt_modified"],
            |row| {
                Ok(Self {
                    owner: row.integer(0)?.map_or(Null, Integer),
                    created: row.timestamp_micros(1)?.map_or(Null, TimestampMicros),
                    modified: row.timestamp_micros(2)?.map_or(Null, TimestampMicros),
                })
            },
        )
    }

    fn fields(self, tablet: i64) -> [(&'static str, FieldValue<'static>); 4] {
        [
            ("tablet_id", FieldValue::Integer(tablet)),
            ("table_id", self.owner),
            ("gmt_create", self.created),
            ("gmt_modified", self.modified),
        ]
    }

    fn replace_owner(
        self,
        statement: &mut Statement<'_>,
        layout: i64,
        tablet: i64,
        owner: FieldValue<'static>,
        now: FieldValue<'static>,
    ) -> Result<Self> {
        let next = Self {
            owner,
            modified: now,
            ..self
        };
        let before = self.fields(tablet);
        let after = next.fields(tablet);
        statement.update_tuple(
            LIVE_TABLETS,
            layout,
            std::array::from_fn::<_, 4, _>(|i| (before[i].0, before[i].1, after[i].1)),
        )?;
        Ok(next)
    }
}

fn positive_catalog_id(id: u64) -> Result<i64> {
    i64::try_from(id)
        .ok()
        .filter(|id| *id > 0)
        .ok_or(Error::InvalidArgument)
}

/// Apply one current-mapping batch inside the caller's tablet publication transaction.
pub fn upsert_tablet_mappings(
    statement: &mut Statement<'_>,
    rows: impl ExactSizeIterator<Item = TabletMapping> + Clone,
) -> Result<()> {
    if rows.len() == 0 {
        return Err(Error::InvalidArgument);
    }
    statement.retry_stale_write_once(|statement| {
        let layout = crate::tables::live_table_version(&statement.reader(), LIVE_TABLETS)?;
        let now = FieldValue::TimestampMicros(timestamp_micros()?);
        let mut written = HashMap::new();
        written
            .try_reserve(rows.len())
            .map_err(|_| Error::OutOfMemory)?;
        for row in rows.clone() {
            let tablet = positive_catalog_id(row.tablet)?;
            let owner = FieldValue::Integer(positive_catalog_id(row.table)?);
            // Repeated input keys observe earlier writes irrespective of the snapshot.
            let previous = written.get(&tablet).copied();
            let existing = match previous {
                Some(existing) => Some(existing),
                None => TabletRow::find(&statement.reader(), tablet)?,
            };
            let current = match existing {
                None => {
                    let row = TabletRow {
                        owner,
                        created: now,
                        modified: now,
                    };
                    statement.insert_tuple(LIVE_TABLETS, layout, row.fields(tablet))?;
                    row
                }
                Some(old) if old.owner != owner => {
                    old.replace_owner(statement, layout, tablet, owner, now)?
                }
                Some(old) => {
                    if previous.is_none() {
                        statement.lock_integer_keys(LIVE_TABLETS, &[[tablet]])?;
                    }
                    old
                }
            };
            written.insert(tablet, current);
        }
        Ok(())
    })
}

/// Replace the owner of an existing tablet. A matching owner still takes a row lock.
/// An absent or unchanged mapping reports zero changed rows.
pub fn replace_tablet_owner(
    statement: &mut Statement<'_>,
    tablet: u64,
    table: u64,
) -> Result<bool> {
    let tablet = positive_catalog_id(tablet)?;
    if table == u64::MAX {
        return Err(Error::InvalidArgument);
    }
    let owner = FieldValue::Integer(table as i64);
    statement.retry_stale_write_once(|statement| {
        let Some(old) = TabletRow::find(&statement.reader(), tablet)? else {
            return Ok(false);
        };
        if old.owner == owner {
            statement.lock_integer_keys(LIVE_TABLETS, &[[tablet]])?;
            return Ok(false);
        }
        let layout = crate::tables::live_table_version(&statement.reader(), LIVE_TABLETS)?;
        let now = FieldValue::TimestampMicros(timestamp_micros()?);
        old.replace_owner(statement, layout, tablet, owner, now)?;
        Ok(true)
    })
}

/// Erase existing mapping keys under one storage statement.
/// Sort and deduplicate the keys so repeated or missing inputs do not produce writes.
pub fn delete_tablet_mappings(statement: &mut Statement<'_>, tablets: &[u64]) -> Result<()> {
    if tablets.is_empty() {
        return Err(Error::InvalidArgument);
    }
    let mut keys = Vec::new();
    keys.try_reserve_exact(tablets.len())
        .map_err(|_| Error::OutOfMemory)?;
    for &tablet in tablets {
        keys.push(positive_catalog_id(tablet)?);
    }
    keys.sort_unstable();
    keys.dedup();
    statement.retry_stale_write_once(|statement| {
        let layout = crate::tables::live_table_version(&statement.reader(), LIVE_TABLETS)?;
        for &tablet in &keys {
            if let Some(old) = TabletRow::find(&statement.reader(), tablet)? {
                statement.delete_tuple(LIVE_TABLETS, layout, old.fields(tablet))?;
            }
        }
        Ok(())
    })
}

/// Append the mapping of each tablet at the published schema version.
pub fn append_tablet_mapping_history(
    statement: &mut Statement<'_>,
    version: i64,
    rows: impl ExactSizeIterator<Item = TabletMapping>,
) -> Result<()> {
    let keys = rows.map(|row| {
        Ok((
            positive_catalog_id(row.tablet)?,
            positive_catalog_id(row.table)?,
        ))
    });
    append_tablet_history(statement, version, keys, false)
}

/// Record a deletion for each tablet at the published schema version.
pub fn append_tablet_tombstones(
    statement: &mut Statement<'_>,
    version: i64,
    tablets: &[u64],
) -> Result<()> {
    let rows = tablets
        .iter()
        .map(|&tablet| Ok((positive_catalog_id(tablet)?, -1)));
    append_tablet_history(statement, version, rows, true)
}

fn append_tablet_history(
    statement: &mut Statement<'_>,
    version: i64,
    rows: impl ExactSizeIterator<Item = Result<(i64, i64)>>,
    deleted: bool,
) -> Result<()> {
    use FieldValue::{Integer, TimestampMicros};
    if version <= 0 || rows.len() == 0 {
        return Err(Error::InvalidArgument);
    }
    statement.with_savepoint(|statement| {
        let layout = crate::tables::live_table_version(&statement.reader(), TABLET_HISTORY)?;
        let now = TimestampMicros(timestamp_micros()?);
        for row in rows {
            let (tablet, table) = row?;
            statement.insert_tuple(
                TABLET_HISTORY,
                layout,
                [
                    ("tablet_id", Integer(tablet)),
                    ("schema_version", Integer(version)),
                    ("table_id", Integer(table)),
                    ("is_deleted", Integer(i64::from(deleted))),
                    ("gmt_create", now),
                    ("gmt_modified", now),
                ],
            )?;
        }
        Ok(())
    })
}

/// One DDL journal record. Text fields retain the caller's bytes.
#[derive(Clone, Copy, Default)]
pub struct DdlOperation<'a> {
    pub version: i64,
    pub kind: i64,
    pub user: i64,
    pub database: i64,
    pub database_name: &'a [u8],
    pub column: i64,
    pub table: i64,
    pub table_name: &'a [u8],
    pub sql: &'a [u8],
}

pub fn timestamp_micros() -> Result<i64> {
    use std::time::{SystemTime, UNIX_EPOCH};
    let time = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|_| Error::Unexpected)?;
    i64::try_from(time.as_micros()).map_err(|_| Error::Unexpected)
}

/// Both versions belong to the same published catalog used to create the tablets.
#[derive(Clone, Copy)]
pub struct JournalLayout {
    pub data_version: i64,
    pub index_version: i64,
}

impl JournalLayout {
    pub(crate) fn read(statement: &ReadStatement<'_>) -> Result<Self> {
        Ok(Self {
            data_version: crate::tables::live_table_version(statement, CatalogTable::DdlOperations)?,
            index_version: crate::tables::live_table_version(
                statement,
                CatalogTable::DdlOperationsByType,
            )?,
        })
    }

    fn insert(
        self,
        statement: &mut crate::Statement<'_>,
        entry: DdlOperation<'_>,
        micros: i64,
    ) -> Result<()> {
        use crate::FieldValue::{Bytes, Integer, TimestampMicros};
        if entry.version < 0 || self.data_version <= 0 || self.index_version <= 0 {
            return Err(Error::InvalidArgument);
        }
        let operation = ("operation_type", Integer(entry.kind));
        let revision = ("schema_version", Integer(entry.version));
        statement.insert_tuple(
            CatalogTable::DdlOperations,
            self.data_version,
            [
                revision,
                ("user_id", Integer(entry.user)),
                ("database_id", Integer(entry.database)),
                ("database_name", Bytes(entry.database_name)),
                ("column_id", Integer(entry.column)),
                ("table_id", Integer(entry.table)),
                ("table_name", Bytes(entry.table_name)),
                operation,
                ("ddl_stmt_str", Bytes(entry.sql)),
                ("gmt_create", TimestampMicros(micros)),
                ("gmt_modified", TimestampMicros(micros)),
            ],
        )?;
        statement.insert_tuple(
            CatalogTable::DdlOperationsByType,
            self.index_version,
            [operation, revision],
        )
    }

    /// The runtime bootstrap caller rolls its surrounding catalog transaction
    /// back on any error, including a failure after the data tuple was written.
    pub(crate) fn append_in(
        self,
        statement: &mut crate::Statement<'_>,
        entry: DdlOperation<'_>,
    ) -> Result<()> {
        self.insert(statement, entry, timestamp_micros()?)
    }

    /// Commit one loader request atomically. The rows of each original SQL
    /// statement share their creation and modification timestamp.
    pub fn append_batch<'a>(
        self,
        rows: impl ExactSizeIterator<Item = DdlOperation<'a>>,
        rows_per_statement: usize,
    ) -> Result<()> {
        if rows.len() == 0 || rows_per_statement == 0 {
            return Err(Error::InvalidArgument);
        }
        write_transaction(|statement| {
            let mut time = 0;
            for (i, row) in rows.enumerate() {
                if i % rows_per_statement == 0 {
                    time = timestamp_micros()?;
                }
                self.insert(statement, row, time)?;
            }
            Ok(())
        })
    }
}

/// Append the operations of one DDL statement to the base table and its index.
/// Resolve both layouts inside the same statement that writes the records.
pub fn append_ddl_operations<'entry>(
    statement: &mut crate::Statement<'_>,
    rows: impl IntoIterator<Item = DdlOperation<'entry>>,
) -> Result<()> {
    let layout = JournalLayout::read(&statement.reader())?;
    let now = timestamp_micros()?;
    for row in rows {
        layout.insert(statement, row, now)?;
    }
    Ok(())
}

/// Publish the catalog version in the transaction that wrote its rows.
pub(crate) fn promote_ddl_epoch() -> Result<i64> {
    crate::write_transaction(|statement| {
        let cell = statement.lock_cell("__all_global_stat", 1, "ddl_epoch")?;
        let bytes = cell.value().ok_or(Error::NullValue)?;
        let current = std::str::from_utf8(bytes).map_err(|_| Error::InvalidData)?
            .parse::<i64>().map_err(|_| Error::InvalidData)?;
        if current < 0 {
            return Err(Error::InvalidData);
        }
        let promoted = current.checked_add(1).ok_or(Error::InvalidData)?;
        cell.replace(promoted.to_string().as_bytes())?;
        Ok(promoted)
    })
}

pub fn finish_catalog_change(statement: &mut Statement<'_>, revision: i64) -> Result<()> {
    const DDL_END: i64 = 1503;
    if revision <= 0 {
        return Err(Error::InvalidArgument);
    }
    let layout = JournalLayout::read(&statement.reader())?;
    layout.append_in(statement, DdlOperation {
        version: revision,
        kind: DDL_END,
        ..Default::default()
    })?;
    crate::checked(statement.engine.as_mut().register_catalog_change(revision))?;
    statement.advance_integer(GLOBAL_STAT, 1, NORMAL_SCHEMA_VERSION, revision)
}

pub struct MockParentRevision<'a> {
    pub id: u64,
    pub database: u64,
    pub name: &'a [u8],
    pub version: i64,
}

pub enum MockParentChange {
    Create,
    AdvanceVersion,
}

/// Publish the current mock parent and its history in the caller's transaction.
/// An absent current row during a version change produces no writes.
pub fn write_mock_parent(
    statement: &mut crate::Statement<'_>,
    parent: MockParentRevision<'_>,
    change: MockParentChange,
) -> Result<bool> {
    use crate::FieldValue::{Bytes, Integer, Null, TimestampMicros};
    let id = i64::try_from(parent.id).map_err(|_| Error::InvalidArgument)?;
    let database = i64::try_from(parent.database).map_err(|_| Error::InvalidArgument)?;
    if id <= 0 || parent.version <= 0 {
        return Err(Error::InvalidArgument);
    }
    let current = CatalogTable::MockForeignKeyParent;
    let history = CatalogTable::MockForeignKeyParentHistory;
    let key = ("mock_fk_parent_table_id", Integer(id));
    let revision = ("schema_version", Integer(parent.version));
    let database = ("database_id", Integer(database));
    let name = ("mock_fk_parent_table_name", Bytes(parent.name));
    let current_layout = crate::tables::live_table_version(&statement.reader(), current)?;
    match change {
        MockParentChange::Create => {
            let time = TimestampMicros(timestamp_micros()?);
            statement.insert_tuple(
                current,
                current_layout,
                [
                    key,
                    database,
                    name,
                    revision,
                    ("gmt_create", time),
                    ("gmt_modified", time),
                ],
            )?;
        }
        MockParentChange::AdvanceVersion => {
            let previous = statement.reader().get_key(
                current,
                PrimaryKey::Integer(id),
                &[
                    "schema_version",
                    "gmt_modified",
                    "gmt_create",
                    "database_id",
                    "mock_fk_parent_table_name",
                ],
                |row| {
                    Ok((
                        row.integer(0)?.ok_or(Error::NullValue)?,
                        row.timestamp_micros(1)?,
                        row.timestamp_micros(2)?,
                        row.integer(3)?,
                        row.bytes(4)?.map(<[u8]>::to_vec),
                    ))
                },
            )?;
            let Some((old_version, old_modified, created, current_database, current_name)) =
                previous
            else {
                return Ok(false);
            };
            let modified = TimestampMicros(timestamp_micros()?);
            let created = created.map_or(Null, TimestampMicros);
            let current_database = current_database.map_or(Null, Integer);
            let current_name = current_name.as_deref().map_or(Null, Bytes);
            statement.update_tuple(
                current,
                current_layout,
                [
                    (key.0, key.1, key.1),
                    (database.0, current_database, current_database),
                    (name.0, current_name, current_name),
                    (revision.0, Integer(old_version), revision.1),
                    ("gmt_create", created, created),
                    (
                        "gmt_modified",
                        old_modified.map_or(Null, TimestampMicros),
                        modified,
                    ),
                ],
            )?;
        }
    }
    let layout = crate::tables::live_table_version(&statement.reader(), history)?;
    let time = TimestampMicros(timestamp_micros()?);
    statement.insert_tuple(
        history,
        layout,
        [
            key,
            database,
            name,
            revision,
            ("is_deleted", Integer(0)),
            ("gmt_create", time),
            ("gmt_modified", time),
        ],
    )?;
    Ok(true)
}

pub fn record_bootstrap_completion(
    version: i64,
    data_version: i64,
    index_version: i64,
) -> Result<()> {
    const FINISH_BOOTSTRAP: i64 = 1507;
    let entry = DdlOperation {
        version,
        kind: FINISH_BOOTSTRAP,
        ..Default::default()
    };
    let layout = JournalLayout {
        data_version,
        index_version,
    };
    write_transaction(|statement| {
        layout.append_in(statement, entry)?;
        statement.advance_integer(GLOBAL_STAT, 1, NORMAL_SCHEMA_VERSION, version)
    })
}

/// Publish the baseline after the completed catalog has been refreshed.
pub fn advance_bootstrap_baseline(refreshed: i64) -> Result<()> {
    write_transaction(|statement| {
        statement.advance_integer(GLOBAL_STAT, 1, BASELINE_SCHEMA_VERSION, refreshed)
    })
}

/// Read and validate the durable baseline from the global catalog row.
pub fn read_baseline_schema_version() -> Result<i64> {
    crate::read_transaction(baseline_schema_version)
}

pub(crate) fn baseline_schema_version(statement: &ReadStatement<'_>) -> Result<i64> {
    const EMPTY_RESULT: i32 = -4165;
    let mut row_id = None;
    let mut baseline = None;
    statement.scan_text_prefix(
        CatalogTable::CoreCells,
        GLOBAL_STAT.as_bytes(),
        &["row_id", "column_name", "column_value"],
        |row| {
            let id = row.integer(0)?.ok_or(Error::InvalidData)?;
            if id <= 0 || row_id.replace(id).is_some_and(|previous| previous != id) {
                return Err(Error::Unexpected);
            }
            if row.text_equals(1, BASELINE_SCHEMA_VERSION.as_bytes())? {
                let version = bootstrap_integer(Some(row.bytes(2)?.ok_or(Error::NullValue)?))?;
                if baseline.replace(version).is_some() {
                    return Err(Error::InvalidData);
                }
            }
            Ok(())
        },
    )?;
    if row_id.is_none() {
        return Err(Error::Engine(EMPTY_RESULT));
    }
    let version = baseline.ok_or(Error::NullValue)?;
    if version < UNSET_BASELINE_SCHEMA_VERSION {
        Err(Error::Unexpected)
    } else {
        Ok(version)
    }
}

/// Resolve a missing cache entry without changing the shared cache on read failure.
pub fn resolve_cached_baseline(cached: i64) -> Result<i64> {
    if cached == UNSET_BASELINE_SCHEMA_VERSION {
        read_baseline_schema_version()
    } else {
        Ok(cached)
    }
}

/// Each version becomes durable before the following one is attempted.
pub fn publish_bootstrap_versions(core: i64, system: i64) -> Result<()> {
    for (name, version) in [
        ("core_schema_version", core),
        ("sys_schema_version", system),
        (NORMAL_SCHEMA_VERSION, system),
    ] {
        if version <= 0 {
            return Err(Error::InvalidArgument);
        }
        write_transaction(|statement| {
            statement.advance_integer(GLOBAL_STAT, 1, name, version)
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
    visit_schema_history(
        statement,
        CatalogTable::DatabaseHistory,
        &fields,
        version,
        ids,
        |id, version, row, newest| {
            let name = row.bytes(3)?.ok_or(Error::NullValue)?;
            if newest {
                visit(Database {
                    id,
                    version,
                    name,
                    recycled: row.integer(4)?.unwrap_or_default() != 0,
                })?;
            }
            Ok(())
        },
    )
}

pub struct User<'a> {
    pub id: u64,
    pub version: i64,
    pub name: &'a [u8],
    pub host: &'a [u8],
    pub kind: u64,
}

/// Read the identities published to the runtime schema cache.
pub fn visit_users(
    statement: &ReadStatement<'_>,
    version: i64,
    ids: Option<&[u64]>,
    mut visit: impl FnMut(User<'_>) -> Result<()>,
) -> Result<()> {
    let fields = [
        "user_id",
        "schema_version",
        "is_deleted",
        "user_name",
        "host",
        "type",
    ];
    visit_schema_history(
        statement,
        CatalogTable::UserHistory,
        &fields,
        version,
        ids,
        |id, version, row, newest| {
            let name = row.bytes(3)?.ok_or(Error::NullValue)?;
            let host = row.bytes(4)?.ok_or(Error::NullValue)?;
            let kind = row.integer(5)?.unwrap_or_default() as u64;
            if newest {
                visit(User {
                    id,
                    version,
                    name,
                    host,
                    kind,
                })?;
            }
            Ok(())
        },
    )
}

/// Authentication facts from one immutable revision, borrowed until the row visitor returns.
pub struct Credential<'a> {
    pub host: &'a [u8],
    pub verifier: &'a [u8],
    pub locked: bool,
    pub role: bool,
    pub tls_type: i64,
    pub cipher: &'a [u8],
    pub issuer: &'a [u8],
    pub subject: &'a [u8],
    pub changed_at: Option<i64>,
}

/// Look up exactly the revision selected for this account by the caller.
/// A missing revision can signal a stale binding. A selected tombstone is invalid.
pub fn with_credential<T>(
    statement: &ReadStatement<'_>,
    id: u64,
    version: i64,
    consume: impl FnOnce(Credential<'_>) -> T,
) -> Result<Option<T>> {
    let id = i64::try_from(id).map_err(|_| Error::InvalidArgument)?;
    if id == 0 || version <= 0 {
        return Err(Error::InvalidArgument);
    }
    let fields = [
        "is_deleted",
        "host",
        "passwd",
        "is_locked",
        "type",
        "ssl_type",
        "ssl_cipher",
        "x509_issuer",
        "x509_subject",
        "password_last_changed",
    ];
    statement.get_key(
        CatalogTable::UserHistory,
        PrimaryKey::IntegerPair(id, version),
        &fields,
        |row| {
            if row.integer(0)? != Some(0) {
                return Err(Error::Unexpected);
            }
            let bytes = |index| row.bytes(index)?.ok_or(Error::Unexpected);
            Ok(consume(Credential {
                host: bytes(1)?,
                verifier: bytes(2)?,
                locked: row.integer(3)?.ok_or(Error::Unexpected)? != 0,
                role: row.integer(4)? == Some(1),
                tls_type: row.integer(5)?.ok_or(Error::Unexpected)?,
                cipher: bytes(6)?,
                issuer: bytes(7)?,
                subject: bytes(8)?,
                changed_at: row.timestamp_micros(9)?,
            }))
        },
    )
}

// Each catalog projects its data after the three identity fields. Older matching
// revisions are decoded too, so a malformed row can follow a published prefix.
pub(super) fn visit_schema_history(
    statement: &ReadStatement<'_>,
    table: CatalogTable,
    fields: &[&str],
    version: i64,
    ids: Option<&[u64]>,
    mut consume: impl FnMut(u64, i64, ProjectedRow<'_>, bool) -> Result<()>,
) -> Result<()> {
    visit_schema_revisions(
        statement,
        table,
        fields,
        version,
        ids,
        |id, revision, row, deleted, newest| {
            if !deleted {
                consume(id, revision, row, newest)?;
            }
            Ok(())
        },
    )
}

pub(super) fn visit_schema_revisions(
    statement: &ReadStatement<'_>,
    table: CatalogTable,
    fields: &[&str],
    version: i64,
    ids: Option<&[u64]>,
    mut consume: impl FnMut(u64, i64, ProjectedRow<'_>, bool, bool) -> Result<()>,
) -> Result<()> {
    let mut previous = None;
    let mut scan = |prefix| {
        statement.scan_descending(table, prefix, fields, |row| {
            let revision = row.integer(1)?.ok_or(Error::NullValue)?;
            if revision > version {
                return Ok(());
            }
            let id = row.integer(0)?.ok_or(Error::NullValue)? as u64;
            let deleted = row.integer(2)?.ok_or(Error::NullValue)? != 0;
            let newest = previous.replace(id) != Some(id);
            consume(id, revision, row, deleted, newest)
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
