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

//! Nonrecursive data-modifying WITH. Bind the complete command before
//! firing any trigger. A consumer starts before pulling its inputs and
//! unreferenced writes run to completion after the main command.
use physical_plan::OperatorKind;
use super::{
    Access, AfterQueue, ExecContext, ModifyTarget, MutationInput, ScalarValue, Session, WritePlan,
    WriteResult, Writer,
};
use crate::rows::{Binding, CommonRows, DeferredChecks};
use crate::session::{QueryRows, ReadPlan};
use crate::{QuerySource, WriteSource};
use binding::state::Parameters;
use physical_plan::{write::WriteOperation, Operator};
use executor::WriteBatch;
use std::mem;

mod membership;
mod description;
pub(in crate::session) use description::describe;
use description::Observation;
use crate::session::explain::{BufferReads, Plan, Summary};

pub(super) struct GroupPlan {
    pub plan: Plan,
    pub reads: Option<BufferReads>,
    pub summary: Option<Summary>,
}

pub(in crate::session) fn has_commands(query: QuerySource<'_>) -> bool {
    let clause = query.node.materialized_with_clause();
    // RECURSIVE permits forward references even without a working table.
    // Only actual recursive reads need the recursive evaluation path.
    membership::candidate(query) || clause.definitions().any(|d| d.query.as_query().is_none())
        && !(clause.is_recursive() && clause.definitions().any(|d| {
            d.query.as_query().is_some()
                && d.query.free_relations().iter().any(|n| n.as_text() == d.name.as_text())
        }))
}

#[derive(Clone, Copy, PartialEq)]
pub(super) enum Demand { Guard, Assignment }

pub(super) type Request<'a> = dyn Fn(Demand, &mut DeferredChecks, &mut AfterQueue)
    -> error::Result<Vec<CommonRows>> + 'a;

enum Operation {
    Read(Box<ReadPlan>),
    MergeRead(Box<ReadPlan>),
    Write { plan: Box<WritePlan> },
}

struct Command {
    inputs: Vec<usize>,
    operation: Operation,
    bindings: Vec<Binding>,
}

pub(super) enum Output {
    Read(QueryRows),
    Write(WriteResult),
}

impl Output {
    fn rows(self) -> error::Result<Vec<Vec<ScalarValue>>> {
        match self {
            Self::Read((_, rows)) => Ok(rows),
            Self::Write(write) if write.settings.is_none() => {
                Ok(write.returned.unwrap_or_default().1)
            }
            _ => Err(sql_error::unsupported()),
        }
    }

    fn append(result: &mut Option<Self>, part: Self) -> error::Result<()> {
        use crate::session::Reply;
        let Some(previous) = result else {
            *result = Some(part);
            return Ok(());
        };
        match (previous, part) {
            (Self::Read((_, rows)), Self::Read((_, more))) => rows.extend(more),
            (Self::Write(output), Self::Write(part)) => {
                let (Reply::Command(_, Some(count)), Reply::Command(_, Some(extra))) =
                    (&mut output.reply, part.reply)
                else {
                    return Err(sql_error::invalid_row());
                };
                *count += extra;
                if let Some((_, more)) = part.returned {
                    output
                        .returned
                        .as_mut()
                        .ok_or_else(sql_error::invalid_row)?
                        .1
                        .extend(more);
                }
                if part.settings.is_some() {
                    output.settings = part.settings;
                }
            }
            _ => return Err(sql_error::invalid_row()),
        }
        Ok(())
    }
}

impl Command {
    fn bind(
        scope: &Access<'_>,
        writer: Option<&Writer<'_>>,
        part: QuerySource<'_>,
        types: Parameters<'_>,
        observation: Option<&mut Observation>,
        membership: Option<(QuerySource<'_>, &mut [Command])>,
    ) -> error::Result<Self> {
        let inputs = part
            .node
            .cte_inputs()
            .into_iter()
            .filter_map(|name| scope.common.iter().position(|c| c.name == name))
            .collect();
        let operation = if part.node.as_query().is_some() {
            let resolver = scope.resolver()?;
            let bound = crate::select::analyze_select(resolver, b"", part, crate::select::SelectPurpose::Execute(types), || Ok(scope))?;
            let (mut planned, origins) = crate::session::explain::Origins::optimize_nested(resolver, bound, observation.is_some())?;
            if let Some((query, definitions)) = membership {
                if membership::optimize(scope, query, definitions, &mut planned.optimized).is_some() {
                    planned.rebind(scope)?;
                }
            }
            if let Some(observer) = observation {
                observer.read(origins.ok_or_else(sql_error::invalid_row)?);
            }
            Operation::Read(Box::new(planned.generate()?))
        } else if let Some(node) = part.node.merge_read() {
            let query = QuerySource { node, ..part };
            Operation::MergeRead(Box::new(match observation {
                Some(observer) => observer.merge_read(scope, query, types)?,
                None => crate::session::compile_read(scope, query, types)?,
            }))
        } else {
            let write = WriteSource {
                node: part.node,
                source: part.source,
                settings: part.settings,
            };
            let ranges = observation.as_ref().map_or(&[][..], |o| o.ranges.as_slice());
            let mut plan = if let Some(writer) = writer {
                writer.session.bind_mutation(scope, writer, write, types, ranges)?
            } else {
                WritePlan::compile_scoped(scope, write, types, ranges)?
            };
            if let Some(observer) = observation {
                observer.write(scope, &mut plan)?;
            }
            Operation::Write {
                plan: Box::new(plan),
            }
        };
        Ok(Self {
            inputs,
            operation,
            bindings: scope.bindings.take(),
        })
    }

    /// A filter or projection over one CTE can consume a row as soon as
    /// it is produced. Joins, sorts, aggregates and repeated references
    /// must see the complete input. Never split a conflict arbiter.
    fn consumes_row(&self, producer: usize) -> bool {
        if self.inputs.as_slice() != [producer] {
            return false;
        }
        let source = match &self.operation {
            Operation::Read(plan) => plan.as_ref(),
            Operation::Write { plan }
                if !plan.merging && matches!(plan.target.operation, WriteOperation::Insert { .. })
                        && plan.conflict.is_none() =>
            {
                let Some(source) = &plan.source else {
                    return false;
                };
                source
            }
            _ => return false,
        };
        let mut node = source.root();
        loop {
            match node {
                Operator { kind: OperatorKind::Projection { input, .. }, .. } | Operator { kind: OperatorKind::Filter { input, .. }, .. } => {
                    node = input
                }
                Operator { kind: OperatorKind::Scan { table, .. }, .. } => return table.common_slot() == Some(producer),
                _ => return false,
            }
        }
    }

    fn columns(&self) -> &[crate::SelectColumn] {
        match &self.operation {
            Operation::Read(plan) => plan.columns(),
            Operation::MergeRead(_) => &[],
            Operation::Write { plan, .. } => plan.columns(),
        }
    }

    fn begin(
        &mut self,
        access: &Access<'_>,
        writer: &Writer<'_>,
        pending: &mut DeferredChecks,
        after: &mut AfterQueue,
    ) -> error::Result<()> {
        let Operation::Write { plan, .. } = &self.operation else {
            return Ok(());
        };
        access.bindings.replace(mem::take(&mut self.bindings));
        let relation = match &plan.target.table {
            ModifyTarget::Table(id) => Some(access.resolve(id)?),
            ModifyTarget::View(_) => None,
        };
        let target = plan.target.table.destination(relation.as_ref())?;
        let _active = writer.session.use_relation(target.oid());
        after.begin(writer, target, &plan.events(target), pending)?;
        self.bindings = access.bindings.take();
        Ok(())
    }

    fn producer(
        &mut self,
        access: &Access<'_>,
        writer: &Writer<'_>,
        control: ExecContext<'_>,
        pending: &mut DeferredChecks,
        params: (Parameters<'_>, &[ScalarValue]),
    ) -> error::Result<Producer> {
        let Operation::Write { plan } = &self.operation else {
            return Ok(Producer::Whole);
        };
        if plan.merging || plan.conflict.is_some() || !plan.children.is_empty() {
            return Ok(Producer::Whole);
        }
        access.bindings.replace(mem::take(&mut self.bindings));
        let parameters = crate::relation_names::bind(access, params.0, params.1)?;
        let session = writer.session;
        let producer = if let Some(source) = &plan.source {
            // Joined updates have their own duplicate-target handling.
            if !matches!(plan.target.operation, WriteOperation::Insert { .. }) {
                Producer::Whole
            } else {
                let mut collect = |context: ExecContext<'_>| session.collect_plan(access, context, pending, source, &parameters, None);
                let (_, rows) = if let Some(input) = plan.target.terms.as_ref().and_then(|t| t.source.as_ref()) {
                    input.execute(access, source, &parameters, control, collect)?
                } else {
                    collect(control)?
                };
                Producer::Source(rows)
            }
        } else {
            match &plan.target.operation {
                WriteOperation::Insert { rows, .. } => Producer::Values(rows.len()),
                WriteOperation::Delete(input) | WriteOperation::Update { rows: input, .. } => {
                    let checks = Default::default();
                    let calls =
                        crate::session::functions::Calls::new(session, access).with_checks(&checks);
                    let mut nested = writer.nested();
                    let (images, retained) = calls.evaluate(|eval| match &plan.target.table {
                        ModifyTarget::Table(id) => {
                            let table = access.resolve(id)?;
                            let mut rows = plan.target.statement_rows(&mut nested, eval);
                            executor::read_images(
                                input,
                                &mut rows,
                                &table,
                                &parameters,
                                eval,
                                control,
                            )
                        }
                        ModifyTarget::View(view) => {
                            let mut rows = super::ViewRows {
                                terms: plan.target.terms.as_deref(),
                                writer: &mut nested,
                                access,
                                checks: &plan.target.checks,
                                eval,
                                control,
                                old: None,
                                captured: &[],
                            };
                            executor::read_images(
                                input,
                                &mut rows,
                                view,
                                &parameters,
                                eval,
                                control,
                            )
                        }
                    })?;
                    pending.append(checks.into_inner());
                    Producer::Images { rows: images, retained }
                }
            }
        };
        self.bindings = access.bindings.take();
        Ok(producer)
    }

    fn run(
        &mut self,
        access: &Access<'_>,
        writer: &mut Writer<'_>,
        control: ExecContext<'_>,
        pending: &mut DeferredChecks,
        after: &mut AfterQueue,
        params: (Parameters<'_>, &[ScalarValue]),
        input: MutationInput<'_>,
    ) -> error::Result<Output> {
        access.bindings.replace(mem::take(&mut self.bindings));
        let session = writer.session;
        let output = match &mut self.operation {
            Operation::Read(plan) => {
                Output::Read(session.collect_plan(access, control, pending, plan, params.1, None)?)
            }
            Operation::MergeRead(plan) => {
                Output::Write(session.run_merge_read(access, control, plan, params.1)?)
            }
            Operation::Write { plan } => {
                let parameters = crate::relation_names::bind(access, params.0, params.1)?;
                let start = plan.target.terms.as_ref().and_then(|terms| terms.timing.as_ref())
                    .map(|_| std::time::Instant::now());
                let result = session.run_mutation(
                    access,
                    writer,
                    control,
                    pending,
                    after,
                    plan,
                    MutationInput {
                        parameters: &parameters,
                        ..input
                    },
                )?;
                if let Some(start) = start {
                    let timing = plan.target.terms.as_mut().and_then(|terms| terms.timing.as_mut())
                        .ok_or_else(sql_error::invalid_row)?;
                    timing.batch(start.elapsed(), result.returned.as_ref().is_some_and(|(_, rows)| !rows.is_empty()));
                }
                Output::Write(result)
            }
        };
        self.bindings = access.bindings.take();
        Ok(output)
    }
}

/// Only split the producer when an input can flow into a consumer
/// immediately. A zero-row command still fires its statement triggers.
enum Producer {
    Whole,
    Values(usize),
    Images { rows: Vec<values::Row>, retained: Option<executor::Reservation> },
    Source(Vec<Vec<ScalarValue>>),
}

impl Producer {
    fn len(&self) -> usize {
        match self {
            Self::Whole => 1,
            Self::Values(count) => *count,
            Self::Images { rows, .. } => rows.len(),
            Self::Source(rows) => rows.len(),
        }
    }

    fn input(&self, index: usize) -> MutationInput<'_> {
        let mut input = MutationInput::default();
        if self.len() == 0 {
            input.batch = WriteBatch::Empty;
        } else {
            match self {
                Self::Whole => {}
                Self::Values(_) => input.batch = WriteBatch::Values(index),
                Self::Images { rows, .. } => input.batch = WriteBatch::Image(index, &rows[index]),
                Self::Source(rows) => input.source = Some(&rows[index]),
            }
        }
        input
    }
}

struct Results {
    common: Vec<CommonRows>,
    retained: usize,
    main: Option<Output>,
}

impl Results {
    /// Request a command and its dependencies once. The same worklist is
    /// used by the root, by conflict expressions and by the final drain.
    fn request(
        &mut self, start: usize, commands: &mut [Command], done: &mut [bool],
        access: &Access<'_>, writer: &Writer<'_>, control: ExecContext<'_>,
        pending: &mut DeferredChecks, after: &mut AfterQueue,
        params: (Parameters<'_>, &[ScalarValue]),
    ) -> error::Result<()> {
        let mut stack = vec![(start, false)];
        while let Some((index, ready)) = stack.pop() {
            if done[index] {
                continue;
            }
            control.check()?;
            if !ready {
                let command = &mut commands[index];
                let scope = access.with_common(&self.common[..index]);
                command.begin(&scope, writer, pending, after)?;
                stack.push((index, true));
                stack.extend(command.inputs.iter().rev().map(|&input| (input, false)));
                continue;
            }
            let mut chain = vec![index];
            let mut current = index;
            while let Some(&(next, true)) = stack.last() {
                if done[next] || !commands[next].consumes_row(current) {
                    break;
                }
                stack.pop();
                chain.push(next);
                current = next;
            }
            let mut execute = |after: &mut AfterQueue| {
                self.execute(
                    commands,
                    &chain,
                    access,
                    writer,
                    control,
                    pending,
                    after,
                    params,
                )
            };
            if chain.len() > 1 {
                after.streaming(execute)?;
            } else {
                execute(after)?;
            }
            for slot in chain {
                done[slot] = true;
            }
        }
        Ok(())
    }


    /// For a streaming chain expose just the current tuple to its next
    /// consumer, then retain all tuples once for any other references.
    fn execute(
        &mut self,
        commands: &mut [Command],
        chain: &[usize],
        access: &Access<'_>,
        writer: &Writer<'_>,
        control: ExecContext<'_>,
        pending: &mut DeferredChecks,
        after: &mut AfterQueue,
        params: (Parameters<'_>, &[ScalarValue]),
    ) -> error::Result<()> {
        let first = chain[0];
        // A consuming INSERT can modify the same relation as its input.
        // Preserve the order of their writes even without row triggers.
        let writes = chain[1..].iter().any(|&i| matches!(commands[i].operation, Operation::Write { .. }));
        let mut producer = if chain.len() > 1 && (writes || after.has_batches()) {
            let scope = access.with_common(&self.common[..first]);
            commands[first].producer(&scope, writer, control, pending, params)?
        } else {
            Producer::Whole
        };
        let mut saved = Vec::new();
        if producer.len() > 1 {
            saved.resize_with(chain.len(), Vec::new);
        }
        for index in 0..producer.len().max(1) {
            let mut input = producer.input(index);
            for &slot in chain {
                let scope = access.with_common(&self.common[..slot]);
                let output = commands[slot].run(
                    &scope,
                    &mut writer.nested(),
                    control,
                    pending,
                    after,
                    params,
                    input,
                )?;
                input = MutationInput::default();
                if slot == self.common.len() {
                    Output::append(&mut self.main, output)?;
                } else {
                    let rows = output.rows()?;
                    control.account_rows(&mut self.retained, &rows)?;
                    self.common[slot].rows = rows.into();
                }
            }
            if let Producer::Images { rows, retained: Some(held) } = &mut producer {
                if let Some(row) = rows.get_mut(index) {
                    let image = mem::replace(row, values::Row::from_values(Vec::new()));
                    held.release_row(&image.into_values());
                }
            }
            for (&slot, buffer) in chain.iter().zip(&mut saved) {
                if let Some(common) = self.common.get_mut(slot) {
                    buffer.extend(std::sync::Arc::unwrap_or_clone(mem::take(&mut common.rows)));
                }
            }
        }
        for (&slot, rows) in chain.iter().zip(saved) {
            if let Some(common) = self.common.get_mut(slot) {
                common.rows = rows.into();
            }
        }
        Ok(())
    }
}

impl Session {
    pub(super) fn command_group(
        &self,
        access: &Access<'_>,
        writer: &Writer<'_>,
        control: ExecContext<'_>,
        pending: &mut DeferredChecks,
        after: &mut AfterQueue,
        query: QuerySource<'_>,
        params: (Parameters<'_>, &[ScalarValue]),
        expected: &[catalog::RelationVersion],
        named: Option<&super::NamedWrite<'_>>,
    ) -> error::Result<(Output,Option<GroupPlan>)> {
        let mut group = writer.nested();
        group.with_start = Some(writer.snapshot.current_write_position()?);
        let writer = &group;
        let options = query.settings.explain_write.filter(|o| o.analyze);
        let mut observation =
            options.map(|o| Observation::new(o, named.map_or(&[], |n| n.display)));
        let mut summary = options.and_then(Summary::tracking);
        let planning = Summary::start_planning(&summary);
        let (common, mut commands, body) = bind_group(
            access,
            Some(writer),
            control,
            query,
            params.0,
            observation.as_mut(),
        )?;
        WritePlan::check_targets(expected, commands.iter().filter_map(|command| match &command.operation {
            Operation::Write { plan } => Some(plan.target_version()),
            _ => None,
        }))?;
        if let Some(named) = named {
            let main = commands.last().ok_or_else(sql_error::invalid_row)?;
            named.selected(main.columns())?;
        }
        Summary::planned(&mut summary, planning);
        let execution = Summary::start(&summary);
        let start = options.filter(|o| o.buffers).map(|_| BufferReads::snapshot());
        let control = match observation.as_ref().and_then(|o| o.metrics.as_ref()) {
            Some(metrics) => control.with_metrics(metrics),
            None => control,
        };
        let root = commands.len() - 1;
        let mut results = Results {
            common,
            retained: 0,
            main: None,
        };
        let mut done = vec![false; commands.len()];
        // An action-only dependency must not change the conflict victim
        // before arbitration. Request it once the locked image exists.
        if let Some((_, plain)) = body.conflict_target() {
            let earlier = plain.cte_inputs();
            let guard = body.conflict_filter().map(|n| n.cte_inputs()).unwrap_or_default();
            let inputs = &commands[root].inputs;
            let (early, late): (Vec<_>, Vec<_>) = inputs.iter().copied().partition(|&id|
                earlier.contains(&results.common[id].name.as_slice()));
            let projected = matches!(&commands[root].operation, Operation::Write { plan, .. }
                if plan.conflict.as_ref().is_some_and(|c| c.has_projections()));
            if projected && !late.is_empty() {
                let (prior, rest) = commands.split_at_mut(root);
                let main = &mut rest[0];
                main.begin(&access.with_common(&results.common), writer, pending, after)?;
                for id in early {
                    results.request(id, prior, &mut done, access, writer, control, pending, after, params)?;
                }
                let visible = results.common.clone();
                let request = |phase: Demand, checks: &mut DeferredChecks, queue: &mut AfterQueue| {
                    for &id in &late {
                        if phase == Demand::Guard && !guard.contains(&results.common[id].name.as_slice()) {
                            continue;
                        }
                        results.request(id, prior, &mut done, access, writer, control, checks, queue, params)?;
                    }
                    Ok(results.common.clone())
                };
                let request = std::cell::RefCell::new(request);
                let delayed = |phase, checks: &mut DeferredChecks, queue: &mut AfterQueue| {
                    request.borrow_mut()(phase, checks, queue)
                };
                let output = main.run(&access.with_common(&visible), &mut writer.nested(), control,
                    pending, after, params, MutationInput { demand: Some(&delayed), ..Default::default() })?;
                results.main = Some(output);
                done[root] = true;
            }
        }
        for start in std::iter::once(root).chain(0..root) {
            if done[start]
                || (start != root && matches!(commands[start].operation, Operation::Read(_)))
            {
                continue;
            }
            results.request(start, &mut commands, &mut done, access, writer, control, pending, after, params)?;
        }
        let main = results.main.ok_or_else(sql_error::invalid_row)?;
        if let Some(observation) = observation {
            if let Some(options) = options {
                let output = match &main {
                    Output::Read(rows) => Some(rows),
                    Output::Write(write) => write.returned.as_ref(),
                };
                Summary::serialize_result(&mut summary, self, access, options, output)?;
            }
            Summary::executed(&mut summary, execution);
            let reads = start.map(BufferReads::elapsed);
            let returned = match &main {
                Output::Read((_, rows)) => rows.len(),
                Output::Write(write) => write.returned.as_ref().map_or(0, |(_, rows)| rows.len()),
            };
            let plan = observation.finish(access, &results.common, commands, returned)?;
            return Ok((main, Some(GroupPlan { plan, reads, summary })));
        }
        Ok((main,None))
    }
}

// A recursive WITH materializes its reads incrementally. Lock and resolve
// all write targets in binding order before any definition can have effects.
// No read plans, working rows or statement-local bindings survive this check.
pub(super) fn check_streamed<'a>(
    access: &Access<'_>, writer: &Writer<'_>, query: QuerySource<'_>, expected: &'a [catalog::RelationVersion],
) -> error::Result<&'a [catalog::RelationVersion]> {
    if expected.is_empty() { return Ok(expected); }
    // Even a read-only definition can call nextval(). Resolve the main
    // target first when it is the only write, without ordering any reads.
    let scope = access.with_common(&[]);
    let resolve = |node: &parser::Node| -> error::Result<catalog::RelationVersion> {
        let action = node.merge_actions().map_or(node, |(first, _)| first);
        let target = action.modification_target().ok_or_else(sql_error::unsupported)?;
        let kind = match action.kind() {
            parser::NodeKind::Insert => crate::WriteKind::Insert,
            parser::NodeKind::Update => crate::WriteKind::Update,
            parser::NodeKind::Delete => crate::WriteKind::Delete,
            _ => return Err(sql_error::unsupported()),
        };
        let command = if action.is_merge_action() {
            crate::write::ViewCommand::Merge
        } else if action.joined_write_target().is_some() {
            crate::write::ViewCommand::Joined
        } else {
            crate::write::ViewCommand::Ordinary
        };
        let table = scope.action_target((&target).into(), &kind, command);
        if writer.can_rebind && access.needs_rebind(&table)? {
            return Err(super::TxFailure::StaleWrite.into());
        }
        WritePlan::version(&scope, &table?.handle)
    };
    let main = query.node.as_query().is_none() && query.node.merge_read().is_none();
    let (definitions, target) = expected.split_at(expected.len() - usize::from(main));
    if !definitions.is_empty() {
        let ordered = binding::ordered_ctes(query.node.materialized_with_clause())?;
        let versions = ordered.iter().map(|d| d.query)
            .filter(|node| node.as_query().is_none() && node.merge_read().is_none())
            .map(resolve).collect::<error::Result<Vec<_>>>()?;
        WritePlan::check_targets(definitions, versions)?;
    }
    if main {
        WritePlan::check_targets(target, [resolve(query.node)?])?;
    }
    Ok(target)
}

// Bind without a writer so no command runs, even for a modifying CTE.
// Only mutation targets and the marked inputs of FOR ... OF require write
// access. A join or an INSERT source can read permanent relations freely.
pub(in crate::session) fn check_read_only_select(
    access: &Access<'_>, query: QuerySource<'_>, types: Parameters<'_>, control: ExecContext<'_>,
) -> error::Result<()> {
    use physical_plan::LockPolicy::*;
    let (_, commands, _) = bind_group(access, None, control, query, types, None)?;
    let scope = access.with_common(&[]);
    for command in commands {
        scope.bindings.replace(command.bindings);
        let check = |id: &crate::rows::BindingId, tag: &str| -> error::Result<()> {
            let table = scope.resolve(id)?;
            if !table.is_temporary() || table.leaves().iter().any(|leaf| !leaf.is_temporary()) {
                return Err(crate::diagnostic::read_only(tag));
            }
            Ok(())
        };
        match command.operation {
            Operation::Write { plan } => match &plan.target.table {
                ModifyTarget::Table(id) => check(id, "SELECT")?,
                ModifyTarget::View(_) => return Err(crate::diagnostic::read_only("SELECT")),
            },
            Operation::Read(plan) => {
                let mut node = plan.root();
                while let Some(input) = node.unary_input() {
                    if let physical_plan::OperatorKind::LockRows { marks, policy, .. } = &node.kind {
                        let tag = match policy {
                            KeyShare | KeyShareNoWait | KeyShareSkipLocked => "SELECT FOR KEY SHARE",
                            Share | ShareNoWait | ShareSkipLocked => "SELECT FOR SHARE",
                            NoKeyUpdate | NoKeyUpdateNoWait | NoKeyUpdateSkipLocked => "SELECT FOR NO KEY UPDATE",
                            Wait | NoWait | SkipLocked => "SELECT FOR UPDATE",
                        };
                        for mark in marks {
                            check(input.locking_table(mark.source).ok_or_else(sql_error::invalid_row)?, tag)?;
                        }
                    }
                    node = input;
                }
            }
            Operation::MergeRead(_) => {}
        }
    }
    Ok(())
}

fn bind_group(
    access: &Access<'_>, writer: Option<&Writer<'_>>, control: ExecContext<'_>,
    query: QuerySource<'_>, types: Parameters<'_>, mut observation: Option<&mut Observation>,
) -> error::Result<(Vec<CommonRows>, Vec<Command>, parser::Node)> {
    let mut commands = Vec::new();
    let common =
        super::cte::walk_definitions(access, query, types, control, &[], |scope, part| {
            let command =
                Command::bind(scope, writer, part, types, observation.as_deref_mut(), None)?;
            let columns = command.columns().to_vec();
            commands.push(command);
            Ok((columns, Vec::new()))
        })?;
    let body = query.node.without_with_clause();
    let main = Command::bind(
        &access.with_common(&common),
        writer,
        QuerySource {
            node: &body,
            ..query
        },
        types,
        observation,
        membership::candidate(query).then_some((query, &mut commands)),
    )?;
    commands.push(main);

    Ok((common, commands, body))
}
