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

//! MERGE must use one candidate order for writes, triggers and RETURNING.
//! Each WHEN branch is bound separately. Interleave target rows before
//! changing them, then process source-only inserts in their query order.
use super::{
    duplicate_merge_target, Access, AfterQueue, ExecContext, MutationInput, Reply, ScalarValue,
    Session, StatementEvents, WritePlan, WriteResult, Writer,
};
use crate::rows::DeferredChecks;
use std::collections::HashSet;
use std::num::NonZeroUsize;
mod pair;
pub(in crate::session) use pair::PairJoin;
pub(super) use pair::Arm;
pub(in crate::session) use pair::SourceInput;
pub(super) struct Capture {
    pub aliases: std::collections::BTreeMap<usize, usize>,
    pub fields: Vec<query::Expr>,
    pub pair: bool,
    pub single: bool,
    pub arm: Option<Arm>,
    pub joined: Option<std::sync::Arc<pair::Joined>>,
}
mod matched;
mod singleton;

pub(super) fn can_inline_scalar(q: &query::Query<'_>) -> bool {
    use query::{Expr, RangeTableEntry};
    let [RangeTableEntry::Table(_),RangeTableEntry::Derived{query,..}] = q.relations.as_slice() else {return false};
    let [child]=query.subqueries.as_slice() else {return false};
    matches!(query.relations.as_slice(), [RangeTableEntry::Table(_)])
        && matches!(child.relations.as_slice(), [RangeTableEntry::Table(_)])
        && child.lock.is_none() && child.limit.is_none() && child.grouping.is_none()
        && child.having.is_empty() && child.order.is_empty() && child.subqueries.is_empty()
        && child.common_tables.is_empty() && child.set.is_none()
        && child.projection.iter().all(|item| matches!(item.expression,Expr::Aggregate(_)) && item.expression.is_immutable())
        && child.filter.iter().all(query::Predicate::is_immutable)
}

pub(super) use singleton::inline_values;
pub(super) use matched::MatchedJoin;

/// A join match does not consume a target row. BEFORE can suppress an
/// operation, leaving the tuple available even to a different WHEN arm.
#[derive(Default)]
pub(super) struct MergeRows(HashSet<(catalog::Oid, Vec<u8>)>);

impl MergeRows {
    pub(super) fn apply(
        modified: Option<&mut Self>,
        table: catalog::Oid,
        fields: &[ScalarValue],
        write: impl FnOnce() -> error::Result<u64>,
    ) -> error::Result<u64> {
        let Some(modified) = modified.filter(|_| !fields.is_empty()) else {
            return write();
        };
        let key = (table, row_store::not_distinct_key(fields)?);
        if modified.0.contains(&key) {
            return Err(duplicate_merge_target());
        }
        let count = write()?;
        if count != 0 {
            modified.0.insert(key);
        }
        Ok(count)
    }
}

pub(super) enum ActionRows<'a> {
    Write,
    Scan(&'a mut MergeRows),
    Matched(&'a [Candidate], &'a mut MergeRows),
}

pub(super) struct Candidate {
    action: usize,
    pub(super) fields: Vec<ScalarValue>,
}

impl WriteResult {
    fn append_action(&mut self, action: Self, plan: &mut WritePlan) -> error::Result<()> {
        let (Reply::Command(_, Some(total)), Reply::Command(_, Some(count))) =
            (&mut self.reply, action.reply)
        else {
            return Err(sql_error::invalid_row());
        };
        *total += count;
        if let Some(terms) = &mut plan.target.terms {
            terms.merge_changed += count;
        }
        if let Some((_, rows)) = action.returned {
            self.returned
                .as_mut()
                .ok_or_else(sql_error::invalid_row)?
                .1
                .extend(rows);
        }
        if action.settings.is_some() {
            self.settings = action.settings;
        }
        Ok(())
    }
}

// A shared selector feeds each arm but must be opened and described only once.
pub(super) fn input<'a>(
    matched: Option<&'a MatchedJoin>,
    branch: usize,
    plan: &'a WritePlan,
) -> Option<(&'a crate::session::ReadPlan, Option<&'a MatchedJoin>)> {
    if let Some(join) = matched.filter(|join| join.arms[branch].is_some()) {
        return (!join.arms[..branch].iter().any(Option::is_some)).then_some((&join.read, Some(join)));
    }
    plan.source.as_ref().map(|read| (read, None))
}

impl Session {
    fn target_candidates(
        &self,
        access: &Access<'_>,
        control: ExecContext<'_>,
        pending: &mut DeferredChecks,
        table: Option<&catalog::Relation>,
        actions: &[&mut WritePlan],
        matched: Option<&MatchedJoin>,
        parameters: &[ScalarValue],
    ) -> error::Result<Vec<Candidate>> {
        let mut retained = 0;
        let mut candidates = Vec::new();
        let mut positions = Vec::new();
        for (branch, plan) in actions.iter().enumerate() {
            let Some((source, shared)) = input(matched, branch, plan) else {
                if plan.source.is_none() { return Err(sql_error::invalid_row()); }
                continue;
            };
            let checks = Default::default();
            let functions =
                crate::session::functions::Calls::new(self, access).with_checks(&checks);
            let observation = plan.target.terms.as_ref().and_then(|t| t.source.as_ref());
            let mut execute = |context: ExecContext<'_>| functions.evaluate(|eval| {
                source.execute(parameters, access, context, eval, |mut batches| {
                    let mut chunk = column_batch::DataChunk::default();
                    let workspace = physical_expr::ExpressionWorkspace::default();
                    while batches.next(NonZeroUsize::new(64).unwrap(), &mut chunk)? {
                        if let Some(observation) = observation { observation.admit(chunk.logical_len()); }
                        let input = chunk.materializer(batches.layout()).map_err(physical_expr::Error::from)?;
                        for position in chunk.rows().iter(chunk.physical_len()) {
                            control.check()?;
                            let (action, fields) = if let Some(join) = shared {
                                let Some(projected) = join.project(
                                    &chunk, batches.layout(), &input, position, &workspace, parameters, eval,
                                )? else {
                                    continue;
                                };
                                projected
                            } else {
                                (branch, input.retain(position).map_err(physical_expr::Error::from)?)
                            };
                            control.account_rows(&mut retained, std::slice::from_ref(&fields))?;
                            control.account_bytes(&mut retained, std::mem::size_of_val(&action))?;
                            if let Some(table) = table {
                                let codec = table.codec();
                                let key = codec.encode_primary(fields.get(..codec.primary_slots().len())
                                    .ok_or_else(sql_error::invalid_row)?)?;
                                control.account_bytes(&mut retained, std::mem::size_of::<row_store::RowKey>()
                                    + if key.spilled() { key.capacity() } else { 0 })?;
                                positions.push(key);
                            }
                            candidates.push(Candidate { action, fields });
                        }
                    }
                    Ok(())
                })
            });
            if let Some(observation) = observation {
                observation.execute(access, source, parameters, control, execute)?;
            } else {
                execute(control)?;
            }
            pending.append(checks.into_inner());
        }
        if table.is_some() && !positions.is_sorted() {
            // WHEN branches can target the same key. Preserve input order
            // for duplicate detection, trigger execution and RETURNING.
            let order = query::permutation::stable_order(positions.len(), &mut |i, j| {
                positions[i].cmp(&positions[j])
            });
            query::permutation::apply(order, |i, j| candidates.swap(i, j));
        }
        Ok(candidates)
    }

    pub(super) fn execute_merge(
        &self,
        access: &Access<'_>,
        writer: &mut Writer<'_>,
        control: ExecContext<'_>,
        pending: &mut DeferredChecks,
        after: &mut AfterQueue,
        plan: &mut WritePlan,
        relation: Option<&catalog::Relation>,
        input: MutationInput<'_>,
        events: &StatementEvents,
    ) -> error::Result<WriteResult> {
        let mut result = WriteResult {
            reply: Reply::Command("MERGE", Some(0)),
            settings: None,
            returned: plan
                .returning
                .as_ref()
                .map(|out| (out.columns.clone(), Vec::new())),
        };
        let paired = plan.pair.take();
        let matched = plan.matched.take();
        let mut rest = std::mem::take(&mut plan.actions);
        let mut actions: Vec<_> = std::iter::once(&mut *plan).chain(&mut rest).collect();
        let mut first = 0;
        let mut modified = MergeRows::default();
        // A plain heap interleaves matched and anti-join rows by physical
        // position. A logical view keeps each joined image in input order.
        let ordered = match relation {
            Some(table) => {
                !table.is_partitioned()
                    && actions[0].children.is_empty()
                    && (table.primary_name.is_some() || crate::rows::heap_locator(table).is_some())
            }
            None => matched.is_some(),
        };
        if let Some(mut pair) = paired {
            let table = relation.ok_or_else(sql_error::invalid_row)?;
            events.bind(writer, table)?;
            writer.prepare_references(self.instance.catalog()?, table)?;
            let checks = Default::default();
            let functions = crate::session::functions::Calls::new(self, access).with_checks(&checks);
            // Keep the selected action values charged while the actions
            // and their row triggers run. Join scratch can be released first.
            let (candidates, _held) = functions.evaluate(|eval| {
                pair.candidates(access, control, input.parameters, eval)
            })?;
            pending.append(checks.into_inner());
            for run in candidates.chunk_by(|a, b| a.action == b.action) {
                let action = &mut actions[run[0].action];
                let change = self.execute_action(
                    access, writer, control, pending, after, action, relation,
                    input, ActionRows::Matched(run, &mut modified),
                )?;
                if let (Some(stats), Reply::Command(_, Some(n))) = (&mut pair.stats, &change.reply) {
                    match action.target.kind {
                        crate::WriteKind::Insert => stats.inserted += n,
                        crate::WriteKind::Update => stats.updated += n,
                        crate::WriteKind::Delete => stats.deleted += n,
                    }
                }
                result.append_action(change, action)?;
            }
            if let Some(stats) = &mut pair.stats {
                stats.returned = result.returned.as_ref().map_or(0, |(_, rows)| rows.len());
            }
            actions[0].pair = Some(pair);
            after.collect(writer, pending);
            return Ok(result);
        }
        if ordered {
            first = actions
                .iter()
                .take_while(|p| !matches!(p.target.kind, crate::WriteKind::Insert))
                .count();
            if first != 0 {
                if let Some(table) = relation {
                    events.bind(writer, table)?;
                    writer.prepare_references(self.instance.catalog()?, table)?;
                }
                let candidates = self.target_candidates(
                    access,
                    control,
                    pending,
                    relation,
                    &actions[..first],
                    matched.as_deref(),
                    input.parameters,
                )?;
                for run in candidates.chunk_by(|a, b| a.action == b.action) {
                    let action = &mut actions[run[0].action];
                    result.append_action(self.execute_action(
                        access,
                        writer,
                        control,
                        pending,
                        after,
                        action,
                        relation,
                        input,
                        ActionRows::Matched(run, &mut modified),
                    )?, action)?;
                }
                after.collect(writer, pending);
            }
        }
        for action in &mut actions[first..] {
            result.append_action(self.execute_action(
                access,
                writer,
                control,
                pending,
                after,
                action,
                relation,
                input,
                ActionRows::Scan(&mut modified),
            )?, action)?;
        }
        if plan.target.terms.is_some() {
            plan.actions = rest;
            plan.matched = matched;
        }
        Ok(result)
    }
}
