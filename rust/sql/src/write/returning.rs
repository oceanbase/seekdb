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

use std::collections::BTreeSet;

use optimizer::plan::{ColumnOrigin, ColumnOrigins};
use sql_error::{Diagnostic, SqlState};
use sql_types::postgres::acl::Privileges;
use values::ScalarValue;

use crate::{SelectColumn, WriteTable};

pub(crate) struct Returning {
    pub columns: Vec<SelectColumn>,
    pub project: codegen::RowProjection,
}

impl Returning {
    pub fn compile<T>(
        mut query: query::Query<'_>,
        table: &WriteTable<T>,
        resolver: catalog::Resolver<'_, '_>,
    ) -> error::Result<Self> {
        if table.via_view || !query.subqueries.is_empty() {
            return Err(sql_error::unsupported());
        }
        let mut reads = BTreeSet::new();
        for item in &query.projection {
            if item.expression.contains_aggregate() {
                return Err(Diagnostic::error(
                    SqlState::GROUPING_ERROR,
                    "aggregate functions are not allowed in RETURNING",
                )
                .into());
            }
            if item.expression.contains_window() {
                return Err(Diagnostic::error(
                    SqlState::WINDOWING_ERROR,
                    "window functions are not allowed in RETURNING",
                )
                .into());
            }
            item.expression.read_columns(&mut reads);
        }
        if let Some(access) = &table.access {
            for id in reads {
                access.require(id, Privileges::SELECT)?;
            }
        }
        rewrite::expand_virtuals(
            &mut query,
            std::iter::once((table.catalog.id, &table.virtuals)),
        );
        for oid in query.called_functions() {
            resolver.require_execute(oid)?;
        }
        let project = codegen::project_row(&query.projection, &table.columns)?;
        let [query::RangeTableEntry::Table(source)] = query.relations.as_slice() else {
            return Err(sql_error::unsupported());
        };
        let origins = ColumnOrigins::SingleTable(ColumnOrigin {
            schema: table.catalog.schema.clone(),
            table: table.name.clone(),
            alias: source.alias.as_deref().unwrap_or(&table.name).to_vec(),
            primary_key: table.columns.iter().find(|c| c.primary).map(|c| c.id),
        });
        let columns = query
            .projection
            .into_iter()
            .zip(&project.columns)
            .map(|(item, desc)| crate::select::output_column(item, desc.clone(), &origins))
            .collect();
        Ok(Self { columns, project })
    }
}

pub(crate) struct RowOutput<'a> {
    pub plan: &'a Returning,
    pub params: &'a [ScalarValue],
    pub eval: scalar::EvalContext<'a>,
    pub rows: Option<&'a mut Vec<Vec<ScalarValue>>>,
    pub first: bool,
}

impl RowOutput<'_> {
    pub fn project(&mut self, row: &[ScalarValue]) -> error::Result<()> {
        let values = self
            .plan
            .project
            .expressions
            .iter()
            .map(|expr| expr.evaluate_with_values(row, self.params, self.eval))
            .collect::<Result<Vec<_>, _>>()?;
        if let Some(rows) = self.rows.as_mut() {
            if !self.first || rows.is_empty() {
                rows.push(values);
            }
        }
        Ok(())
    }
}
