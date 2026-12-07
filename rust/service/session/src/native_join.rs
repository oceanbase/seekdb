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

//! Physical inner equijoin using a local secondary index and base-row lookups.


use physical_plan::ReadSource;
use crate::select::Plan;

use crate::native_bridge::ffi::{NativePointColumn, NativeTextColumn};
use crate::native_catalog::Catalog;
use crate::native_query::{wire_type, QueryError};
use crate::native_transaction::Statement;
use sql_logical_plan::{
    Expression, RelationId,
    ValueRef,
};

pub(crate) fn plan(
    catalog: &mut Catalog<'_>, [outer, inner]: [crate::select::Input; 2],
    bound: sql_logical_plan::LogicalQuery<'_>,
) -> Result<Plan, QueryError> {
    let optimized = sql_optimizer::optimize_join(
        bound, inner.key_id.ok_or(QueryError::Unsupported)?, |primary, column| {
            for fact in catalog.indexes(&inner.table)? {
                if let Some(index) = Statement::index_storage(catalog, fact, primary)?
                    .filter(|index| index.key_column == column)
                {
                    return Ok::<_, QueryError>(Some(index));
                }
            }
            Ok(None)
        },
    )?;
    let sql_codegen::GeneratedQuery { root, projection } =
        sql_codegen::generate(optimized, [(outer.table, &outer.slots), (inner.table, &inner.slots)])?;
    let ReadSource::Join(join) = &root.input.input else { return Err(QueryError::Unsupported) };
    let mut fields = Vec::with_capacity(projection.len());
    for (slot, item) in projection.into_iter().enumerate() {
        let column = root.input.project.output.column(slot).ok_or(QueryError::Unsupported)?;
        let (kind, size, is_unsigned) = wire_type(column.ty)?;
        let (database, table, original_table) = match &item.expression {
            Expression::Column(ValueRef::Column(c)) => {
                let (table, alias) = if c.relation == RelationId(0) {
                    (&join.outer, &outer.alias)
                } else {
                    (&join.inner, &inner.alias)
                };
                let (db, name) = table.names();
                (db.to_vec(), alias.clone(), name.to_vec())
            }
            _ => (Vec::new(), Vec::new(), Vec::new()),
        };
        fields.push(NativeTextColumn {
            kind,
            is_unsigned,
            field: NativePointColumn {
                database,
                table,
                original_table,
                name: item.display_name.into_owned(),
                original_name: item.source_name.into_owned(),
                size,
                nullable: column.nullable,
            },
        });
    }
    Ok(Plan { root, fields })
}
