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

//! Compile a rule graph before opening any inputs. Nodes refer to their
//! parent plan by index. The rewriter owns ordering, recursion and counts.
use super::{
    Access, AfterQueue, ExecContext, MutationInput, Reply, RuleScope, Session, Target, WritePlan, WriteResult, Writer,
};
use crate::rows::{DeferredChecks, RowInput, RuleRows};
use crate::write::{ModifyTarget, WriteView};
use query::{dml_rule::OLD, ColumnRef, Expr, Var};
use rewrite::write::{self, Statement};
use std::sync::Arc;
use values::ScalarValue;

type Program = Arc<physical_expr::PhysicalExpr>;
type Event = Statement<usize, catalog::RuleAction>;

const REWRITER: rewrite::Rewriter<error::Error> = rewrite::Rewriter::new(|failure| {
    use sql_error::{Diagnostic, SqlState};
    match failure {
        rewrite::Failure::Recursion => {
            Diagnostic::error(SqlState::INVALID_OBJECT_DEFINITION, "infinite recursion detected in rules for relation")
        }
        rewrite::Failure::Limit => Diagnostic::error(SqlState::PROGRAM_LIMIT_EXCEEDED, "rule expansion limit exceeded"),
    }
    .into()
});

struct Field {
    old: bool,
    value: Program,
}

impl Field {
    fn bind(access: &Access<'_>, plan: &WritePlan, refs: Vec<Var>) -> error::Result<Vec<Self>> {
        let resolver = access.resolver()?;
        let table = access.resolve(plan.target.table.stored()?)?;
        let ids: Vec<_> = table.codec().columns().iter().map(|c| c.id).collect();
        let new = resolver.rule_new_columns(&table)?;
        refs.into_iter()
            .map(|mut var| {
                let old = var.relation == OLD;
                var.relation = query::dml_rule::TARGET;
                let mut expr = Expr::Column(ColumnRef::Column(var));
                let columns = if old { table.virtual_columns() } else { &new };
                columns.expand_row(&mut expr);
                for oid in expr.called_functions() {
                    resolver.require_execute(oid)?;
                }
                Ok(Self { old, value: plan_builder::build_row_expression(&expr, &ids)? })
            })
            .collect()
    }

    fn evaluate(&self, writer: &Writer<'_>, old: &[ScalarValue], new: &[ScalarValue]) -> error::Result<ScalarValue> {
        writer.session.evaluate_rule(writer.tx, &self.value, if self.old { old } else { new })
    }
}

pub(crate) struct ImageTest {
    fields: Vec<Field>,
    test: Program,
}

impl ImageTest {
    fn bind(access: &Access<'_>, parent: &WritePlan, mut expr: Expr) -> error::Result<Self> {
        let fields = Field::bind(access, parent, write::capture_condition(&mut expr))?;
        for oid in expr.called_functions() {
            access.resolver()?.require_execute(oid)?;
        }
        let ids: Vec<_> = (1..=fields.len() as u64).collect();
        Ok(Self { fields, test: plan_builder::build_row_expression(&expr, &ids)? })
    }

    pub(crate) fn matches(&self, writer: &Writer<'_>, old: &[ScalarValue], new: &[ScalarValue]) -> error::Result<bool> {
        let row = self.fields.iter().map(|f| f.evaluate(writer, old, new)).collect::<error::Result<Vec<_>>>()?;
        Ok(writer.session.evaluate_rule(writer.tx, &self.test, &row)? == ScalarValue::boolean(true))
    }
}

pub(crate) struct Projection {
    condition: Option<ImageTest>,
    fields: Vec<Field>,
}

impl Projection {
    pub(crate) fn project(
        &self,
        writer: &Writer<'_>,
        old: &[ScalarValue],
        new: &[ScalarValue],
    ) -> error::Result<Option<Vec<ScalarValue>>> {
        if let Some(test) = &self.condition {
            if !test.matches(writer, old, new)? {
                return Ok(None);
            }
        }
        self.fields.iter().map(|f| f.evaluate(writer, old, new)).collect::<error::Result<_>>().map(Some)
    }
}

struct Action {
    plan: WritePlan,
    input: Option<(usize, Arc<Projection>)>,
}

struct Command {
    index: usize,
    can_set_tag: bool,
    exclusions: Vec<ImageTest>,
}

#[derive(Default)]
pub(super) struct Batch {
    actions: Vec<Action>,
    commands: Vec<Command>,
}

/// Event columns use the namespace of the view where the rule was
/// declared. Project only those columns through the inner views. The
/// destination of an UPDATE or DELETE keeps its own namespace.
fn map_view_rule(rule: &mut catalog::WriteRule, views: &[WriteView]) -> error::Result<()> {
    let mut invalid = false;
    let mut project = |expr: &mut Expr| {
        expr.substitute_columns(&mut |var, _| {
            if var.relation == query::dml_rule::TARGET {
                return None;
            }
            let Some(mut field) = var.catalog_id().and_then(|id| WriteView::base_field(views, id.0)) else {
                invalid = true;
                return None;
            };
            field.substitute_columns(&mut |mut column, _| {
                column.relation = var.relation;
                Some(Expr::Column(ColumnRef::Column(column)))
            });
            Some(field)
        });
    };
    if let Some(expr) = &mut rule.condition {
        project(expr);
    }
    for action in &mut rule.actions {
        action.statement.for_each_expr_mut(&mut project);
    }
    if invalid {
        return Err(sql_error::unsupported());
    }
    Ok(())
}

impl Batch {
    fn event(access: &Access<'_>, plan: &WritePlan, target: usize) -> error::Result<Option<Event>> {
        let ModifyTarget::Table(id) = &plan.target.table else { return Ok(None) };
        let base = access.resolve(id)?;
        let kind = plan.target.kind;
        if !base.has_rules && plan.target.views.is_empty() {
            return Ok(None);
        }
        let resolver = access.resolver()?;
        let mut relation = base.oid();
        let mut rules = if base.has_rules { resolver.dml_rules(relation, kind)? } else { Vec::new() };
        for (index, view) in plan.target.views.iter().enumerate() {
            relation = view.metadata.id;
            let mut layer = resolver.dml_rules(relation, kind)?;
            for rule in &mut layer {
                map_view_rule(rule, &plan.target.views[..=index])?;
            }
            // A redirect reaches the base via its action, never twice.
            if layer.iter().any(query::DmlRule::replaces_original) {
                rules.clear();
            }
            rules.extend(layer);
        }
        Ok((!rules.is_empty()).then_some(Statement { relation, target, kind, rules }))
    }

    fn plan<'a>(&'a self, root: &'a WritePlan, index: usize) -> &'a WritePlan {
        if index == 0 {
            root
        } else {
            &self.actions[index - 1].plan
        }
    }

    pub(super) fn bind(root: &WritePlan, access: &Access<'_>, scope: RuleScope) -> error::Result<Option<Box<Self>>> {
        let Some(event) = Self::event(access, root, 0)? else { return Ok(None) };
        if scope != RuleScope::Statement
            || root.merging
            || root.conflict.is_some()
            || !root.children.is_empty()
            || root.returning.is_some() && event.rules.iter().any(query::DmlRule::replaces_original)
        {
            return Err(sql_error::unsupported());
        }
        let mut batch = Box::<Self>::default();
        let products = REWRITER.write(event, |&index, condition, mut rule| {
            let parent = batch.plan(root, index);
            let table = access.action_table(&rule)?;
            let refs = write::capture_images(&mut rule.statement);
            let input = if refs.is_empty() && condition.is_none() {
                None
            } else {
                let condition = condition.cloned().map(|c| ImageTest::bind(access, parent, c)).transpose()?;
                let fields = Field::bind(access, parent, refs)?;
                Some((index, Arc::new(Projection { condition, fields })))
            };
            let resolver = access.resolver()?;
            let mut calls = std::collections::BTreeSet::new();
            rule.statement.for_each_expr_mut(|expr| calls.extend(expr.called_functions()));
            for oid in calls {
                resolver.require_execute(oid)?;
            }
            if let Some(grants) = &table.access {
                crate::write::check_write_columns(grants, &rule.statement, &table.catalog)?;
            }
            let kind = rule.statement.kind();
            let operation = crate::write::lower_bound(resolver, None, kind, table, rule.statement, false)?;
            let mut plan = WritePlan::single(operation, Vec::new());
            plan.check_rule_scope(access, RuleScope::Statement)?;
            let target = batch.actions.len() + 1;
            let child = Self::event(access, &plan, target)?.unwrap_or(Statement {
                relation: rule.target,
                target,
                kind,
                rules: Vec::new(),
            });
            batch.actions.push(Action { plan, input });
            Ok(child)
        })?;
        for product in products {
            let index = product.target;
            let plan = batch.plan(root, index);
            let exclusions = product
                .exclusions
                .into_iter()
                .map(|expr| ImageTest::bind(access, plan, expr))
                .collect::<error::Result<_>>()?;
            batch.commands.push(Command { index, can_set_tag: product.can_set_tag, exclusions });
        }
        Ok(Some(batch))
    }

    fn inputs(
        &self,
        root: &WritePlan,
        index: usize,
        access: &Access<'_>,
        writer: &mut Writer<'_>,
        input: MutationInput<'_>,
        control: ExecContext<'_>,
    ) -> error::Result<Option<Vec<Vec<ScalarValue>>>> {
        let Some((parent, projection)) = &self.actions[index - 1].input else { return Ok(None) };
        let plan = self.plan(root, *parent);
        let images;
        let input = if *parent == 0 {
            input
        } else {
            images = self.inputs(root, *parent, access, writer, input, control)?;
            MutationInput { images: images.as_deref(), ..Default::default() }
        };
        let table = access.resolve(plan.target.table.stored()?)?;
        let mut captured = RowInput::Capture { projection: projection.clone(), rows: Vec::new() };
        let mut rows = RuleRows {
            metrics: None,
            writer,
            target: &table,
            input: &mut captured,
            delete_key: plan.target.delete_key,
        };
        let calls = super::super::functions::Calls::new(rows.writer.session, access);
        calls.evaluate(|eval| {
            plan.for_inputs(access, Target::Table(&table), input, eval, control, None, None, |params| {
                executor::WriteState {
                    operation: &plan.target.operation, writer: &mut rows, storage: &table, eval, control,
                }.execute(params, input.batch)
            })
        })?;
        let RowInput::Capture { rows, .. } = captured else { unreachable!() };
        Ok(Some(rows))
    }

    pub(super) fn execute(
        mut self,
        session: &Session,
        access: &Access<'_>,
        writer: &mut Writer<'_>,
        control: ExecContext<'_>,
        pending: &mut DeferredChecks,
        after: &mut AfterQueue,
        root: &mut WritePlan,
        input: MutationInput<'_>,
    ) -> error::Result<WriteResult> {
        let tag = root.target.kind.command_tag();
        let mut result = WriteResult { reply: Reply::Command(tag, Some(0)), returned: None, settings: None };
        for command in std::mem::take(&mut self.commands) {
            control.check()?;
            if command.index == 0 {
                writer.exclusions = command.exclusions;
                let original = session.run_product(access, writer, control, pending, after, root, input);
                writer.exclusions.clear();
                result = original?;
            } else {
                std::mem::take(after).finish(access, writer, pending)?;
                let mut nested = writer.nested();
                let images = self.inputs(root, command.index, access, &mut nested, input, control)?;
                nested.exclusions = command.exclusions;
                let plan = &mut self.actions[command.index - 1].plan;
                let args = MutationInput { images: images.as_deref(), ..Default::default() };
                let mut queue = AfterQueue::default();
                let action = session.run_product(access, &mut nested, control, pending, &mut queue, plan, args)?;
                queue.finish(access, &nested, pending)?;
                if command.can_set_tag {
                    result.reply = action.reply;
                }
            }
        }
        Ok(result)
    }
}
