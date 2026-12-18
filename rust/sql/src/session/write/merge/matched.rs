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

//! Bind the matched join once for all its WHEN arms. Each arm has its
//! own target types and RETURNING captures. Project just its inputs after
//! the guard has selected it, without reevaluating the join or the guard.
use super::{Access, WritePlan};
use crate::session::ReadPlan;
use crate::write::{ModifyTarget, WriteInput};
use crate::{QuerySource, WriteSource};
use binding::state::Parameters;
use std::sync::Arc;

type Projection = Vec<Arc<scalar::PhysicalExpr>>;

pub(in crate::session::write) struct MatchedJoin {
    pub(super) read: ReadPlan,
    pub(super) arms: Vec<Option<Projection>>,
}

impl WritePlan {
    pub(in crate::session::write) fn compile_merge(
        access: &Access<'_>,
        write: WriteSource<'_>,
        types: Parameters<'_>,
        first: &parser::Node,
        rest: &[parser::Node],
    ) -> error::Result<Self> {
        let selection = write.node.merge_match_query();
        let mut inputs = Vec::new();
        let mut compile = |node: &parser::Node| {
            let matched = matches!(
                node.kind(),
                parser::NodeKind::Update | parser::NodeKind::Delete
            ) && !node.missing_merge_source();
            inputs.push((selection.is_some() && matched).then(Vec::new));
            Self::compile_action(
                access,
                WriteSource { node, ..write },
                types,
                inputs.last_mut().unwrap().as_mut(),
            )
        };
        // Bind and authorize every action before choosing any candidates.
        let mut plan = compile(first)?;
        plan.actions = rest.iter().map(compile).collect::<error::Result<_>>()?;
        if let Some(join) = &mut plan.join {
            for action in &plan.actions {
                if let Some(other) = &action.join {
                    join.include(other);
                }
            }
        }
        if let (Some(node), ModifyTarget::Table(id)) = (selection, &plan.target.table) {
            let table = access.resolve(id)?;
            if plan.children.is_empty() && !table.is_partitioned() {
                if let Some(column) = crate::rows::heap_locator(&table) {
                    plan.matched = MatchedJoin::bind(
                        access,
                        QuerySource {
                            node,
                            ..write.into()
                        },
                        types,
                        column,
                        inputs,
                    )?;
                }
            }
        }
        Ok(plan)
    }
}

impl MatchedJoin {
    fn bind(
        access: &Access<'_>,
        source: QuerySource<'_>,
        types: Parameters<'_>,
        column: catalog_types::Column,
        inputs: Vec<Option<Vec<query::Expr>>>,
    ) -> error::Result<Option<Box<Self>>> {
        fn uses_query(expr: &query::Expr) -> bool {
            matches!(expr, query::Expr::Subquery { .. }) || expr.any_child(uses_query)
        }
        // A scalar subquery belongs to its arm's query namespace. Keep
        // that plan intact rather than copying a query-local subplan ID.
        if inputs.iter().flatten().flatten().any(uses_query) {
            return Ok(None);
        }
        let resolver = access.resolver()?;
        let mut analyzed = crate::select::analyze_select(
            resolver,
            b"",
            source,
            crate::select::SelectPurpose::WriteSource(types),
            || Ok(access),
        )?;
        let output = &mut analyzed.query.projection;
        output[0].sql_type = Some(column.column_type.sql_type.clone());
        analyzed.write_input = Some(WriteInput::Heap {
            column,
            inherited: false,
        });
        let mut captured = Vec::new();
        let mut arms = Vec::with_capacity(inputs.len());
        for fields in inputs {
            let Some(fields) = fields else {
                arms.push(None);
                continue;
            };
            let mut projection = Vec::with_capacity(fields.len());
            for mut expression in fields {
                expression.substitute_columns(&mut |mut var, level| {
                    if level != 0 {
                        return None;
                    }
                    let slot = captured.iter().position(|v| v == &var).unwrap_or_else(|| {
                        captured.push(var.clone());
                        output.push(query::TargetEntry {
                            sql_type: Some(var.column_type.sql_type.clone()),
                            expression: query::Expr::Column(query::ColumnRef::Column(var.clone())),
                            source_name: Default::default(),
                            original_name: None,
                            display_name: Default::default(),
                            from_star: false,
                            explicit_alias: false,
                            parameter_template: None,
                        });
                        captured.len() - 1
                    });
                    var.relation = query::RelationIndex(0);
                    var.identity = query::ColumnIdentity::Output(query::OutputOrdinal(2 + slot));
                    Some(query::Expr::Column(query::ColumnRef::Column(var)))
                });
                projection.push(codegen::row_expression(
                    &expression,
                    &vec![0; output.len()],
                )?);
            }
            arms.push(Some(projection));
        }
        let read = analyzed.plan(resolver)?;
        Ok(Some(Box::new(Self { read, arms })))
    }
}
