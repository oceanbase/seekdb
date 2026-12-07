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
    check_bootstrap_catalog_batch, prepare_next_transaction_id, write_core_history_cells,
    BootstrapRowGroup, BootstrapVariableRow, BuiltinColumnDefaults, BuiltinDefinition,
    BuiltinObjectKind, BuiltinValue, CatalogBootstrap, CellKind, CoreHistoryCell, NullableBytes,
    RuntimeCatalogStorage, RuntimeVariableInputs,
};
use crate::catalog::{publish_bootstrap_versions, retry_bootstrap_refresh, DdlOperation, JournalLayout};
use crate::{checked, CatalogTable, Error, FieldValue, Result, Statement};

const DELETION_FIELD: &str = "is_deleted";
const INITIAL_DELETION: i64 = 0;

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
    let mut definitions = Vec::new();
    checked(storage.as_mut().build_system_definitions(&mut definitions))?;
    assign_builtin_versions(&mut definitions)?;
    checked(
        storage
            .as_mut()
            .apply_system_definition_versions(&definitions),
    )?;
    checked(storage.as_mut().publish_system_definitions())?;

    // Tablet creation can overlap the physical writes to the core catalog.
    checked(storage.as_mut().start_system_tablets())?;
    load_system_definitions(storage.as_mut(), &definitions)?;
    checked(storage.as_mut().join_system_tablets())?;

    crate::catalog::reset_runtime_schema_status()?;
    checked(storage.as_mut().seed_runtime_catalog(&variables))?;
    let started = Instant::now();
    let timeout = Duration::from_micros(u64::try_from(timeout_us).map_err(|_| Error::InvalidArgument)?);
    retry_bootstrap_refresh(
        &mut storage,
        |storage| storage.system_catalog_refresh_active(),
        |storage| storage.as_mut().refresh_system_catalog_once(),
        |storage| checked(storage.as_mut().publish_system_catalog_refresh()),
        |interval| {
            let remaining = timeout.saturating_sub(started.elapsed());
            std::thread::sleep(interval.min(remaining));
            if started.elapsed() < timeout {
                Ok(())
            } else {
                Err(Error::Engine(-4012)) // OB_TIMEOUT
            }
        },
    )
}

/// Assign catalog versions in reverse construction order. A virtual index
/// must have an older version than its base, even when the index occurs last.
fn assign_builtin_versions(definitions: &mut [BuiltinDefinition]) -> Result<()> {
    const FIRST_RESERVED: i64 = 1 << 17;
    const VERSION_STEP: i64 = 8;

    let positions: HashMap<_, _> = definitions
        .iter()
        .enumerate()
        .map(|(position, definition)| (definition.id, position))
        .collect();
    if positions.len() != definitions.len() {
        return Err(Error::Unexpected);
    }
    let count = i64::try_from(definitions.len()).map_err(|_| Error::Unexpected)?;
    let mut version = count
        .checked_add(FIRST_RESERVED)
        .and_then(|last| last.checked_mul(VERSION_STEP))
        .ok_or(Error::Unexpected)?;
    for position in (0..definitions.len()).rev() {
        let base = definitions[position].virtual_index_base;
        if base != 0 {
            let base = *positions.get(&base).ok_or(Error::Unexpected)?;
            if definitions[base].version == 0 {
                definitions[base].version = version;
                version -= VERSION_STEP;
            }
        }
        if definitions[position].version == 0 {
            definitions[position].version = version;
            version -= VERSION_STEP;
        }
    }
    if version != FIRST_RESERVED * VERSION_STEP {
        return Err(Error::Unexpected);
    }
    Ok(())
}

fn load_system_definitions(
    mut storage: Pin<&mut CatalogBootstrap>,
    definitions: &[BuiltinDefinition],
) -> Result<()> {
    let mut default_facts = Vec::new();
    checked(storage.system_column_default_facts(&mut default_facts))?;
    let defaults = default_facts
        .into_iter()
        .map(|column| {
            Ok(BuiltinColumnDefaults {
                table: column.table,
                column: column.column,
                original: encode_catalog_value(column.original, CatalogEncoding::ColumnDefault)?,
                current: encode_catalog_value(column.current, CatalogEncoding::ColumnDefault)?,
            })
        })
        .collect::<Result<Vec<_>>>()?;
    let mut groups = Vec::new();
    checked(storage.as_mut().system_catalog_rows(&defaults, &mut groups))?;
    load_builtin_rows(storage.as_ref().get_ref(), definitions, &groups)
}

fn load_builtin_rows(
    storage: &CatalogBootstrap,
    definitions: &[BuiltinDefinition],
    groups: &[BootstrapRowGroup],
) -> Result<()> {
    use CatalogTable::{
        ColumnDefinitions, ColumnHistory, DdlOperations, DdlOperationsByType, TableDefinitions,
        TableHistory,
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
    let mut core_cells = Vec::new();
    for (table, name) in [
        (TableDefinitions, "__all_table_history"),
        (ColumnDefinitions, "__all_column_history"),
    ] {
        let group = groups_by_table
            .get(&(table as u64))
            .ok_or(Error::Unexpected)?;
        collect_core_history(storage, group, name, &objects, &mut core_cells)?;
    }
    for batch in core_cells.chunks(ROWS_PER_BATCH) {
        checked(check_bootstrap_catalog_batch())?;
        checked(write_core_history_cells(batch, ROWS_PER_STATEMENT as i64))?;
    }

    for batch in operations.chunks(ROWS_PER_BATCH) {
        checked(check_bootstrap_catalog_batch())?;
        journal.append_batch(batch.iter().copied(), ROWS_PER_STATEMENT)?;
    }

    let history_fields = [(DELETION_FIELD, FieldValue::Integer(INITIAL_DELETION)).into()];
    let mut selection = Vec::new();
    for (source, destination) in [
        (TableDefinitions, TableDefinitions),
        (TableDefinitions, TableHistory),
        (ColumnDefinitions, ColumnDefinitions),
        (ColumnDefinitions, ColumnHistory),
    ] {
        let group = groups_by_table
            .get(&(source as u64))
            .ok_or(Error::Unexpected)?;
        let history = source != destination;
        selection.clear();
        for (position, owner) in group.sources.iter().enumerate() {
            let object = objects.get(owner).ok_or(Error::Unexpected)?;
            if history || !object.core {
                selection.push(i64::try_from(position).map_err(|_| Error::Unexpected)?);
            }
        }
        let fields: &[_] = if history { &history_fields } else { &[] };
        for batch in selection.chunks(ROWS_PER_BATCH) {
            checked(check_bootstrap_catalog_batch())?;
            checked(storage.write_system_catalog_rows(
                source as u64,
                destination as u64,
                batch,
                fields,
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

fn collect_core_history(
    storage: &CatalogBootstrap,
    group: &BootstrapRowGroup,
    name: &'static str,
    objects: &HashMap<u64, &BuiltinDefinition>,
    cells: &mut Vec<CoreHistoryCell<'static>>,
) -> Result<()> {
    let mut row = 0;
    let mut fields = Vec::new();
    for (position, source) in group.sources.iter().enumerate() {
        if !objects
            .get(source)
            .is_some_and(|definition| definition.core)
        {
            continue;
        }
        checked(storage.system_definition_fields(
            group.table,
            i64::try_from(position).map_err(|_| Error::Unexpected)?,
            &mut fields,
        ))?;
        row += 1;
        for field in fields.drain(..) {
            let value = encode_catalog_value(field.value, CatalogEncoding::CoreCell)?;
            cells.push(CoreHistoryCell {
                table: name,
                row,
                column: field.name,
                value,
            });
        }
        cells.push(CoreHistoryCell {
            table: name,
            row,
            column: DELETION_FIELD.to_owned(),
            value: NullableBytes {
                present: true,
                value: INITIAL_DELETION.to_string().into_bytes(),
            },
        });
    }
    Ok(())
}

enum CatalogEncoding {
    ColumnDefault,
    CoreCell,
}

fn encode_catalog_value(value: BuiltinValue, encoding: CatalogEncoding) -> Result<NullableBytes> {
    let bytes = match (value.kind, encoding) {
        (CellKind::Null, _) => Vec::new(),
        (CellKind::Bytes, _) => value.bytes,
        (CellKind::Integer, _) => value.integer.to_string().into_bytes(),
        (CellKind::Unsigned, _) => value.unsigned_value.to_string().into_bytes(),
        (CellKind::Extended, CatalogEncoding::ColumnDefault) => b"CURRENT_TIMESTAMP".to_vec(),
        (CellKind::Extended, CatalogEncoding::CoreCell) => b"now(6)".to_vec(),
        (CellKind::Timestamp, CatalogEncoding::CoreCell) => {
            format!("usec_to_time({})", value.integer).into_bytes()
        }
        _ => return Err(Error::Unsupported),
    };
    Ok(NullableBytes {
        present: value.kind != CellKind::Null,
        value: bytes,
    })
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_payloads_preserve_empty_bytes_and_the_current_timestamp_marker() {
        let encode = |kind, bytes: &[u8]| {
            encode_catalog_value(
                BuiltinValue {
                    kind,
                    integer: -32,
                    unsigned_value: u64::MAX,
                    bytes: bytes.to_vec(),
                },
                CatalogEncoding::ColumnDefault,
            )
            .map(|value| value.present.then_some(value.value))
        };
        assert_eq!(encode(CellKind::Null, b""), Ok(None));
        assert_eq!(encode(CellKind::Bytes, b""), Ok(Some(vec![])));
        assert_eq!(encode(CellKind::Bytes, b"'\0'"), Ok(Some(b"'\0'".to_vec())));
        assert_eq!(encode(CellKind::Integer, b""), Ok(Some(b"-32".to_vec())));
        assert_eq!(
            encode(CellKind::Unsigned, b""),
            Ok(Some(b"18446744073709551615".to_vec()))
        );
        assert_eq!(
            encode(CellKind::Extended, b""),
            Ok(Some(b"CURRENT_TIMESTAMP".to_vec()))
        );
        assert_eq!(encode(CellKind::Timestamp, b""), Err(Error::Unsupported));
    }

    fn definition(id: u64, virtual_index_base: u64) -> BuiltinDefinition {
        BuiltinDefinition {
            id,
            version: 0,
            database: 1,
            virtual_index_base,
            kind: BuiltinObjectKind::Table,
            core: false,
            system: true,
        }
    }

    #[test]
    fn virtual_indexes_share_one_newer_base_version() {
        let mut definitions = [
            definition(1, 0),
            definition(2, 1),
            definition(3, 1),
            definition(4, 0),
        ];
        assert_eq!(assign_builtin_versions(&mut definitions), Ok(()));
        assert_eq!(
            definitions.map(|object| object.version),
            [1_048_600, 1_048_584, 1_048_592, 1_048_608]
        );
    }

    #[test]
    fn rejects_duplicate_ids_and_missing_virtual_bases() {
        assert_eq!(
            assign_builtin_versions(&mut [definition(1, 0), definition(1, 0)]),
            Err(Error::Unexpected)
        );
        assert_eq!(
            assign_builtin_versions(&mut [definition(1, 2)]),
            Err(Error::Unexpected)
        );
    }
}
