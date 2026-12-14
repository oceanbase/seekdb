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

use crate::read::Revision;
use crate::{partitions, relations};
use crate::{CatalogTable, Error, PrimaryKey, ProjectedRow, ReadStatement, Result};

/// A live catalog definition and its live columns at one catalog cutoff.
pub struct Layout {
    pub table: Table,
    pub columns: Vec<Column>,
}

pub struct HistoricalLayout {
    /// A missing definition denotes the table's selected tombstone.
    pub table: Option<Table>,
    pub columns: Vec<Column>,
}

pub struct ObjectCatalog {
    pub layout: HistoricalLayout,
    pub topology: Option<partitions::Topology>,
    pub foreign_keys: Vec<relations::ForeignKey>,
    pub constraints: Vec<relations::Constraint>,
    pub triggers: Vec<u64>,
}

pub struct CatalogBatch {
    pub layouts: Vec<Layout>,
    pub topologies: Vec<partitions::Topology>,
    pub constraints: Vec<(u64, Vec<relations::Constraint>)>,
}

pub(crate) enum Preloaded<P> {
    Missing,
    Unpartitioned,
    Partitioned(P),
}

pub(crate) struct Reload<P> {
    pub read_layouts: bool,
    pub owners: Vec<u64>,
    pub partitions: Vec<P>,
}

pub(crate) fn select_reload<P>(
    ids: &[u64],
    bootstrap: bool,
    mut preloaded: impl FnMut(u64) -> Preloaded<P>,
) -> Result<Reload<P>> {
    let mut reload = Reload {
        read_layouts: !bootstrap,
        owners: Vec::new(),
        partitions: Vec::new(),
    };
    // Schema-fetch dependencies, including their indexes and LOB tables,
    // are all inside the reserved inner-table ID interval.
    const FIRST_NON_INNER_TABLE_ID: u64 = 200_000;
    for &id in ids {
        if (1..FIRST_NON_INNER_TABLE_ID).contains(&id) {
            continue;
        }
        let layout = if bootstrap { preloaded(id) } else { Preloaded::Unpartitioned };
        if matches!(layout, Preloaded::Missing) {
            continue;
        }
        reload.owners.try_reserve(1).map_err(|_| Error::OutOfMemory)?;
        reload.owners.push(id);
        if let Preloaded::Partitioned(partition) = layout {
            reload.partitions.try_reserve(1).map_err(|_| Error::OutOfMemory)?;
            reload.partitions.push(partition);
        }
    }
    Ok(reload)
}

#[cfg(test)]
mod reload_tests {
    use super::*;

    #[test]
    fn reload_reads_preloaded_relations_only_during_bootstrap() {
        let ids = [1, 1_000, 50_001, 102_000, 199_999, 200_000, 200_001, 200_002];
        let ordinary = select_reload::<u64>(&ids, false, |_| panic!("ordinary reload reads layouts")).unwrap();
        assert!(ordinary.read_layouts);
        assert_eq!(ordinary.owners, [200_000, 200_001, 200_002]);
        assert!(ordinary.partitions.is_empty());

        let mut looked_up = Vec::new();
        let bootstrap = select_reload(&ids, true, |id| {
            looked_up.push(id);
            match id {
                200_000 => Preloaded::Unpartitioned,
                200_001 => Preloaded::Partitioned(id),
                _ => Preloaded::Missing,
            }
        })
        .unwrap();
        assert!(!bootstrap.read_layouts);
        assert_eq!(looked_up, [200_000, 200_001, 200_002]);
        assert_eq!(bootstrap.owners, [200_000, 200_001]);
        assert_eq!(bootstrap.partitions, [200_001]);
    }
}

/// Read one publication batch at the same physical snapshot. During bootstrap
/// layouts are supplied by the caller and only their dependent rows are read.
pub fn read_batch(
    statement: &ReadStatement<'_>,
    cutoff: i64,
    ids: &[u64],
    relation_owners: &[u64],
    preloaded: &[partitions::Table],
) -> Result<CatalogBatch> {
    let layouts = read_layouts(statement, cutoff, ids)?;
    let mut partitioned = preloaded.to_vec();
    let mut owners = relation_owners.to_vec();
    owners.sort_unstable();
    owners.dedup();
    for layout in &layouts {
        let table = &layout.table;
        // View table kinds never have physical partitions.
        const SYSTEM_VIEW: i64 = 1;
        const USER_VIEW: i64 = 4;
        if owners.binary_search(&table.table_id).is_ok()
            && !matches!(table.table_type, SYSTEM_VIEW | USER_VIEW)
            && matches!(table.part_level, 1 | 2)
        {
            if let Some(spec) = partition_spec(table)? {
                partitioned.push(spec);
            }
        }
    }
    let topologies = partitions::read_topologies(statement, cutoff, &partitioned)?;
    let mut constraints = Vec::new();
    for id in owners.into_iter().rev() {
        if ids.is_empty()
            || layouts
                .binary_search_by(|layout| id.cmp(&layout.table.table_id))
                .is_ok()
        {
            let rows = relations::batch_constraints(statement, id, cutoff)?;
            if !rows.is_empty() {
                constraints.push((id, rows));
            }
        }
    }
    Ok(CatalogBatch {
        layouts,
        topologies,
        constraints,
    })
}

/// Assemble a single catalog object from the caller's statement snapshot.
/// Bootstrap dependency tables load only their table and column definitions.
pub fn read_object(
    statement: &ReadStatement<'_>,
    id: u64,
    cutoff: i64,
    dependency_table: bool,
) -> Result<ObjectCatalog> {
    if cutoff <= 0 {
        return Err(Error::InvalidArgument);
    }
    let layout = historical_layout(statement, id, cutoff)?.ok_or(Error::SchemaHistoryEmpty)?;
    let mut object = ObjectCatalog {
        layout,
        topology: None,
        foreign_keys: Vec::new(),
        constraints: Vec::new(),
        triggers: Vec::new(),
    };
    if dependency_table {
        return Ok(object);
    }
    let table = object.layout.table.as_ref().ok_or(Error::InvalidArgument)?;
    object.topology = read_topology(statement, cutoff, table)?;
    object.foreign_keys = relations::foreign_keys(statement, id, cutoff)?;
    object.constraints = relations::constraints(statement, id, cutoff)?;
    relations::Relation::Trigger.visit_live(statement, id, cutoff, |trigger| {
        object
            .triggers
            .try_reserve(1)
            .map_err(|_| Error::OutOfMemory)?;
        object.triggers.push(trigger);
        Ok(())
    })?;
    Ok(object)
}

/// Read the current history revision for a DDL statement. DDL loads the table
/// layout, partitions and CHECK constraints before publishing dependent changes.
pub fn read_ddl_object(
    statement: &ReadStatement<'_>,
    id: u64,
    dependency_table: bool,
    include_constraints: bool,
) -> Result<ObjectCatalog> {
    const LATEST_HISTORY: i64 = i64::MAX - 1;
    let Layout { table, columns } = read_layouts(statement, LATEST_HISTORY, &[id])?
        .pop()
        .ok_or(Error::TableNotExist)?;
    let topology = if dependency_table {
        None
    } else {
        read_topology(statement, LATEST_HISTORY, &table)?
    };
    let constraints = if include_constraints && !dependency_table {
        relations::constraints(statement, id, LATEST_HISTORY)?
    } else {
        Vec::new()
    };
    Ok(ObjectCatalog {
        layout: HistoricalLayout {
            table: Some(table),
            columns,
        },
        topology,
        foreign_keys: Vec::new(),
        constraints,
        triggers: Vec::new(),
    })
}

fn read_topology(
    statement: &ReadStatement<'_>,
    cutoff: i64,
    table: &Table,
) -> Result<Option<partitions::Topology>> {
    if table.truncate_version > cutoff {
        return Err(Error::Unexpected);
    }
    partition_spec(table)?
        .map(|table| partitions::historical_topology(statement, cutoff, table))
        .transpose()
}

fn partition_spec(table: &Table) -> Result<Option<partitions::Table>> {
    let layout = match table.part_level {
        0 => return Ok(None),
        1 => partitions::Layout::Partitioned,
        2 => partitions::Layout::Subpartitioned {
            template: table.sub_part_template_flags > 0,
        },
        _ => return Err(Error::InvalidArgument),
    };
    Ok(Some(partitions::Table {
        id: table.table_id,
        truncate_version: table.truncate_version,
        layout,
    }))
}

macro_rules! layout_record {
    ($name:ident { $($field:ident: $type:ty = $read:ident $(($fallback:expr))?,)* }) => {
        pub struct $name {
            $(pub $field: $type,)*
        }

        impl $name {
            const FIELDS: &'static [&'static str] = &[$(stringify!($field),)* "is_deleted"];

            fn decode(row: &ProjectedRow<'_>) -> Result<Self> {
                let mut index = 0..Self::FIELDS.len();
                Ok(Self {
                    $($field: $read(row, index.next().ok_or(Error::Unexpected)? $(, $fallback)?)?,)*
                })
            }
        }
    };
}
fn required_integer(row: &ProjectedRow<'_>, index: usize) -> Result<i64> {
    row.integer(index)?.ok_or(Error::NullValue)
}
fn integer_or(row: &ProjectedRow<'_>, index: usize, default: i64) -> Result<i64> {
    Ok(row.integer(index)?.unwrap_or(default))
}
fn required_id(row: &ProjectedRow<'_>, index: usize) -> Result<u64> {
    Ok(required_integer(row, index)? as u64)
}
fn id_or(row: &ProjectedRow<'_>, index: usize, default: i64) -> Result<u64> {
    Ok(integer_or(row, index, default)? as u64)
}
fn unsigned_or(row: &ProjectedRow<'_>, index: usize, default: u64) -> Result<u64> {
    Ok(row.unsigned(index)?.unwrap_or(default))
}
fn required_bool(row: &ProjectedRow<'_>, index: usize) -> Result<bool> {
    Ok(required_integer(row, index)? != 0)
}
fn bool_or(row: &ProjectedRow<'_>, index: usize, default: i64) -> Result<bool> {
    Ok(integer_or(row, index, default)? != 0)
}
fn required_bytes(row: &ProjectedRow<'_>, index: usize) -> Result<Vec<u8>> {
    Ok(row.bytes(index)?.ok_or(Error::NullValue)?.to_vec())
}
fn bytes_or(row: &ProjectedRow<'_>, index: usize, default: &[u8]) -> Result<Vec<u8>> {
    Ok(row.bytes(index)?.unwrap_or(default).to_vec())
}
fn optional_integer(row: &ProjectedRow<'_>, index: usize) -> Result<Option<i64>> {
    row.integer(index)
}
fn optional_bytes(row: &ProjectedRow<'_>, index: usize) -> Result<Option<Vec<u8>>> {
    Ok(row.bytes(index)?.map(<[u8]>::to_vec))
}

layout_record!(Table {
    table_id: u64 = required_id,
    schema_version: i64 = required_integer,
    database_id: u64 = required_id,
    table_type: i64 = required_integer,
    index_type: i64 = required_integer,
    index_using_type: i64 = required_integer,
    load_type: i64 = required_integer,
    def_type: i64 = required_integer,
    rowkey_column_num: i64 = required_integer,
    index_column_num: i64 = required_integer,
    autoinc_column_id: u64 = required_id,
    auto_increment: u64 = unsigned_or(1),
    read_only: bool = required_bool,
    rowkey_split_pos: i64 = required_integer,
    max_used_column_id: i64 = required_integer,
    part_level: i64 = required_integer,
    block_size: i64 = required_integer,
    progressive_merge_num: i64 = integer_or(0),
    table_name: Vec<u8> = required_bytes,
    compress_func_name: Vec<u8> = required_bytes,
    collation_type: i64 = required_integer,
    data_table_id: u64 = required_id,
    index_status: i64 = required_integer,
    partition_status: i64 = integer_or(0),
    partition_schema_version: i64 = integer_or(0),
    comment: Vec<u8> = required_bytes,
    parser_name: Vec<u8> = bytes_or(b""),
    parser_properties: Vec<u8> = bytes_or(b""),
    tablet_size: i64 = integer_or(134_217_728),
    pctfree: i64 = integer_or(10),
    view_definition: Vec<u8> = bytes_or(b""),
    view_check_option: i64 = integer_or(0),
    view_is_updatable: bool = bool_or(0),
    index_attributes_set: u64 = id_or(0),
    session_id: u64 = id_or(0),
    pk_comment: Vec<u8> = bytes_or(b""),
    row_store_type: Vec<u8> = bytes_or(b"encoding_row_store"),
    store_format: Vec<u8> = bytes_or(b""),
    progressive_merge_round: i64 = integer_or(0),
    table_mode: i64 = integer_or(0),
    part_func_type: i64 = required_integer,
    part_num: i64 = required_integer,
    part_func_expr: Vec<u8> = required_bytes,
    sub_part_func_type: i64 = required_integer,
    sub_part_num: i64 = required_integer,
    sub_part_func_expr: Vec<u8> = required_bytes,
    sub_part_template_flags: i64 = integer_or(1),
    dop: i64 = integer_or(1),
    character_set_client: i64 = integer_or(0),
    collation_connection: i64 = integer_or(0),
    association_table_id: u64 = id_or(-1),
    define_user_id: u64 = id_or(-1),
    max_dependency_version: i64 = integer_or(-1),
    tablet_id: u64 = id_or(0),
    table_flags: u64 = id_or(0),
    object_status: i64 = integer_or(1),
    truncate_version: i64 = integer_or(-1),
    name_generated_type: i64 = integer_or(0),
    lob_inrow_threshold: i64 = integer_or(4096),
    auto_increment_cache_size: i64 = integer_or(0),
    micro_index_clustered: bool = bool_or(0),
    index_params: Vec<u8> = bytes_or(b""),
    semistruct_encoding_type: i64 = integer_or(0),
});

layout_record!(Column {
    table_id: u64 = required_id,
    column_id: u64 = required_id,
    schema_version: i64 = integer_or(0),
    rowkey_position: i64 = required_integer,
    index_position: i64 = required_integer,
    partition_key_position: i64 = required_integer,
    data_type: i64 = required_integer,
    data_length: Option<i64> = optional_integer,
    data_precision: i64 = required_integer,
    data_scale: Option<i64> = optional_integer,
    zero_fill: i64 = required_integer,
    nullable: i64 = required_integer,
    autoincrement: i64 = required_integer,
    is_hidden: i64 = required_integer,
    on_update_current_timestamp: i64 = required_integer,
    collation_type: i64 = required_integer,
    order_in_rowkey: i64 = required_integer,
    column_name: Vec<u8> = required_bytes,
    comment: Vec<u8> = required_bytes,
    column_flags: i64 = integer_or(0),
    prev_column_id: u64 = id_or(-1),
    srs_id: u64 = id_or(-32),
    udt_set_id: i64 = integer_or(0),
    sub_data_type: i64 = integer_or(0),
    skip_index_attr: u64 = id_or(0),
    lob_chunk_size: i64 = integer_or(262_144),
    orig_default_value: Option<Vec<u8>> = optional_bytes,
    cur_default_value: Option<Vec<u8>> = optional_bytes,
    orig_default_value_v2: Option<Vec<u8>> = optional_bytes,
    cur_default_value_v2: Option<Vec<u8>> = optional_bytes,
    extended_type_info: Option<Vec<u8>> = optional_bytes,
    local_session_vars: Option<Vec<u8>> = optional_bytes,
});

/// Select live definitions using the supplied statement. A caller with an open
/// transaction can supply its own read capability and see its uncommitted writes.
pub fn read_layouts(
    statement: &ReadStatement<'_>,
    cutoff: i64,
    ids: &[u64],
) -> Result<Vec<Layout>> {
    if cutoff <= 0 {
        return Err(Error::InvalidArgument);
    }
    let current = cutoff == i64::MAX;
    let mut keys = ids.to_vec();
    keys.sort_unstable();
    keys.dedup();
    let mut layouts = Vec::with_capacity(keys.len());
    for id in keys.into_iter().rev() {
        let Ok(key) = i64::try_from(id) else { continue };
        let table = if current {
            statement.get_key(
                CatalogTable::TableDefinitions,
                PrimaryKey::Integer(key),
                live_fields(Table::FIELDS),
                |row| Table::decode(&row),
            )?
        } else {
            historical_definition(statement, key, cutoff)?.flatten()
        };
        if let Some(table) = table {
            layouts.push(Layout {
                table: normalize(table),
                columns: Vec::new(),
            });
        }
    }
    // Preserve catalog scan order for column validation. The table array remains in
    // descending identity order as expected by the caller's publication code.
    for layout in layouts.iter_mut().rev() {
        layout.columns = read_columns(statement, layout.table.table_id as i64, cutoff, current)?;
    }
    Ok(layouts)
}

/// A single-object lookup always reads history, including at the greatest
/// cutoff. An absent revision and a visible tombstone have distinct meaning.
pub fn historical_layout(
    statement: &ReadStatement<'_>,
    id: u64,
    cutoff: i64,
) -> Result<Option<HistoricalLayout>> {
    let Ok(key) = i64::try_from(id) else {
        return Ok(None);
    };
    historical_definition(statement, key, cutoff)?
        .map(|table| {
            Ok(HistoricalLayout {
                table: table.map(normalize),
                columns: read_columns(statement, key, cutoff, false)?,
            })
        })
        .transpose()
}

fn historical_definition(
    statement: &ReadStatement<'_>,
    key: i64,
    cutoff: i64,
) -> Result<Option<Option<Table>>> {
    crate::tables::find_table_revision(statement, key, cutoff, Table::FIELDS, |row| {
        if required_integer(&row, deleted_field(Table::FIELDS))? != 0 {
            Ok(None)
        } else {
            Table::decode(&row).map(Some)
        }
    })
}

fn normalize(mut table: Table) -> Table {
    if table.block_size <= 0 {
        table.block_size = 16 * 1024;
    }
    if table.part_level != 2 || table.sub_part_template_flags <= 0 {
        table.sub_part_num = 0;
    }
    table
}

fn read_columns(
    statement: &ReadStatement<'_>,
    key: i64,
    cutoff: i64,
    current: bool,
) -> Result<Vec<Column>> {
    let (source, fields) = if current {
        (CatalogTable::ColumnDefinitions, live_fields(Column::FIELDS))
    } else {
        (CatalogTable::ColumnHistory, Column::FIELDS)
    };
    statement.collect_latest_per_key(source, key, fields, |row| {
        if !current && required_integer(&row, 2)? > cutoff {
            return Ok(None);
        }
        let key = required_id(&row, 1)?;
        let value = if !current && required_integer(&row, deleted_field(fields))? != 0 {
            None
        } else {
            Some(Column::decode(&row)?)
        };
        Ok(Some(Revision { key, value }))
    })
}

fn deleted_field(fields: &[&str]) -> usize {
    fields.len() - 1
}

fn live_fields(fields: &'static [&'static str]) -> &'static [&'static str] {
    &fields[..deleted_field(fields)]
}
