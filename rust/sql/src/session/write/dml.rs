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

//! Compile an already expanded rule graph, then execute commands in rewrite order.
mod adapter;

use super::{
    Access, AfterQueue, ExecContext, MutationInput, Reply, RuleScope, Session, Target, WritePlan, WriteResult, Writer,
};
use crate::rows::{DeferredChecks, RowInput, RuleRows};
use crate::write::WriteTable;
use rewrite::write::{self, Target as RuleTarget};
use std::sync::Arc;
use values::ScalarValue;

type Program = Arc<physical_expr::PhysicalExpr>;

struct Field {
    old: bool,
    value: Program,
}

impl Field {
    fn bind(access: &Access<'_>, plan: &WritePlan, refs: Vec<write::Field>) -> error::Result<Vec<Self>> {
        let resolver = access.resolver()?;
        let table = access.resolve(plan.target.table.stored()?)?;
        let ids: Vec<_> = table.codec().columns().iter().map(|c| c.id).collect();
        let new = resolver.rule_new_columns(&table)?;
        refs.into_iter()
            .map(|write::Field { old, mut expr }| {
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
    fn bind(access: &Access<'_>, parent: &WritePlan, test: write::Test) -> error::Result<Self> {
        let fields = Field::bind(access, parent, test.fields)?;
        let expr = test.expr;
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

// Collect dependencies after expanding generated columns. Both row rules
// and the ordered action graph must skip unused volatile assignments.
pub(super) fn new_slots<'a>(fields: impl Iterator<Item = (bool, &'a Program)>) -> std::collections::BTreeSet<usize> {
    let mut slots = std::collections::BTreeSet::new();
    for (old, value) in fields {
        if !old {
            value.visit_inputs(&mut |slot| {
                slots.insert(slot.0);
            });
        }
    }
    slots
}

pub(crate) struct Projection {
    new_slots: std::collections::BTreeSet<usize>,
    omitted: write::OmittedColumns,
    tests: Vec<ImageTest>,
    fields: Vec<Field>,
}

impl Projection {
    fn new(tests: Vec<ImageTest>, fields: Vec<Field>, omitted: write::OmittedColumns) -> Self {
        let inputs = fields.iter().chain(tests.iter().flat_map(|test| &test.fields));
        let new_slots = new_slots(inputs.map(|field| (field.old, &field.value)));
        Self { new_slots, omitted, tests, fields }
    }

    pub(crate) fn needs_assignment(&self, row: usize, slot: usize, column: u64) -> bool {
        self.new_slots.contains(&slot) && !self.omitted.contains(row, column)
    }

    pub(crate) fn project(
        &self,
        writer: &Writer<'_>,
        old: &[ScalarValue],
        new: &[ScalarValue],
    ) -> error::Result<Option<Vec<ScalarValue>>> {
        for test in &self.tests {
            if !test.matches(writer, old, new)? {
                return Ok(None);
            }
        }
        self.fields.iter().map(|f| f.evaluate(writer, old, new)).collect::<error::Result<_>>().map(Some)
    }
}

enum ActionInput {
    Once(Option<ImageTest>),
    Rows { parent: RuleTarget, projection: Arc<Projection> },
}

struct Action {
    plan: WritePlan,
    input: ActionInput,
}

struct Command {
    target: RuleTarget,
    can_set_tag: bool,
    exclusions: Vec<ImageTest>,
}

pub(super) struct Batch {
    actions: Vec<Action>,
    commands: Vec<Command>,
    replaces_original: bool,
}

impl Batch {
    fn plan<'a>(&'a self, root: &'a WritePlan, target: RuleTarget) -> &'a WritePlan {
        match target {
            RuleTarget::Root => root,
            RuleTarget::Action(index) => &self.actions[index].plan,
        }
    }

    pub(super) fn validate(&self, root: &WritePlan, scope: RuleScope) -> error::Result<()> {
        if scope != RuleScope::Statement
            || root.merging
            || root.conflict.is_some()
            || !root.children.is_empty()
            || root.returning.is_some() && self.replaces_original
        {
            return Err(sql_error::unsupported());
        }
        Ok(())
    }

    fn compile(
        root: &WritePlan,
        access: &Access<'_>,
        expansion: write::Expansion<WriteTable<crate::rows::BindingId>>,
    ) -> error::Result<Box<Self>> {
        let mut batch = Box::new(Self {
            actions: Vec::with_capacity(expansion.actions.len()),
            commands: Vec::with_capacity(expansion.commands.len()),
            replaces_original: expansion.replaces_original,
        });
        for action in expansion.actions {
            let parent = batch.plan(root, action.parent);
            let bind = |test| ImageTest::bind(access, parent, test);
            let input = match action.input {
                write::ActionInput::Once(filter) => ActionInput::Once(filter.map(bind).transpose()?),
                write::ActionInput::Rows { tests, fields } => {
                    let tests = tests.into_iter().map(bind).collect::<error::Result<_>>()?;
                    let fields = Field::bind(access, parent, fields)?;
                    ActionInput::Rows {
                        parent: action.parent,
                        projection: Arc::new(Projection::new(tests, fields, action.omitted)),
                    }
                }
            };
            let operation = crate::write::lower_bound(
                access.resolver()?,
                None,
                action.statement.kind(),
                action.table,
                action.statement,
                false,
            )?;
            let mut plan = WritePlan::single(operation);
            plan.check_rule_scope(access, RuleScope::Statement)?;
            batch.actions.push(Action { plan, input });
        }
        for product in expansion.commands {
            let plan = batch.plan(root, product.target);
            let exclusions = product
                .exclusions
                .into_iter()
                .map(|expr| ImageTest::bind(access, plan, expr))
                .collect::<error::Result<_>>()?;
            batch.commands.push(Command { target: product.target, can_set_tag: product.can_set_tag, exclusions });
        }
        Ok(batch)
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
        let (parent, projection) = match &self.actions[index].input {
            ActionInput::Once(filter) => {
                if let Some(test) = filter {
                    if !test.matches(writer, &[], &[])? {
                        return Ok(Some(Vec::new()));
                    }
                }
                return Ok(None);
            }
            ActionInput::Rows { parent, projection } => (parent, projection),
        };
        let plan = self.plan(root, *parent);
        let images;
        let input = match *parent {
            RuleTarget::Root => input,
            RuleTarget::Action(index) => {
                images = self.inputs(root, index, access, writer, input, control)?;
                MutationInput { images: images.as_deref(), ..Default::default() }
            }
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
        let RowInput::Capture { mut rows, .. } = captured else { unreachable!() };
        // A qualified independent UPDATE/DELETE needs a source match, but
        // multiple matches must not modify a destination tuple repeatedly.
        if projection.fields.is_empty() && self.actions[index].plan.target.kind != query::WriteKind::Insert {
            rows.truncate(1);
        }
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
            match command.target {
                RuleTarget::Root => {
                    writer.exclusions = command.exclusions;
                    let original = session.run_product(access, writer, control, pending, after, root, input);
                    writer.exclusions.clear();
                    result = original?;
                }
                RuleTarget::Action(index) => {
                    std::mem::take(after).finish(access, writer, pending)?;
                    // Advance only our own write horizon. The committed
                    // snapshot and rollback boundary belong to the statement.
                    let snapshot = writer.engine.statement_current_snapshot(writer.tx, writer.statement)?;
                    let mut nested = writer.nested();
                    nested.snapshot = &snapshot;
                    let images = self.inputs(root, index, access, &mut nested, input, control)?;
                    nested.exclusions = command.exclusions;
                    let plan = &mut self.actions[index].plan;
                    let args = MutationInput { images: images.as_deref(), ..Default::default() };
                    let mut queue = AfterQueue::default();
                    let action = session.run_product(access, &mut nested, control, pending, &mut queue, plan, args)?;
                    queue.finish(access, &nested, pending)?;
                    if command.can_set_tag {
                        result.reply = action.reply;
                    }
                }
            }
        }
        Ok(result)
    }
}

impl WritePlan {
    /// A projected source and a direct write share the same target pipeline.
    /// The source query is attached separately after target types are known.
    pub(super) fn lower(
        access: &Access<'_>,
        source: crate::WriteSource<'_>,
        table: WriteTable<crate::rows::BindingId>,
        bound: query::BoundWrite,
    ) -> error::Result<Self> {
        let expansion = crate::REWRITER.expand_rules(access, &table, &bound)?;
        let operation = crate::write::lower_action(access.resolver()?, source, bound.kind(), table, bound, false)?;
        let mut plan = Self::single(operation);
        if let Some(expansion) = expansion {
            plan.dml = Some(Batch::compile(&plan, access, expansion)?);
        }
        Ok(plan)
    }

    pub(super) fn projected_target(
        access: &Access<'_>,
        source: crate::WriteSource<'_>,
        types: binding::state::Parameters<'_>,
        resolve: impl FnOnce(
            crate::TableReference<'_>,
            &query::WriteKind,
        ) -> error::Result<WriteTable<crate::rows::BindingId>>,
    ) -> error::Result<Self> {
        let (table, bound) = crate::write::bind_target(access.resolver()?, source, types, resolve)?;
        Self::lower(access, source, table, bound)
    }
}
