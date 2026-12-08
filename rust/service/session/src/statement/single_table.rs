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

//! Adapt authorized single-table reads to the optimizer and code generator.

use physical_plan::ReadSource;
use sql_parser::{IndexHintKind, Node};
use crate::native_bridge::ffi::{NativePointColumn, NativeTextColumn};
use crate::native_catalog::name_matches;
use crate::native_transaction::Statement;
use super::{output::wire_type, select::Plan, QueryError};

struct AuthorizedIndexes<'a, 'session, F> {
    catalog: &'a mut crate::native_catalog::Catalog<'session>,
    table: &'a crate::native_catalog::Table,
    ann_indexes: Vec<sql_optimizer::AnnIndex>,
    ordinary_columns: bool,
    fulltext_columns: bool,
    allowed: F,
}

impl<F: Fn(&[u8]) -> bool> sql_optimizer::TableIndexes for AuthorizedIndexes<'_, '_, F> {
    type Storage = crate::native_transaction::IndexStorage;
    type Error = QueryError;

    fn ann(&mut self) -> Result<Vec<sql_optimizer::AnnIndex>, QueryError> {
        Ok(std::mem::take(&mut self.ann_indexes))
    }

    fn fulltext(&mut self) -> Result<Vec<sql_optimizer::FulltextIndex>, QueryError> {
        if !self.fulltext_columns {
            return Err(QueryError::Unsupported);
        }
        Ok(self.catalog.fulltext_indexes(self.table)?)
    }

    fn ordinary(&mut self) -> Result<(), QueryError> {
        if !self.ordinary_columns {
            return Err(QueryError::Unsupported);
        }
        self.catalog.require_base_storage(self.table, true)?;
        Ok(())
    }

    fn secondary(&mut self, filter: &[sql_logical_plan::Predicate], base_key: u64)
        -> Result<Option<(Self::Storage, row_data::Value)>, QueryError>
    {
        for fact in self.catalog.indexes(self.table)? {
            if (self.allowed)(&fact.name) {
                if let Some(storage) = Statement::index_storage(self.catalog, fact, base_key)? {
                    if let Some(value) = sql_optimizer::index_search_key(filter, storage.key_column) {
                        return Ok(Some((storage, value)));
                    }
                }
            }
        }
        Ok(None)
    }
}

pub(crate) fn plan(
    catalog: &mut crate::native_catalog::Catalog<'_>, input: super::select::Input,
    index_hints: &[Node], bound: sql_logical_plan::LogicalQuery<'_>, parallel: bool,
) -> Result<Plan, QueryError> {
    let super::select::Input {
        table, alias, slots: ids, key_id, ann_indexes, ordinary_columns, fulltext_columns, ..
    } = input;
    use sql_parser::query::{index_hint_kind, index_hint_names};
    let hint = match index_hints {
        [] => None,
        [hint] => Some((index_hint_kind(hint), index_hint_names(hint))),
        _ => return Err(QueryError::Unsupported),
    };
    let allowed = |name: &[u8]| {
        hint.is_none_or(|(kind, names)| {
            let listed = names.iter().any(|candidate| name_matches(false, candidate.as_text(), name));
            if kind == IndexHintKind::Ignore { !listed } else { listed }
        })
    };
    let policy = match hint {
        None => sql_optimizer::IndexPolicy::Automatic,
        Some((IndexHintKind::Force, _)) => sql_optimizer::IndexPolicy::ForceIndex,
        _ if allowed(b"PRIMARY") => sql_optimizer::IndexPolicy::AllowPrimary,
        _ => sql_optimizer::IndexPolicy::ExcludePrimary,
    };
    let optimized = sql_optimizer::optimize_native_table(
        bound, key_id, policy, parallel, &mut AuthorizedIndexes {
            catalog, table: &table, ann_indexes, ordinary_columns, fulltext_columns, allowed,
        },
    )?;
    let sql_codegen::GeneratedQuery { root, projection } =
        sql_codegen::generate(optimized, [(table, &ids)])?;
    let ReadSource::Table { table, .. } = &root.input.input else { return Err(QueryError::Unsupported) };
    let (database, table_name) = table.names();
    let mut fields = Vec::with_capacity(projection.len());
    for (slot, item) in projection.into_iter().enumerate() {
        let column = root.input.project.output.column(slot).ok_or(QueryError::Unsupported)?;
        let (kind, size, unsigned) = wire_type(column.ty)?;
        fields.push(NativeTextColumn {
            kind, is_unsigned: unsigned,
            field: NativePointColumn {
                database: database.to_vec(), table: alias.clone(),
                original_table: table_name.to_vec(), name: item.display_name.into_owned(),
                original_name: item.source_name.into_owned(), size, nullable: column.nullable,
            },
        });
    }
    Ok(Plan { root, fields })
}

#[cfg(test)]
mod tests {
    use sql_binding::{ColumnRef, Comparison, Expression, Predicate, RelationId, ValueRef};
    use sql_types::column::{ColumnType, ScalarType, UTF8MB4_GENERAL_CI};
    use row_data::Value;
    use sql_codegen::Lowering;
    use sql_types::{TextCollation, TextType, CollationCoercibility};

    #[test]
    fn shared_scalar_program_filters_text_and_projects_by_physical_id() {
        let text = |id| {
            Expression::Column(ValueRef::Column(ColumnRef {
                relation: RelationId(0), id, generated: false,
                ty: ColumnType {
                    scalar: ScalarType::Varchar, nullable: true, precision: -1, scale: -1,
                    length: 20, length_in_characters: true, collation: UTF8MB4_GENERAL_CI,
                },
            }))
        };
        let text_type = TextType::utf8mb4(TextCollation::Utf8mb4GeneralCi, CollationCoercibility::Implicit);
        let mut compiler = Lowering::new(&[19, 21, 16]);
        let equivalent = compiler.predicate(&Predicate::Compare {
            operator: Comparison::Equal, left: text(16), right: text(21),
        }).unwrap();
        let projection = compiler.expression(&text(16)).unwrap();
        let program = compiler.finish().unwrap();
        let row = [Value::Signed(5), Value::Text(b"e"[..].into(), text_type),
            Value::Text("É ".as_bytes().into(), text_type)];
        assert_eq!(program.evaluate(equivalent, &row).unwrap().truth(), Ok(row_data::Truth::True));
        assert_eq!(program.evaluate(projection, &row).unwrap(), row[2]);
    }
}
