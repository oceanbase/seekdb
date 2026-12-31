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

type Projection = Vec<Arc<physical_expr::PhysicalExpr>>;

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
        let pair = write.node.simple_merge_equality();
        let joined = if pair {
            write.node.merge_joined_source().and_then(|node| {
                super::pair::Joined::bind(access, QuerySource { node: &node, ..write.into() }, types)
            })
        } else { None };
        let mut aliases = std::collections::BTreeMap::new();
        let mut arms = Vec::new();
        let mut inputs = Vec::new();
        let compile = |node: &parser::Node| {
            let matched = matches!(
                node.kind(),
                parser::NodeKind::Update | parser::NodeKind::Delete
            ) && !node.missing_merge_source();
            let mut capture = super::Capture { aliases: std::mem::take(&mut aliases), fields: Vec::new(), pair, arm: None, joined: joined.clone(), single: rest.is_empty() };
            let mut action = Self::compile_action(
                access,
                WriteSource { node, ..write },
                types,
                (pair || ((selection.is_some() || rest.is_empty() || write.settings.explain_write.is_some()) && matched)).then_some(&mut capture),
                &[],
            )?;
            if let Some(terms) = &mut action.target.terms {
                if let Some(target) = write.node.merge_names().first() {
                    terms.alias = Some(std::str::from_utf8(target.as_text())?.to_owned());
                }
            }
            aliases = capture.aliases;
            arms.push(capture.arm);
            inputs.push(matched.then_some(capture.fields));
            Ok::<_, error::Error>(action)
        };
        // Bind and authorize every action before choosing any candidates.
        let query::BoundMerge { first: mut plan, remaining } =
            query::BoundMerge::try_bind(first, rest, compile)?;
        plan.actions = remaining;
        if let Some(arms) = arms.into_iter().collect::<Option<Vec<_>>>() {
            plan.pair = super::PairJoin::plan(access, arms)?.map(Box::new);
            if plan.pair.is_some() { return Ok(plan); }
        }
        if let Some(node) = selection {
            let target = match &plan.target.table {
                ModifyTarget::View(view) => WriteInput::View(view.metadata.clone()),
                ModifyTarget::Table(id) => {
                    let table = access.resolve(id)?;
                    if !plan.children.is_empty() || table.is_partitioned() {
                        return Ok(plan);
                    }
                    let column = match table.codec().primary_slots() {
                        [slot] => table.codec().columns()[*slot].clone(),
                        _ => return Ok(plan),
                    };
                    WriteInput::Key {
                        columns: vec![column],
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
                &mut plan,
            )?;
        }
        Ok(plan)
    }
}

impl MatchedJoin {
    pub(in crate::session::write) fn charge_programs(&self, storage: &mut crate::select::PlanStorage<'_>) {
        // The first matched action owns the shared read's EXPLAIN entry.
        // The join keeps a separate projection for each matched action.
        storage.fixed(size_of_val(self) - size_of_val(&self.read));
        for projection in storage.vector(&self.arms).iter().flatten() {
            storage.expressions(projection);
        }
    }

    fn bind(
        access: &Access<'_>,
        source: QuerySource<'_>,
        types: Parameters<'_>,
        target: WriteInput,
        inputs: Vec<Option<Vec<query::Expr>>>,
        plan: &mut WritePlan,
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
            WriteInput::Projected => None,
            WriteInput::Key { columns, .. } => {
                output[0].sql_type = Some(columns[0].column_type.sql_type.clone());
                None
            }
            WriteInput::View(view) => Some(view.columns.len()),
        };
        analyzed.write_input = Some(target);
        let fixed = output.len();
        let mut slots = Vec::new();
        let mut captured = Vec::new();
        let mut arms = Vec::with_capacity(inputs.len());
        for fields in inputs {
            let Some(fields) = fields else {
                arms.push(None);
                continue;
            };
            let mut projection = Vec::with_capacity(fields.len());
            for mut expression in fields {
                expression.substitute_columns(&mut |var, level| {
                    (level == 0)
                        .then(|| super::super::capture_column(var, &mut captured, output, fixed))
                });
                slots.resize(output.len(), 0);
                projection.push(plan_builder::build_row_expression(&expression, &slots)?);
            }
            arms.push(Some(projection));
        }
        let options = source.settings.explain_write;
        let (read, origins) = crate::session::explain::Origins::nested(resolver, analyzed, options.is_some())?;
        if let (Some(options), Some(origins)) = (options, origins) {
            // One selector is executed for all matched arms. Replace their
            // private observations with the shared read on its first owner.
            let mut shared = Some(Box::new(crate::session::WriteSourcePlan::new(
                origins, options, access, &[], false,
            )?));
            let actions = std::iter::once(&mut plan.target).chain(plan.actions.iter_mut().map(|p| &mut p.target));
            for (target, arm) in actions.zip(&arms) {
                if arm.is_some() {
                    target.terms.as_mut().ok_or_else(sql_error::invalid_row)?.source = shared.take();
                }
            }
        }
        Ok(Some(Box::new(Self {
            read,
            arms,
            old_width,
        })))
    }

    pub(super) fn project(
        &self,
        chunk: &column_batch::DataChunk,
        layout: &sql_types::RowLayout,
        input: &column_batch::RowMaterializer<'_>,
        position: usize,
        workspace: &physical_expr::ExpressionWorkspace,
        parameters: &[ScalarValue],
        eval: physical_expr::EvalContext<'_>,
    ) -> error::Result<Option<(usize, Vec<ScalarValue>)>> {
        let choice = chunk
            .value(layout, position, 1)
            .map_err(physical_expr::Error::from)?
            .as_i64()
            .map_err(physical_expr::Error::from)?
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
            fields.push(chunk.value(layout, position, 0).map_err(physical_expr::Error::from)?);
        }
        // Bind just the selected position. Only this arm's expressions read
        // their input columns and evaluate assignments or captured values.
        let evaluation = workspace.position(chunk, position, parameters, eval, eval.column_cache())?;
        for expr in exprs {
            fields.push(evaluation.value(expr)?);
        }
        if let Some(width) = self.old_width {
            let split = layout.len().checked_sub(width).ok_or_else(sql_error::invalid_row)?;
            input.append(position, split..layout.len(), &mut fields).map_err(physical_expr::Error::from)?;
        }
        Ok(Some((action, fields)))
    }
}
