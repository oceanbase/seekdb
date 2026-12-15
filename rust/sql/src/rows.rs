// Copyright (c) 2025 OceanBase.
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

use std::collections::BTreeMap;
use std::num::NonZeroU64;
use std::ops::{
    Bound::{Included, Unbounded},
    RangeInclusive,
};

use catalog_metadata::column_history::{ColumnDefinition, ColumnKind};
use catalog_metadata::integer_defaults::{decode_integer, IntegerDefault};
use catalog_metadata::{Column, ColumnType, ColumnVisibility, FulltextIndex};
use executor::{
    CandidateLookup, Cursor, FulltextSource, PartitionReader, AnnReader, FulltextReader, IndexReader, PartitionedReader, ReadTypes, ScanBounds, ScanReader, StatementWriter,
};
use fulltext::{
    bm25::{CorpusStats, DocumentCount},
    ranker::{DocId, Error as RankError, Posting, Source, Start},
};
use executor::plan::{AnnSearch, FulltextSearch};
use row_data::{ColumnDesc, OwnedRow, Row, RowLayout, Value};
use crate::{ColumnDefault, ReadCatalog, ReadTable, TableReference, WriteColumn, WriteTable};
use sql_types::{column::ScalarType, CollationCoercibility, IntegerType, LobKind, SqlType, TextType};
use engine::TabletScan;
use engine::{ScanRange, Snapshot, TabletId, Transaction};

use crate::session::QueryError;
use crate::row_store::heap::{IndexKeys, PinnedRows, RowWrite};
use crate::RowStore as Instance;

mod partition;
mod index;
pub(crate) mod record;
pub(crate) use index::{find_index, index_attributes, IndexPlan};

pub(crate) struct TableLayout {
    layout: RowLayout,
    columns: Vec<Column>,
    defaults: Vec<Option<Value>>,
    primary_key: Option<u64>,
}

impl TableLayout {
    pub(crate) fn checks(&self, table: &crate::ddl::CreateTable<'_>) -> Result<Vec<crate::ddl::CheckConstraint>, QueryError> {
        table.bind_checks(&self.columns).map_err(QueryError::plan)
    }

    pub(crate) fn default(&self, slot: usize) -> Option<&Value> {
        self.defaults.get(slot)?.as_ref()
    }

    pub(crate) fn text_type(&self, slot: usize) -> Option<TextType> {
        match self.layout.column(slot)?.ty {
            SqlType::Varchar(ty) | SqlType::Char(ty) => Some(ty.text),
            SqlType::Text(ty) => Some(ty.text),
            _ => None,
        }
    }
}

#[derive(Clone)]
pub(crate) struct Table {
    versioned: Option<crate::Table>,
    records: Vec<record::Record>,
    name: String,
    checks: Vec<crate::ddl::CheckConstraint>,
    routing: Option<partition::Routing>,
    partitions: Vec<Partition>,
    hash_slot: Option<usize>,
    revision: NonZeroU64,
    layout: RowLayout,
    columns: Vec<Column>,
    defaults: Vec<Option<Value>>,
    primary_key: Option<u64>,
}

#[derive(Clone)]
struct Partition {
    child: Option<ChildPartition>,
    target: engine::WriteTarget,
    indexes: Vec<native_catalog::relation::Index>,
    plans: Vec<IndexPlan>,
}

fn row_detail(row: &[Value]) -> String {
    let fields = row.iter().map(|field| match field {
        Value::Null => "null".to_owned(),
        Value::Signed(n) => n.to_string(),
        Value::Text(bytes, _) | Value::Binary(bytes) => String::from_utf8_lossy(bytes).into_owned(),
        _ => format!("{field:?}"),
    }).collect::<Vec<_>>().join(", ");
    format!("Failing row contains ({fields}).")
}

#[derive(Clone)]
struct ChildPartition {
    name: String,
    required: Vec<bool>,
    checks: Vec<crate::ddl::CheckConstraint>,
}

impl Table {
    fn standard_storage(&self) -> Option<&crate::Table> {
        self.versioned.as_ref().filter(|v| v.indexes().iter().all(|index| index.column != 0))
    }

    pub(crate) fn identity(&self) -> (TabletId, u64) {
        (self.partitions[0].target.tablet, self.revision.get())
    }

    pub(crate) fn max_primary_key(&self) -> Option<u64> {
        self.primary_key?;
        match self.layout.column(0)?.ty {
            SqlType::Integer(IntegerType::Signed(width)) => Some(width.unsigned_max() >> 1),
            _ => None,
        }
    }

    pub(crate) fn layout_for(
        columns: Vec<ColumnDefinition>,
    ) -> Result<TableLayout, QueryError> {
        let primary_key = columns.first().and_then(|first| (first.key_position == 1).then_some(first.storage.id));
        if columns.iter().skip(1).any(|column| column.key_position != 0) {
            return Err(QueryError::Unsupported);
        }
        let mut typed = Vec::new();
        let mut metadata = Vec::new();
        let mut defaults = Vec::new();
        for c in columns {
            if c.generated
                || !c.visible
                || c.storage.autoincrement
                || c.storage.descending
                || c.storage.current_default_is_expression
            {
                return Err(QueryError::Unsupported);
            }
            let (scalar, collation, chars) = match c.data_type {
                ColumnKind::Signed(width) => {
                    (ScalarType::Integer(IntegerType::Signed(width)), 63, false)
                }
                ColumnKind::Date if c.key_position == 0 => (ScalarType::Date, 63, false),
                ColumnKind::MysqlDateTime if c.key_position == 0 => (ScalarType::MysqlDateTime, 63, false),
                ColumnKind::Domain(kind) if c.key_position == 0 => (ScalarType::Domain(kind), 46, false),
                ColumnKind::Floating(width) if c.key_position == 0 => {
                    let scalar = match width {
                        sql_types::FloatingWidth::Single => ScalarType::Float32,
                        sql_types::FloatingWidth::Double => ScalarType::Float64,
                    };
                    (scalar, 63, false)
                }
                ColumnKind::Utf8mb4 if c.key_position == 0 => (ScalarType::Varchar, 45, true),
                ColumnKind::Utf8mb4Char if c.key_position == 0 => (ScalarType::Character, 45, true),
                ColumnKind::Varbinary if c.key_position == 0 => (ScalarType::Varchar, 63, false),
                ColumnKind::Text(kind) if c.key_position == 0 => (lob_scalar(kind), 45, false),
                ColumnKind::Blob(kind) if c.key_position == 0 => (lob_scalar(kind), 63, false),
                _ => return Err(QueryError::Unsupported),
            };
            let nullable = c.nullable && c.key_position == 0;
            let ty = ColumnType {
                scalar,
                nullable,
                precision: c.storage.precision,
                scale: c.storage.scale,
                length: i32::try_from(c.size).map_err(|_| QueryError::Unsupported)?,
                length_in_characters: chars,
                collation,
            };
            let sql_type = ty
                .sql_type(CollationCoercibility::Implicit)
                .ok_or(QueryError::Unsupported)?;
            typed.push(ColumnDesc { ty: sql_type, nullable });
            let default = if c.storage.has_current_default {
                let raw = &c.storage.current_default;
                let value = match sql_type {
                    SqlType::Domain(kind @ sql_types::DomainType::Boolean) =>
                        Value::Text(raw.as_slice().into(), kind.text_type()),
                    SqlType::Floating(ty) => {
                        let text = std::str::from_utf8(raw).map_err(|_| QueryError::InvalidRow)?;
                        match ty.width {
                            sql_types::FloatingWidth::Single => Value::Float32(text.parse().map_err(|_| QueryError::InvalidRow)?),
                            sql_types::FloatingWidth::Double => Value::Float64(text.parse().map_err(|_| QueryError::InvalidRow)?),
                        }
                    }
                    SqlType::Integer(kind) => match decode_integer(kind, raw) {
                        Ok(IntegerDefault::Signed(value)) => Value::Signed(value),
                        _ => return Err(QueryError::Unsupported),
                    },
                    SqlType::Varchar(ty) | SqlType::Char(ty) if std::str::from_utf8(raw).is_ok() => {
                        Value::Text(raw.as_slice().into(), ty.text)
                    }
                    _ => return Err(QueryError::Unsupported),
                };
                Some(value)
            } else {
                None
            };
            defaults.push(default);
            metadata.push(Column {
                id: c.storage.id,
                name: c.name,
                visibility: ColumnVisibility::Visible,
                not_null_for_read: !nullable,
                auto_increment: false,
                generated: false,
                ty,
            });
        }
        Ok(TableLayout {
            layout: RowLayout::new(typed),
            columns: metadata,
            defaults,
            primary_key,
        })
    }

    pub(crate) fn revision(&self) -> std::num::NonZeroU64 {
        self.revision
    }

    fn partition_for(&self, row: &[Value]) -> Result<usize, QueryError> {
        let ordinal = if let Some(routing) = &self.routing {
            self.destination(routing, row)?
        } else {
            self.hash_destination(row)?
        };
        let child = self.partitions[ordinal].child.as_ref();
        for (slot, (column, value)) in self.columns.iter().zip(row).enumerate() {
            if matches!(value, Value::Null) && (column.not_null_for_read || child.is_some_and(|child| child.required[slot])) {
                let relation = child.map_or(&self.name, |child| &child.name);
                let name = String::from_utf8_lossy(&column.name);
                return Err(QueryError::semantic("23502", format!("null value in column {name:?} of relation {relation:?} violates not-null constraint"))
                    .detailed(row_detail(row)));
            }
        }
        for check in self.checks.iter().chain(child.into_iter().flat_map(|part| &part.checks)) {
            if !check.accepts(row)? {
                let relation = child.map_or(&self.name, |child| &child.name);
                return Err(QueryError::semantic("23514", format!(
                    "new row for relation {relation:?} violates check constraint {:?}", check.name
                )).detailed(row_detail(row)));
            }
        }
        Ok(ordinal)
    }

    fn hash_destination(&self, row: &[Value]) -> Result<usize, QueryError> {
        let Some(slot) = self.hash_slot else { return Ok(0) };
        match row.get(slot) {
            Some(Value::Signed(value)) => Ok(self.hash_partition(*value)),
            Some(Value::Null) => Ok(0),
            _ => Err(QueryError::InvalidRow),
        }
    }

    fn hash_partition(&self, value: i64) -> usize {
        value.rem_euclid(self.partitions.len() as i64) as usize
    }

    pub(crate) fn index_column(&self, name: &[u8], unique: bool) -> Result<u64, QueryError> {
        for (slot, column) in self.columns.iter().enumerate().filter(|(_, c)| Some(c.id) != self.primary_key) {
            if catalog_metadata::name_matches(false, &column.name, name)
                && (!unique || self.hash_slot.is_none_or(|hash| hash == slot))
                && matches!(
                    self.layout.column(slot).map(|column| column.ty),
                    Some(SqlType::Integer(IntegerType::Signed(_)))
                )
            {
                return Ok(column.id);
            }
        }
        Err(QueryError::Unsupported)
    }

    pub(crate) fn backfill_key(
        &self,
        plan: &IndexPlan,
        unique: bool,
        primary: &[u8],
        row: &[u8],
    ) -> Result<Option<Vec<u8>>, native_catalog::Error> {
        let row = self
            .decode(primary, row)
            .map_err(|_| native_catalog::Error::InvalidCatalog)?;
        plan.encode(self, unique, primary, row.values())
            .map_err(|_| native_catalog::Error::InvalidCatalog)
    }

    fn index_key(
        &self,
        column: u64,
        unique: bool,
        primary: &[u8],
        row: &[Value],
    ) -> Result<Option<Vec<u8>>, QueryError> {
        let slot = self
            .columns
            .iter()
            .position(|item| item.id == column)
            .ok_or(QueryError::InvalidRow)?;
        match row.get(slot) {
            Some(Value::Null) => Ok(None),
            Some(Value::Signed(value)) => {
                let mut encoded = Vec::with_capacity(16);
                encoded.extend_from_slice(&key(*value));
                if !unique {
                    encoded.extend_from_slice(primary);
                }
                Ok(Some(encoded))
            }
            _ => Err(QueryError::InvalidRow),
        }
    }

    fn metadata(&self) -> catalog_metadata::Table {
        catalog_metadata::Table {
            id: self.partitions[0].target.tablet.0,
            version: self.revision.get() as i64,
            has_triggers: false,
            columns: self.columns.clone(),
        }
    }

    pub(crate) fn encode(&self, values: &[Value]) -> Result<Vec<u8>, QueryError> {
        if let Some(table) = &self.versioned {
            return Ok(table.encode(values, None)?);
        }
        for record in &self.records {
            record.validate(values)?;
        }
        Self::encode_with_layout(&self.layout, &values[..self.defaults.len()])
    }

    pub(crate) fn encode_with_layout(layout: &RowLayout, values: &[Value]) -> Result<Vec<u8>, QueryError> {
        let mut encoded = Vec::new();
        for (slot, value) in values.iter().enumerate() {
            let column = layout.column(slot).ok_or(QueryError::InvalidRow)?;
            if matches!(value, Value::Null) && column.nullable {
                encoded.push(0);
                continue;
            }
            encoded.push(1);
            match (column.ty, value) {
                (SqlType::Integer(IntegerType::Signed(width)), Value::Signed(value))
                    if (*value << (64 - width as u32)) >> (64 - width as u32) == *value =>
                {
                    encoded.extend_from_slice(&value.to_le_bytes());
                }
                (SqlType::Floating(ty), Value::Float32(value)) if ty.width == sql_types::FloatingWidth::Single =>
                    encoded.extend_from_slice(&value.to_le_bytes()),
                (SqlType::Floating(ty), Value::Float64(value)) if ty.width == sql_types::FloatingWidth::Double =>
                    encoded.extend_from_slice(&value.to_le_bytes()),
                (SqlType::Varchar(ty) | SqlType::Char(ty), Value::Text(value, _)) => {
                    let text = std::str::from_utf8(value).map_err(|_| QueryError::InvalidRow)?;
                    if text.chars().count() > ty.max_chars as usize {
                        return Err(QueryError::InvalidRow);
                    }
                    let stored = if matches!(column.ty, SqlType::Char(_)) {
                        text.trim_end_matches(' ')
                    } else {
                        text
                    };
                    append_bytes(&mut encoded, stored.as_bytes())?;
                }
                (SqlType::Temporal(sql_types::TemporalType::Date), Value::Temporal(row_data::Temporal::Date(Some(days)))) =>
                    encoded.extend_from_slice(&days.to_le_bytes()),
                (SqlType::Temporal(sql_types::TemporalType::DateTime(_)), Value::Temporal(row_data::Temporal::DateTime(Some(micros)))) =>
                    encoded.extend_from_slice(&micros.to_le_bytes()),
                (SqlType::Domain(_), Value::Text(value, _)) => append_bytes(&mut encoded, value)?,
                (SqlType::Text(ty), Value::Text(value, _))
                    if value.len() <= ty.kind.max_bytes() as usize
                        && std::str::from_utf8(value).is_ok() =>
                {
                    append_bytes(&mut encoded, value)?
                }
                (SqlType::Blob(kind), Value::Binary(value))
                    if value.len() <= kind.max_bytes() as usize =>
                {
                    append_bytes(&mut encoded, value)?
                }
                (SqlType::Varbinary(ty), Value::Binary(value))
                    if value.len() <= ty.max_bytes as usize =>
                {
                    append_bytes(&mut encoded, value)?
                }
                _ => return Err(QueryError::InvalidRow),
            }
            if encoded.len() > engine::MAX_ROW_BYTES {
                return Err(QueryError::RowTooLarge);
            }
        }
        Ok(encoded)
    }

    pub(crate) fn encode_values(layout: &TableLayout, values: &[Value]) -> Result<Vec<u8>, QueryError> {
        Self::encode_with_layout(&layout.layout, values)
    }

    pub(crate) fn decode_values(&self, key: &[u8], bytes: &[u8]) -> Result<Vec<Value>, QueryError> {
        Ok(self.decode(key, bytes)?.values().to_vec())
    }

    fn decode(&self, key: &[u8], mut bytes: &[u8]) -> Result<OwnedRow<'_>, QueryError> {
        if let Some(table) = &self.versioned { return Ok(table.decode(key, bytes, None)?); }
        let mut values = Vec::with_capacity(self.layout.len());
        for slot in 0..self.layout.len() {
            if matches!(self.columns[slot].visibility, ColumnVisibility::RecordField(_)) {
                for record in &self.records {
                    record.expand(&mut values)?;
                }
                break;
            }
            let column = self.layout.column(slot).ok_or(QueryError::InvalidRow)?;
            let (&tag, rest) = bytes.split_first().ok_or(QueryError::InvalidRow)?;
            bytes = rest;
            let value = match (tag, column.ty) {
                (0, _) if column.nullable => Value::Null,
                (1, SqlType::Floating(ty)) if ty.width == sql_types::FloatingWidth::Single =>
                    Value::Float32(f32::from_le_bytes(take(&mut bytes)?)),
                (1, SqlType::Floating(_)) => Value::Float64(f64::from_le_bytes(take(&mut bytes)?)),
                (1, SqlType::Integer(_)) => Value::Signed(i64::from_le_bytes(take(&mut bytes)?)),
                (1, SqlType::Varchar(ty) | SqlType::Char(ty)) => Value::Text(read_bytes(&mut bytes)?.into(), ty.text),
                (1, SqlType::Temporal(sql_types::TemporalType::Date)) =>
                    Value::Temporal(row_data::Temporal::Date(Some(i32::from_le_bytes(take(&mut bytes)?)))),
                (1, SqlType::Temporal(sql_types::TemporalType::DateTime(_))) =>
                    Value::Temporal(row_data::Temporal::DateTime(Some(i64::from_le_bytes(take(&mut bytes)?)))),
                (1, SqlType::Domain(kind)) => Value::Text(read_bytes(&mut bytes)?.into(), kind.text_type()),
                (1, SqlType::Text(ty)) => Value::Text(read_bytes(&mut bytes)?.into(), ty.text),
                (1, SqlType::Blob(_) | SqlType::Varbinary(_)) => {
                    Value::Binary(read_bytes(&mut bytes)?.into())
                }
                _ => return Err(QueryError::InvalidRow),
            };
            values.push(value);
            if let Some(record)=self.records.iter().find(|r|r.slot==slot) {
                record.deform(&mut values)?;
            }
        }
        if !bytes.is_empty() {
            return Err(QueryError::InvalidRow);
        }
        OwnedRow::new(&self.layout, values).map_err(|_| QueryError::InvalidRow)
    }
}

fn lob_scalar(kind: LobKind) -> ScalarType {
    match kind {
        LobKind::Tiny => ScalarType::TinyText,
        LobKind::Regular => ScalarType::Text,
        LobKind::Medium => ScalarType::MediumText,
        LobKind::Long => ScalarType::LongText,
    }
}

fn append_bytes(encoded: &mut Vec<u8>, value: &[u8]) -> Result<(), QueryError> {
    if encoded.len().saturating_add(4).saturating_add(value.len()) > engine::MAX_ROW_BYTES {
        return Err(QueryError::RowTooLarge);
    }
    let len = u32::try_from(value.len()).map_err(|_| QueryError::RowTooLarge)?;
    encoded.extend_from_slice(&len.to_le_bytes());
    encoded.extend_from_slice(value);
    Ok(())
}

fn read_bytes<'a>(bytes: &mut &'a [u8]) -> Result<&'a [u8], QueryError> {
    let size = u32::from_le_bytes(take(bytes)?) as usize;
    let (value, rest) = bytes.split_at_checked(size).ok_or(QueryError::InvalidRow)?;
    *bytes = rest;
    Ok(value)
}

fn take<const N: usize>(bytes: &mut &[u8]) -> Result<[u8; N], QueryError> {
    let (head, tail) = bytes.split_first_chunk().ok_or(QueryError::InvalidRow)?;
    *bytes = tail;
    Ok(*head)
}

fn key(value: i64) -> [u8; 8] {
    ((value as u64) ^ (1 << 63)).to_be_bytes()
}

fn row_key(row: &[Value]) -> Result<[u8; 8], QueryError> {
    match row.first() {
        Some(Value::Signed(value)) => Ok(key(*value)),
        _ => Err(QueryError::InvalidRow),
    }
}

use std::cell::RefCell;
use crate::RowStore;
#[derive(Clone, PartialEq, Eq)]
pub(crate) struct RelationDependency {
    database: String,
    name: String,
    id: std::num::NonZeroU32,
}

pub(crate) struct Access<'a> {
    pub instance: &'a RowStore,
    pub snapshot: Snapshot,
    pub database: &'a [u8],
    pub dependencies: Option<&'a RefCell<Vec<RelationDependency>>>,
}

pub(crate) fn table_name<'a>(
    selected: &'a [u8],
    source: TableReference<'a>,
) -> Result<native_catalog::TableName<'a>, QueryError> {
    if source.database.is_some_and(crate::system_view::reserved_schema) { return Err(QueryError::UnknownTable); }
    let database = match source.database {
        Some(schema) if schema.eq_ignore_ascii_case(b"public")
            || schema.eq_ignore_ascii_case(b"pg_temp") => selected,
        other => other.unwrap_or(selected),
    };
    Ok(native_catalog::TableName {
        database: std::str::from_utf8(database)
            .map_err(|_| QueryError::Syntax)?,
        table: std::str::from_utf8(source.name).map_err(|_| QueryError::Syntax)?,
    })
}

impl Access<'_> {
    pub(crate) fn check_dependencies(
        &self,
        dependencies: &[RelationDependency],
    ) -> Result<(), QueryError> {
        for dependency in dependencies {
            let name = native_catalog::TableName {
                database: &dependency.database,
                table: &dependency.name,
            };
            let table = self.instance.find_table(&self.snapshot, name);
            match table {
                Ok(Some(table)) if table.oid == dependency.id => {}
                Ok(_) | Err(native_catalog::Error::DatabaseNotFound) => {
                    return Err(QueryError::ChangedRelation);
                }
                Err(error) => return Err(QueryError::catalog(error)),
            }
        }
        Ok(())
    }

    pub(crate) fn table(&self, source: TableReference<'_>) -> Result<Table, QueryError> {
        let name = table_name(self.database, source)?;
        let table = self.instance
            .find_table(&self.snapshot, name)
            .map_err(QueryError::catalog)?
            .ok_or(QueryError::UnknownTable)?;
        if let Some(dependencies) = self.dependencies {
            let dependency = RelationDependency {
                database: name.database.into(),
                name: name.table.into(),
                id: table.oid,
            };
            let mut dependencies = dependencies.borrow_mut();
            if !dependencies.contains(&dependency) {
                dependencies.push(dependency);
            }
        }
        if table.has_layout() {
            let stored = native_catalog::Catalog::new(self.instance.engine())
                .find_table(&self.snapshot, name).map_err(QueryError::catalog)?
                .ok_or(QueryError::UnknownTable)?;
            let versioned = crate::Table::new(stored)?;
            let columns = versioned.columns().to_vec();
            let checks = if table.definition.is_empty() { Vec::new() } else {
                let parsed = crate::parse_statement(&table.definition,
                    crate::StackBounds { low:0, high:usize::MAX }, crate::CompileSettings::postgres())
                    .map_err(|_| QueryError::InvalidRow)?;
                let crate::Statement::Ddl { command: crate::DdlStatement::CreateTable(create), .. } =
                    parsed.classify::<()>().map_err(|_| QueryError::InvalidRow)?
                else { return Err(QueryError::InvalidRow); };
                create.bind_checks(&columns).map_err(QueryError::plan)?
            };
            return Ok(Table {
                partitions: vec![Partition {
                    child: None, target: table.write_target(),
                    plans: IndexPlan::load(&table.indexes, &columns)?, indexes: table.indexes,
                }],
                name: name.table.to_owned(), records: Vec::new(), checks, routing: None,
                hash_slot: None, revision: table.revision,
                layout: versioned.layout().clone(),
                defaults: (0..columns.len()).map(|slot| versioned.default_value(slot).cloned()).collect(),
                primary_key: columns.first().map(|c| c.id), columns, versioned: Some(versioned),
            });
        }
        let parsed = crate::parse_statement(
            &table.definition,
            crate::StackBounds { low: 0, high: usize::MAX },
            crate::CompileSettings::postgres(),
        ).map_err(|_| QueryError::Unsupported)?;
        let crate::Statement::Ddl {
            command: crate::DdlStatement::CreateTable(create),
            ..
        } = parsed
            .classify::<()>()
            .map_err(|_| QueryError::InvalidRow)?
        else {
            return Err(QueryError::InvalidRow);
        };
        let columns = create
            .bind_elements_for_storage::<()>(true)
            .map_err(|_| QueryError::InvalidRow)?;
        let partitioning = columns.partition;
        let TableLayout { layout, columns, defaults, primary_key } = Table::layout_for(columns.columns)?;
        let plans = IndexPlan::load(&table.indexes, &columns)?;
        let partitions = table.data_tablets().enumerate().map(|(ordinal, tablet)| Partition {
            plans: plans.clone(),
            child: None,
            target: engine::WriteTarget { tablet, schema_version: Some(table.revision) },
            indexes: table.indexes.iter().map(|index| index.for_partition(ordinal)).collect(),
        }).collect::<Vec<_>>();
        if partitions.len() != partitioning.as_ref().map_or(1, |hash| hash.count)
            || table.revision.get() > i64::MAX as u64 {
            return Err(QueryError::InvalidRow);
        }
        let name = table_name(self.database, source)?;
        let mut result = Table {
            versioned: None,
            records: self.records(&create)?,
            name: name.table.to_owned(),
            checks: create.bind_checks(&columns).map_err(QueryError::plan)?,
            routing: None,
            partitions,
            hash_slot: partitioning.and_then(|partition| partition.hash.then_some(partition.slot)),
            revision: table.revision,
            layout,
            columns,
            defaults,
            primary_key,
        };
        if let Some(partition) = partitioning.filter(|partition| !partition.hash) {
            result.bind_children(self, name.database, partition, &create, &table.definition)?;
        }
        Ok(result)
    }

    pub(crate) fn write_table(
        &self,
        source: TableReference<'_>,
        kind: &crate::WriteKind,
    ) -> Result<WriteTable<Table>, QueryError> {
        let mut table = self.table(source)?;
        if !matches!(kind, crate::WriteKind::Insert) {
            table.expose_record_fields()?;
        }
        let columns = table
            .columns
            .iter()
            .enumerate()
            .map(|(slot, column)| WriteColumn {
                id: column.id,
                ty: table.layout.column(slot).unwrap().ty,
                default: table.defaults.get(slot).cloned().flatten()
                    .map_or(ColumnDefault::Absent, ColumnDefault::Constant),
            })
            .collect();
        Ok(WriteTable {
            primary_key: table.primary_key,
            catalog: table.metadata(),
            handle: table,
            name: source.name.to_vec(),
            database: source.database.unwrap_or(self.database).to_vec(),
            columns,
        })
    }
}

impl ReadCatalog for Access<'_> {
    type Metadata = Table;
    type Table = Table;
    type Index = TabletId;
    type Error = QueryError;

    fn lookup_table(
        &mut self,
        source: TableReference<'_>,
    ) -> Result<ReadTable<Table>, crate::StatementError<QueryError>> {
        let mut table = self
            .table(source)
            .map_err(crate::StatementError::Catalog)?;
        table.expose_record_fields().map_err(crate::StatementError::Catalog)?;
        Ok(ReadTable {
            database: source.database.unwrap_or(self.database).to_vec(),
            name: source.name.to_vec(),
            columns: table.metadata(),
            slots: table.columns.iter().map(|c| c.id).collect(),
            primary_key: table.primary_key,
            ann_indexes: Vec::new(),
            ordinary_columns: true,
            fulltext_columns: false,
            handle: table,
        })
    }

    fn authorize_select(&mut self, table: Table) -> Result<Table, QueryError> {
        Ok(table)
    }

    fn require_base_storage(&mut self, _: &Table) -> Result<(), QueryError> {
        Ok(())
    }
    fn fulltext_indexes(&mut self, _: &Table) -> Result<Vec<FulltextIndex>, QueryError> {
        Ok(Vec::new())
    }
    fn find_index<V>(
        &mut self,
        table: &Table,
        allowed: impl Fn(&[u8]) -> bool,
        mut match_column: impl FnMut(u64) -> Option<V>,
    ) -> Result<Option<(TabletId, V)>, QueryError> {
        Ok(table.partitions[0]
            .indexes
            .iter()
            .filter(|index| allowed(&index.name))
            .filter(|index| index.column != 0)
            .find_map(|index| match_column(index.column).map(|value| (index.tablet, value))))
    }
}

pub(crate) struct PinnedTable {
    table: Table,
    partitions: Vec<PinnedRows>,
}

#[derive(Clone, Copy)]
enum Lookup {
    Base(ScanBounds),
    Index { ordinal: usize, value: i64 },
}

impl Lookup {
    fn open<'a>(self, partition: &'a PinnedRows) -> Result<TabletScan, QueryError> {
        let open = |read: &'a engine::TabletRead, lower: Option<&[u8]>, upper: Option<&[u8]>| {
            read.scan(ScanRange {
                lower: lower.map_or(Unbounded, Included),
                upper: upper.map_or(Unbounded, Included),
                reverse: false,
                limit: usize::MAX,
            }).map_err(QueryError::tablet)
        };
        match self {
            Self::Base(ScanBounds::Full) => open(&partition.table, None, None),
            Self::Base(ScanBounds::PrimaryKey(value)) => {
                let point = key(value);
                open(&partition.table, Some(&point), Some(&point))
            }
            Self::Base(ScanBounds::PrimaryRange { first, last }) => {
                open(&partition.table, Some(&key(first)), Some(&key(last)))
            }
            Self::Index { ordinal, value } => {
                let prefix = key(value);
                let mut upper = [0xff; 16];
                upper[..8].copy_from_slice(&prefix);
                open(&partition.indexes[ordinal].1, Some(&prefix), Some(&upper))
            }
        }
    }
}

impl PinnedTable {
    fn cursor(&self, lookup: Lookup) -> RowCursor<'_> {
        let hash_value = self.table.hash_slot.and_then(|slot| match lookup {
            Lookup::Base(ScanBounds::PrimaryKey(value)) => Some(value),
            Lookup::Index { ordinal, value }
                if self.table.partitions[0].indexes[ordinal].column == self.table.columns[slot].id => Some(value),
            _ => None,
        });
        let partitions = match hash_value {
            Some(value) => {
                let ordinal = self.table.hash_partition(value);
                ordinal..ordinal + 1
            }
            None => 0..self.partitions.len(),
        };
        RowCursor { storage: self, lookup, partitions, current: None }
    }
}

pub(crate) struct RowCursor<'a> {
    storage: &'a PinnedTable,
    lookup: Lookup,
    partitions: std::ops::Range<usize>,
    current: Option<(usize, TabletScan)>,
}

pub(crate) struct RowLocation {
    partition: usize,
    key: [u8; 8],
}

impl<'a> RowCursor<'a> {
    fn next_row(&mut self) -> Result<Option<(RowLocation, OwnedRow<'a>)>, QueryError> {
        loop {
            if let Some((ordinal, scan)) = &mut self.current {
                if let Some((key, row)) = scan.next().transpose().map_err(QueryError::tablet)? {
                    let partition = *ordinal;
                    let (key, row) = match self.lookup {
                        Lookup::Base(_) => (key, row),
                        Lookup::Index { .. } => {
                            let base = &self.storage.partitions[partition].table;
                            let Some(found) = base.get_many(&[&row.value]).map_err(QueryError::tablet)?.pop().flatten() else {
                                continue;
                            };
                            (row.value.to_vec(), found)
                        }
                    };
                    let location = RowLocation {
                        partition,
                        key: key.try_into().map_err(|_| QueryError::InvalidRow)?,
                    };
                    let values = self.storage.table.decode(&location.key, &row.value)?;
                    return Ok(Some((location, values)));
                }
            }
            let Some(ordinal) = self.partitions.next() else { return Ok(None) };
            self.current = Some((ordinal, self.lookup.open(&self.storage.partitions[ordinal])?));
        }
    }
}

impl Cursor for RowCursor<'_> {
    type Error = QueryError;
    fn advance(&mut self) -> Result<Option<impl Row + '_>, QueryError> {
        Ok(self.next_row()?.map(|(_, row)| row))
    }
}

impl ReadTypes for Access<'_> {
    type Table = Table;
    type Error = QueryError;
}

impl ScanReader for Access<'_> {
    type Storage = PinnedTable;
    type Cursor<'a> = RowCursor<'a> where Self: 'a;

    fn prepare(&self, table: &Table) -> Result<PinnedTable, QueryError> {
        let partitions = table.partitions.iter().map(|part| {
            self.instance.pin_table(&self.snapshot, part.target.tablet, &part.indexes)
                .map_err(QueryError::catalog)
        }).collect::<Result<_, _>>()?;
        Ok(PinnedTable { table: table.clone(), partitions })
    }

    fn scan<'a>(
        &'a self,
        table: &'a PinnedTable,
        selection: ScanBounds,
    ) -> Result<RowCursor<'a>, QueryError> {
        Ok(table.cursor(Lookup::Base(selection)))
    }

 }

impl IndexReader for Access<'_> {
    type Index = TabletId;
    const INVALID_ROW: QueryError = QueryError::InvalidRow;

    fn lookup<'a>(
        &'a self,
        table: &'a PinnedTable,
        index: &'a TabletId,
        value: &Value,
    ) -> Result<RowCursor<'a>, QueryError> {
        let Value::Signed(value) = value else {
            return Err(QueryError::Unsupported);
        };
        let ordinal = table.table.partitions[0].indexes.iter()
            .position(|candidate| candidate.tablet == *index).ok_or(QueryError::InvalidRow)?;
        Ok(table.cursor(Lookup::Index { ordinal, value: *value }))
    }

 }

impl AnnReader for Access<'_> {
    fn ann(
        &self,
        _: &Table,
        _: &AnnSearch,
    ) -> Result<(Vec<u64>, impl CandidateLookup<Error = QueryError>), QueryError> {
        Err::<(Vec<u64>, NoIndex), _>(QueryError::Unsupported)
    }

 }

impl FulltextReader for Access<'_> {
    fn fulltext(
        &self,
        _: &Table,
        _: &FulltextSearch,
    ) -> Result<impl FulltextSource<Error = QueryError>, QueryError> {
        Err::<NoIndex, _>(QueryError::Unsupported)
    }

 }

impl PartitionedReader for Access<'_> {
    const WORKER_UNAVAILABLE: QueryError = QueryError::Unsupported;

    fn layout(storage: &PinnedTable) -> &RowLayout {
        &storage.table.layout
    }
    fn snapshot<'a>(
        &'a self,
        _: &'a PinnedTable,
    ) -> Result<impl PartitionReader<Error = QueryError> + 'a, QueryError> {
        Err::<NoIndex, _>(QueryError::Unsupported)
    }
}

impl PartitionReader for NoIndex {
    type Error = QueryError;
    fn open(
        &self,
        _: RangeInclusive<i64>,
    ) -> Result<impl Cursor<Error = QueryError> + '_, QueryError> {
        Err::<RowCursor<'_>, _>(QueryError::Unsupported)
    }
}

pub(crate) struct NoIndex;

impl CandidateLookup for NoIndex {
    type Error = QueryError;
    fn lookup(&mut self, _: u64) -> Result<Option<Value>, QueryError> {
        Err(QueryError::Unsupported)
    }
}

impl Source for NoIndex {
    fn corpus_stats(&mut self) -> Result<CorpusStats, RankError> {
        Err(RankError::Invalid)
    }
    fn document_frequency(&mut self, _: usize) -> Result<DocumentCount, RankError> {
        Err(RankError::Invalid)
    }
    fn postings(
        &mut self,
        _: usize,
        _: Start,
        _: &mut [Posting],
    ) -> Result<(usize, bool), RankError> {
        Err(RankError::Invalid)
    }
}

impl FulltextSource for NoIndex {
    type Error = QueryError;
    fn terms(&self) -> usize {
        0
    }
    fn lookup_document(&mut self, _: DocId) -> Result<Option<Value>, QueryError> {
        Err(QueryError::Unsupported)
    }
    fn rank_error(&self, _: RankError) -> QueryError {
        QueryError::Unsupported
    }
}

pub(crate) struct Writer<'a> {
    pub instance: &'a Instance,
    pub tx: &'a Transaction,
    pub statement: &'a engine::Statement,
}

impl From<native_catalog::Error> for QueryError {
    fn from(error: native_catalog::Error) -> Self {
        Self::catalog(error)
    }
}

fn index_keys<'a>(
    table: &'a Table,
    partition: usize,
    primary: &'a [u8],
    before: Option<&'a [Value]>,
    after: Option<&'a [Value]>,
) -> impl Iterator<Item = Result<IndexKeys<'a>, QueryError>> + 'a {
    let part = &table.partitions[partition];
    part.indexes.iter().zip(&part.plans).map(move |(index, plan)| {
        let encode = |row| plan.encode(table, index.unique, primary, row);
        Ok(IndexKeys {
            index,
            before: before.map(encode).transpose()?.flatten(),
            after: after.map(encode).transpose()?.flatten(),
        })
    })
}

impl Writer<'_> {
    fn reserve(
        &self, table: &Table, partition: usize, count: NonZeroU64, control: executor::ExecContext<'_>,
    ) -> Result<std::ops::Range<u64>, QueryError> {
        Ok(self.instance.reserve_row_ids_in(self.tx, table.partitions[partition].target.tablet, count, control.deadline())?)
    }

    fn insert_at(&self, table: &Table, at: RowLocation, row: &[Value]) -> Result<(), QueryError> {
        if let Some(native) = table.standard_storage() {
            return Ok(self.instance.insert(self.tx, self.statement, native, row)?);
        }
        let value = table.encode(row)?;
        self.instance.write_heap_row(
            self.tx, self.statement, table.partitions[at.partition].target,
            RowWrite::Insert { key: &at.key, value: &value },
            index_keys(table, at.partition, &at.key, None, Some(row)),
        )
    }
}

impl StatementWriter for Writer<'_> {
    type Storage = PinnedTable;
    type Key = RowLocation;
    type Row<'row> = OwnedRow<'row>;
    type Error = QueryError;
    fn layout(storage: &PinnedTable) -> &RowLayout {
        &storage.table.layout
    }
    fn column_id(storage: &PinnedTable, slot: usize) -> u64 {
        storage.table.columns[slot].id
    }

    fn visit(
        &mut self,
        storage: &PinnedTable,
        selection: ScanBounds,
        mut consume: impl FnMut(Self::Key, Self::Row<'_>) -> Result<(), QueryError>,
    ) -> Result<(), QueryError> {
        let mut cursor = storage.cursor(Lookup::Base(selection));
        while let Some((location, row)) = cursor.next_row()? {
            consume(location, row)?;
        }
        Ok(())
    }

    fn insert_batch(
        &mut self, storage: &PinnedTable, rows: &[OwnedRow<'_>], control: executor::ExecContext<'_>,
    ) -> Result<(), QueryError> {
        let table = &storage.table;
        if table.primary_key.is_some() {
            for row in rows {
                control.check()?;
                let values = row.values();
                let partition = table.partition_for(values)?;
                self.insert_at(table, RowLocation { partition, key: row_key(values)? }, values)?;
            }
            return Ok(());
        }
        let mut groups = BTreeMap::<usize, Vec<&[Value]>>::new();
        for row in rows {
            let partition = table.partition_for(row.values())?;
            groups.entry(partition).or_default().push(row.values());
        }
        for (partition, group) in groups {
            let count = NonZeroU64::new(group.len() as u64).expect("each partition group contains a row");
            let ids = self.reserve(table, partition, count, control)?;
            for (row, id) in group.into_iter().zip(ids) {
                control.check()?;
                self.insert_at(table, RowLocation { partition, key: id.to_be_bytes() }, row)?;
            }
        }
        Ok(())
    }

    fn delete(&mut self, storage: &PinnedTable, at: RowLocation, row: &[Value]) -> Result<(), QueryError> {
        if let Some(native) = storage.table.standard_storage() {
            return Ok(self.instance.delete(self.tx, self.statement, native, row)?);
        }
        let old = storage.table.encode(row)?;
        self.instance.write_heap_row(
            self.tx,
            self.statement,
            storage.table.partitions[at.partition].target,
            RowWrite::Delete {
                key: &at.key,
                before: &old,
            },
            index_keys(&storage.table, at.partition, &at.key, Some(row), None),
        )
    }

    fn update(
        &mut self,
        storage: &PinnedTable,
        at: RowLocation,
        before: &[Value],
        after: &[Value],
        assigned: &[u64],
        control: executor::ExecContext<'_>,
    ) -> Result<(), QueryError> {
        let table = &storage.table;
        let merged;
        let after = if table.records.is_empty() {
            after
        } else {
            merged = table.merge_record_updates(before, after)?;
            merged.as_slice()
        };
        let partition = table.partition_for(after)?;
        if partition != at.partition || (table.primary_key.is_some() && row_key(after)? != at.key) {
            let key = if table.primary_key.is_some() {
                row_key(after)?
            } else {
                self.reserve(table, partition, NonZeroU64::MIN, control)?.start.to_be_bytes()
            };
            self.delete(storage, at, before)?;
            return self.insert_at(table, RowLocation { partition, key }, after);
        }
        if let Some(native) = table.standard_storage() {
            return Ok(self.instance.update(self.tx, self.statement, native, before, after, assigned)?);
        }
        let old = storage.table.encode(before)?;
        let new = storage.table.encode(after)?;
        self.instance.write_heap_row(
            self.tx,
            self.statement,
            storage.table.partitions[at.partition].target,
            RowWrite::Update {
                key: &at.key,
                before: &old,
                after: &new,
            },
            index_keys(&storage.table, at.partition, &at.key, Some(before), Some(after)),
        )
    }
}

impl From<crate::RowStoreError> for QueryError {
    fn from(error: crate::RowStoreError) -> Self {
        match error {
            crate::RowStoreError::Unsupported => Self::Unsupported,
            crate::RowStoreError::InvalidRow => Self::InvalidRow,
            crate::RowStoreError::RowTooLarge => Self::RowTooLarge,
            crate::RowStoreError::Tablet(error) => Self::tablet(error),
            crate::RowStoreError::Transaction(error) => Self::Transaction(error),
            crate::RowStoreError::RowConflict(release) => Self::RowConflict(release),
        }
    }
}
