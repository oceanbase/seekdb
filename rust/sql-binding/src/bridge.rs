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

use crate::{
    bind_query,
    catalog::{CatalogSnapshot, Column, ColumnType, IntegerType, RelationLookup, Table, TableName},
    integral_literal_precision, BindError, Expression, QueryContext,
};

#[cxx::bridge(namespace = "oceanbase::sql::binding")]
mod ffi {
    enum ExpressionKind {
        Null,
        SignedInteger,
        UnsignedInteger,
        Column,
    }

    enum BindStatus {
        Bound,
        Unsupported,
        InvalidSourceSpan,
        NoDatabase,
        MissingTable,
        UnknownColumn,
        NoTablesUsed,
        DuplicateStar,
        UnknownStarTable,
        CatalogError,
    }

    enum LookupStatus {
        Table,
        Missing,
        Unsupported,
        Error,
    }

    enum CatalogInteger {
        Signed8,
        Signed16,
        Signed24,
        Signed32,
        Signed64,
        Unsigned8,
        Unsigned16,
        Unsigned24,
        Unsigned32,
        Unsigned64,
    }

    struct CatalogColumn {
        id: u64,
        name: Vec<u8>,
        star_visible: bool,
        integer: CatalogInteger,
        nullable: bool,
        precision: i16,
    }

    struct TableFacts {
        status: LookupStatus,
        error: i32,
        id: u64,
        version: i64,
        columns: Vec<CatalogColumn>,
    }

    #[derive(Default)]
    struct TableBinding {
        id: u64,
        version: i64,
        database: Vec<u8>,
        name: Vec<u8>,
        alias: Vec<u8>,
        database_explicit: bool,
    }

    struct ProjectionBinding {
        status: BindStatus,
        catalog_error: i32,
        diagnostic_name: Vec<u8>,
        relation: TableBinding,
        projection: Vec<Projection>,
    }

    struct Projection {
        kind: ExpressionKind,
        integer: u64,
        length: i16,
        precision: i16,
        source_name: Vec<u8>,
        display_name: Vec<u8>,
        from_star: bool,
        explicit_alias: bool,
    }

    struct Context {
        decimal_integers: bool,
        parameterized: bool,
        case_sensitive_table_names: bool,
        lowercase_table_names: bool,
    }

    unsafe extern "C++" {
        include!("rust/sql_parser.h");
        #[namespace = "oceanbase::sql::peg"]
        type Node = sql_parser::Node;

        include!("rust/sql-binding/include/catalog_reader.h");
        type CatalogReader;
        fn read_table(self: Pin<&mut CatalogReader>, database: &[u8], name: &[u8]) -> TableFacts;
    }

    extern "Rust" {
        fn integral_literal_precision(
            token_length: i16,
            infer_decimal_integer: bool,
            arithmetic: bool,
            minimum: i16,
        ) -> i16;

        fn bind_projection_query(
            syntax: &Node,
            original_sql: &[u8],
            default_database: &[u8],
            context: Context,
            reader: Pin<&mut CatalogReader>,
        ) -> ProjectionBinding;
    }
}

struct Catalog<'a>(core::pin::Pin<&'a mut ffi::CatalogReader>);

impl CatalogSnapshot for Catalog<'_> {
    type Error = i32;

    fn read_table(&mut self, name: TableName<'_>) -> Result<RelationLookup, Self::Error> {
        let facts = self.0.as_mut().read_table(name.database, name.name);
        Ok(match facts.status {
            ffi::LookupStatus::Table => RelationLookup::Table(Table {
                id: facts.id,
                version: facts.version,
                columns: facts
                    .columns
                    .into_iter()
                    .map(|column| Column {
                        id: column.id,
                        name: column.name,
                        star_visible: column.star_visible,
                        ty: ColumnType {
                            integer: match column.integer {
                                ffi::CatalogInteger::Signed8 => IntegerType::Signed8,
                                ffi::CatalogInteger::Signed16 => IntegerType::Signed16,
                                ffi::CatalogInteger::Signed24 => IntegerType::Signed24,
                                ffi::CatalogInteger::Signed32 => IntegerType::Signed32,
                                ffi::CatalogInteger::Signed64 => IntegerType::Signed64,
                                ffi::CatalogInteger::Unsigned8 => IntegerType::Unsigned8,
                                ffi::CatalogInteger::Unsigned16 => IntegerType::Unsigned16,
                                ffi::CatalogInteger::Unsigned24 => IntegerType::Unsigned24,
                                ffi::CatalogInteger::Unsigned32 => IntegerType::Unsigned32,
                                ffi::CatalogInteger::Unsigned64 => IntegerType::Unsigned64,
                                _ => unreachable!("catalog reader emits integer types"),
                            },
                            nullable: column.nullable,
                            precision: column.precision,
                        },
                    })
                    .collect(),
            }),
            ffi::LookupStatus::Missing => RelationLookup::Missing,
            ffi::LookupStatus::Unsupported => RelationLookup::Unsupported,
            _ => return Err(facts.error),
        })
    }
}

fn bind_projection_query(
    syntax: &sql_parser::Node,
    original_sql: &[u8],
    default_database: &[u8],
    modes: ffi::Context,
    reader: core::pin::Pin<&mut ffi::CatalogReader>,
) -> ffi::ProjectionBinding {
    use ffi::{BindStatus, ExpressionKind};
    let context = QueryContext {
        decimal_integers: modes.decimal_integers,
        parameterized: modes.parameterized,
        default_database,
        case_sensitive_table_names: modes.case_sensitive_table_names,
        lowercase_table_names: modes.lowercase_table_names,
    };
    let mut result = ffi::ProjectionBinding {
        status: BindStatus::Unsupported,
        catalog_error: 0,
        diagnostic_name: Vec::new(),
        relation: ffi::TableBinding::default(),
        projection: Vec::new(),
    };
    let query = match bind_query(syntax, original_sql, context, &mut Catalog(reader)) {
        Ok(Some(query)) => query,
        Ok(None) => return result,
        Err(error) => {
            result.status = match error {
                BindError::InvalidSourceSpan => BindStatus::InvalidSourceSpan,
                BindError::NoDatabase => BindStatus::NoDatabase,
                BindError::MissingTable { database, name } => {
                    result.relation.database = database;
                    result.relation.name = name;
                    BindStatus::MissingTable
                }
                BindError::UnknownColumn(name) => {
                    result.diagnostic_name = name;
                    BindStatus::UnknownColumn
                }
                BindError::NoTablesUsed => BindStatus::NoTablesUsed,
                BindError::DuplicateStar => BindStatus::DuplicateStar,
                BindError::UnknownStarTable(name) => {
                    result.diagnostic_name = name;
                    BindStatus::UnknownStarTable
                }
                BindError::Catalog(code) => {
                    result.catalog_error = code;
                    BindStatus::CatalogError
                }
            };
            return result;
        }
    };
    if let Some(relation) = query.relation {
        result.relation = ffi::TableBinding {
            id: relation.id,
            version: relation.version,
            database: relation.database,
            name: relation.name,
            alias: relation.alias.unwrap_or_default().to_vec(),
            database_explicit: relation.database_explicit,
        };
    }
    result.projection = query
        .projection
        .into_iter()
        .map(|column| {
            let (kind, integer, length, precision) = match column.expression {
                Expression::Null => (ExpressionKind::Null, 0, 0, 0),
                Expression::Column { id, ty } => (ExpressionKind::Column, id, 0, ty.precision),
                Expression::SignedInteger {
                    value,
                    length,
                    precision,
                } => (
                    ExpressionKind::SignedInteger,
                    value as u64,
                    length,
                    precision,
                ),
                Expression::UnsignedInteger {
                    value,
                    length,
                    precision,
                } => (ExpressionKind::UnsignedInteger, value, length, precision),
            };
            ffi::Projection {
                kind,
                integer,
                length,
                precision,
                source_name: column.source_name.into_owned(),
                display_name: column.display_name.into_owned(),
                from_star: column.from_star,
                explicit_alias: column.explicit_alias,
            }
        })
        .collect();
    result.status = BindStatus::Bound;
    result
}
