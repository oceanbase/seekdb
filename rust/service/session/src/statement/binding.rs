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

//! Adapt authorized catalog columns to the Rust binder.

use catalog_metadata::{self as catalog, ColumnType, ColumnVisibility, RelationLookup, TableName};
use sql_binding::{catalog::CatalogSnapshot, BindError, ParameterFacts, ParameterLookup, ProjectionTemplate};
use sql_binding::types::{BINARY_COLLATION, ScalarType, UTF8MB4_GENERAL_CI};
use sql_parser::Node;
use sql_types::IntegerType;

use crate::native_bridge::ffi::{NativeColumnDefinition, NativeColumnType};
use crate::native_catalog::{name_matches, CatalogError, Table};
use super::QueryError;

pub(crate) struct BindingSnapshot<'a> {
    pub(crate) table: &'a Table,
    pub(crate) columns: Vec<catalog::Column>,
}

impl CatalogSnapshot for BindingSnapshot<'_> {
    type Error = CatalogError;

    fn read_tables(&self, names: &[TableName<'_>]) -> Vec<Result<RelationLookup, CatalogError>> {
        let (database, table_name) = self.table.names();
        names.iter().map(|name| {
            Ok(if name_matches(false, database, name.database) && name_matches(false, table_name, name.name) {
                RelationLookup::Table(catalog::Table {
                    id: self.table.id(), version: self.table.version(), has_triggers: false,
                    columns: self.columns.clone(),
                })
            } else {
                RelationLookup::Missing
            })
        }).collect()
    }
}

impl ParameterFacts for BindingSnapshot<'_> {
    fn parameter(&self, _index: usize) -> ParameterLookup { ParameterLookup::Missing }
    fn projection_template(&self, _projection: &Node) -> Option<ProjectionTemplate> { None }
}

pub(crate) fn binding_error(error: BindError<CatalogError>) -> QueryError {
    match error {
        BindError::InvalidAnnArgument => QueryError::InvalidArgument,
        BindError::UnknownColumn(..) => QueryError::UnknownColumn,
        BindError::Catalog(error) => QueryError::Catalog(error),
        _ => QueryError::Unsupported,
    }
}

pub(crate) fn binding_column(column: &NativeColumnDefinition) -> Result<catalog::Column, QueryError> {
    let scalar = match column.data_type {
        NativeColumnType::Varbinary | NativeColumnType::Utf8mb4GeneralCi => ScalarType::Varchar,
        kind => ScalarType::Integer(IntegerType::Signed(kind.signed_width().ok_or(QueryError::Unsupported)?)),
    };
    binding_typed_column(column, scalar)
}

pub(crate) fn binding_vector_column(column: &NativeColumnDefinition, dimension: u16) -> Result<catalog::Column, QueryError> {
    binding_typed_column(column, ScalarType::DenseVector(dimension))
}

pub(crate) fn binding_typed_column(column: &NativeColumnDefinition, scalar: ScalarType) -> Result<catalog::Column, QueryError> {
    let text = column.data_type == NativeColumnType::Utf8mb4GeneralCi;
    Ok(catalog::Column {
        id: u64::try_from(column.id).map_err(|_| QueryError::Catalog(CatalogError::InvalidSnapshot))?,
        name: column.name.clone(), generated: column.generated, auto_increment: column.storage.autoincrement,
        visibility: if column.visible { ColumnVisibility::Visible } else { ColumnVisibility::Invisible },
        not_null_for_read: !column.nullable,
        ty: ColumnType {
            scalar, nullable: column.nullable, precision: column.storage.precision, scale: column.storage.scale,
            length: i32::try_from(column.size).map_err(|_| QueryError::Catalog(CatalogError::InvalidSnapshot))?,
            length_in_characters: text, collation: if text { UTF8MB4_GENERAL_CI } else { BINARY_COLLATION },
        },
    })
}
