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

//! Bind the output of the selected tree. No catalog access or path search.

use crate::PlanBuildError;
use crate::{lower, ColumnOrigins, PlanCatalog};
use optimizer::LogicalPlan;
use physical_plan::PhysicalPlan;
use query::{CatalogColumnId, ColumnRef, Expr, RelationIndex};
use sql_types::{ColumnDesc, SqlType};
use std::collections::BTreeMap;

pub struct OutputColumn {
    pub descriptor: ColumnDesc,
    pub source: Option<RelationIndex>,
    pub id: Option<CatalogColumnId>,
    pub display_length: Option<u32>,
    pub computed: bool,
    pub name: Vec<u8>,
    pub original_name: Vec<u8>,
}

pub struct BuiltQuery<T, I> {
    pub plan: PhysicalPlan<T, I>,
    pub startup: Vec<std::sync::Arc<physical_expr::PhysicalExpr>>,
    pub parameter_types: BTreeMap<usize, SqlType>,
    pub columns: Vec<OutputColumn>,
    pub origins: ColumnOrigins,
}

pub fn build_init<C: PlanCatalog>(
    plan: LogicalPlan<'_,C::Bindings>,
    catalog: &mut C,
    parallel: bool,
) -> Result<PhysicalPlan<C::Table, C::Index>, C::Error> {
    let (built, _) = lower::build(plan, catalog, parallel)?;
    Ok(built.plan)
}

/// Only the statement root can acquire a rejection gate or a debug worker.
/// Initialization plans have a separate entry point and cannot inherit these.
pub struct QueryOptions {
    pub parallel: bool,
}

pub fn build_query<C: PlanCatalog>(
    mut plan: LogicalPlan<'_,C::Bindings>,
    catalog: &mut C,
    options: QueryOptions,
) -> Result<BuiltQuery<C::Table, C::Index>, C::Error> {
    let mut parameter_types = plan.take_parameters();
    let statement = plan.statement();
    let startup = plan
        .startup()
        .iter()
        .map(|expression| expression_builder::build_row_expression(expression, &[]))
        .collect::<Result<Vec<_>, _>>()?;
    let (mut built, origins) = lower::build(plan, catalog, options.parallel)?;
    parameter_types.extend(built.parameter_types);
    let output = &built.plan.output;
    let columns = built.output_columns
        .into_iter()
        .enumerate()
        .map(|(slot, item)| {
            let descriptor = output
                .column(slot)
                .ok_or(PlanBuildError::Unsupported)?
                .clone();
            let id = match &item.expression {
                Expr::Column(ColumnRef::Column(column)) => column.catalog_id(),
                _ => None,
            };
            let display_length = match &item.expression {
                Expr::Predicate(_) => u32::try_from(item.expression.precision()).ok(),
                _ => None,
            };
            Ok(OutputColumn {
                descriptor,
                source: item.source_relation(),
                id,
                display_length,
                computed: !matches!(item.expression, Expr::Column(_) | Expr::OutputRef { .. }),
                name: item.display_name.into_owned(),
                original_name: item
                    .original_name
                    .map_or_else(Vec::new, |name| name.into_owned()),
            })
        })
        .collect::<Result<_, PlanBuildError>>()?;
    built.plan.root = lower::statement_root(built.plan.root, catalog, statement)?;
    Ok(BuiltQuery {
        plan: built.plan,
        startup,
        parameter_types,
        columns,
        origins,
    })
}
