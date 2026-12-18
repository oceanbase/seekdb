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
use super::{Access, ScalarValue, WritePlan};
use crate::session::ReadPlan;
use crate::write::{ModifyTarget, WriteInput};
use crate::{QuerySource, WriteSource};
use binding::state::Parameters;
use std::sync::Arc;

type Projection = Vec<Arc<scalar::PhysicalExpr>>;

pub(in crate::session::write) struct MatchedJoin {
    pub(super) read: ReadPlan,
    pub(super) arms: Vec<Option<Projection>>,
    old_width: Option<usize>,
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
            let mut capture = (selection.is_some() && matched).then(Vec::new);
            let action = Self::compile_action(
                access,
                WriteSource { node, ..write },
                types,
                capture.as_mut(),
            )?;
            inputs.push(capture);
            Ok::<_, error::Error>(action)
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
        if let Some(node) = selection {
            let target = match &plan.target.table {
                ModifyTarget::View(view) => WriteInput::View(view.metadata.clone()),
                ModifyTarget::Table(id) => {
                    let table = access.resolve(id)?;
                    if !plan.children.is_empty() || table.is_partitioned() {
                        return Ok(plan);
                    }
                    let Some(column) = crate::rows::heap_locator(&table) else {
                        return Ok(plan);
                    };
                    WriteInput::Heap {
                        column,
                        inherited: false,
                    }
                }
            };
            plan.matched = MatchedJoin::bind(
                access,
                QuerySource {
                    node,
                    ..write.into()
                },
                types,
                target,
                inputs,
            )?;
        }
        Ok(plan)
    }
}

impl MatchedJoin {
    fn bind(
        access: &Access<'_>,
        source: QuerySource<'_>,
        types: Parameters<'_>,
        target: WriteInput,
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
        let old_width = match &target {
            WriteInput::Heap { column, .. } => {
                output[0].sql_type = Some(column.column_type.sql_type.clone());
                None
            }
            WriteInput::View(view) => Some(view.columns.len()),
        };
        analyzed.write_input = Some(target);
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
        Ok(Some(Box::new(Self {
            read,
            arms,
            old_width,
        })))
    }

    pub(super) fn project(
        &self,
        row: &[ScalarValue],
        parameters: &[ScalarValue],
        eval: scalar::EvalContext<'_>,
    ) -> error::Result<Option<(usize, Vec<ScalarValue>)>> {
        let choice = row
            .get(1)
            .ok_or_else(sql_error::invalid_row)?
            .as_i64()
            .map_err(scalar::Error::from)?
            .ok_or_else(sql_error::invalid_row)?;
        if choice == 0 {
            return Ok(None);
        }
        let action = choice as usize - 1;
        let exprs = self
            .arms
            .get(action)
            .and_then(Option::as_ref)
            .ok_or_else(sql_error::invalid_row)?;
        let mut fields = Vec::with_capacity(exprs.len() + self.old_width.unwrap_or(1));
        if self.old_width.is_none() {
            fields.push(row[0].clone());
        }
        for expr in exprs {
            fields.push(expr.evaluate_with_values(row, parameters, eval)?);
        }
        if let Some(width) = self.old_width {
            let split = row
                .len()
                .checked_sub(width)
                .ok_or_else(sql_error::invalid_row)?;
            fields.extend_from_slice(&row[split..]);
        }
        Ok(Some((action, fields)))
    }
}
