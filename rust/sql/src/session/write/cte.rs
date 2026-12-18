// Copyright (c) 2025 OceanBase.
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

use super::{Access, AfterQueue, ExecContext, ScalarValue, Session, Writer};
use binding::state::Parameters;
use crate::rows::{CommonRows, DeferredChecks};
use crate::session::{QueryRows, compile_read, functions};
use crate::{QuerySource, WriteSource};
use sql_error::{Diagnostic, SqlState};
use std::num::NonZeroUsize;

impl<'a> From<WriteSource<'a>> for QuerySource<'a> {
    fn from(write: WriteSource<'a>) -> Self {
        Self { node: write.node, source: write.source, settings: write.settings }
    }
}

impl Session {
    pub(in crate::session) fn execute_writable_query(
        &self,
        access: &Access<'_>,
        writer: &mut Writer<'_>,
        control: ExecContext<'_>,
        pending: &mut DeferredChecks,
        query: QuerySource<'_>,
        params: (Parameters<'_>, &[ScalarValue]),
    ) -> error::Result<QueryRows> {
        let mut after = AfterQueue::default();
        if super::commands::has_commands(query) {
            let result = self.run_commands(access, writer, control, pending, &mut after, query, params)?;
            let super::commands::Output::Read(rows) = result else { return Err(sql_error::invalid_row()) };
            after.finish(access, writer, pending)?;
            return Ok(rows);
        }
        let common = self.execute_definitions(access, writer, control, pending, &mut after, query, params)?;
        let body = query.node.without_with_clause();
        let result = self.collect_common_rows(&access.with_common(&common), control, pending,
            QuerySource { node: &body, ..query }, params)?;
        after.finish(access, writer, pending)?;
        Ok(result)
    }

    /// Run data-modifying definitions once, even when nobody consumes their
    /// output. Siblings communicate through RETURNING, never a fresh snapshot.
    pub(super) fn execute_definitions(
        &self,
        access: &Access<'_>,
        writer: &mut Writer<'_>,
        control: ExecContext<'_>,
        pending: &mut DeferredChecks,
        after: &mut AfterQueue,
        query: QuerySource<'_>,
        params: (Parameters<'_>, &[ScalarValue]),
    ) -> error::Result<Vec<CommonRows>> {
        walk_definitions(access, query, params.0, control, &query.node.required_ctes(), |scope, part| {
            if part.node.as_query().is_some() {
                return self.collect_common_rows(scope, control, pending, part, params);
            }
            let write = WriteSource {
                node: part.node,
                source: part.source,
                settings: part.settings,
            };
            let result =
                self.execute_mutation(scope, &mut writer.nested(), control, pending, after, write, params, super::RuleScope::Definition)?;
            if result.settings.is_some() {
                return Err(sql_error::unsupported());
            }
            Ok(result.returned.unwrap_or_default())
        })
    }

    pub(in crate::session) fn describe_writable_query(
        &self,
        query: QuerySource<'_>,
        hints: Parameters<'_>,
        count: usize,
    ) -> error::Result<(Vec<Option<sql_types::SqlType>>, Vec<crate::SelectColumn>)> {
        let mut types = vec![None; count];
        let (columns, _) = walk_query(&self.read_access()?, query, hints, |scope, part| {
            let (inputs, output) = if part.node.as_query().is_some() {
                let plan = compile_read(scope, part, hints)?;
                (plan.parameter_types(count), plan.columns().to_vec())
            } else if let Some(node) = part.node.merge_read() {
                let plan = compile_read(scope, QuerySource { node, ..part }, hints)?;
                (plan.parameter_types(count), Vec::new())
            } else {
                let write = WriteSource {
                    node: part.node,
                    source: part.source,
                    settings: part.settings,
                };
                let plan = super::WritePlan::compile(scope, write, hints)?;
                (plan.parameter_types(count), plan.columns().to_vec())
            };
            for (i, (slot, input)) in types.iter_mut().zip(inputs).enumerate() {
                if let Some(input) = input {
                    if slot.as_ref().is_some_and(|old| old != &input) {
                        return Err(Diagnostic::error(
                            SqlState::AMBIGUOUS_PARAMETER,
                            format!("inconsistent types deduced for parameter ${}", i + 1),
                        )
                        .into());
                    }
                    *slot = Some(input);
                }
            }
            Ok((output, Vec::new()))
        })?;
        Ok((types, columns))
    }

    pub(in crate::session) fn function_definitions(
        &self, access: &Access<'_>, query: QuerySource<'_>, types: Parameters<'_>,
        execution: Option<(&[ScalarValue], ExecContext<'_>)>,
    ) -> error::Result<Vec<CommonRows>> {
        let control = execution.map(|(_, control)| control).unwrap_or_default();
        walk_definitions(access, query, types, control, &query.node.required_ctes(), |scope, part| {
            if part.node.as_query().is_none() { return Err(sql_error::unsupported()); }
            if let Some((values, control)) = execution {
                self.collect_common_rows(scope, control, &mut DeferredChecks::default(), part, (types, values))
            } else {
                Ok((compile_read(scope, part, types)?.columns().to_vec(), Vec::new()))
            }
        })
    }

    fn collect_common_rows(
        &self,
        access: &Access<'_>,
        control: ExecContext<'_>,
        pending: &mut DeferredChecks,
        query: QuerySource<'_>,
        (types, parameters): (Parameters<'_>, &[ScalarValue]),
    ) -> error::Result<QueryRows> {
        let plan = compile_read(access, query, types)?;
        self.collect_plan(access, control, pending, &plan, parameters)
    }

    pub(super) fn collect_plan(
        &self, access: &Access<'_>, control: ExecContext<'_>, pending: &mut DeferredChecks,
        plan: &crate::session::ReadPlan, parameters: &[ScalarValue],
    ) -> error::Result<QueryRows> {
        let checks = Default::default();
        let functions = functions::Calls::new(self, access).with_checks(&checks);
        let mut rows = Vec::new();
        let mut retained = 0;
        functions.evaluate(|eval| {
            plan.execute(parameters, access, control, eval, |mut batches| {
                while let Some(batch) = batches.next_batch(NonZeroUsize::new(64).unwrap())? {
                    control.account_rows(&mut retained, &batch)?;
                    rows.extend(batch);
                }
                Ok(())
            })
        })?;
        pending.append(checks.into_inner());
        Ok((plan.columns().to_vec(), rows))
    }
}

// Describe walks the same namespaces with empty rows. It must never run a
// modifying definition just to obtain the next definition's column types.
fn walk_query(
    access: &Access<'_>,
    query: QuerySource<'_>,
    types: Parameters<'_>,
    mut visit: impl FnMut(&Access<'_>, QuerySource<'_>) -> error::Result<QueryRows>,
) -> error::Result<QueryRows> {
    let common = walk_definitions(access, query, types, ExecContext::default(), &[], &mut visit)?;
    let body = query.node.without_with_clause();
    visit(&access.with_common(&common), QuerySource { node: &body, ..query })
}

pub(in crate::session) fn walk_definitions(
    access: &Access<'_>,
    query: QuerySource<'_>,
    types: Parameters<'_>,
    control: ExecContext<'_>,
    required: &[bool],
    mut visit: impl FnMut(&Access<'_>, QuerySource<'_>) -> error::Result<QueryRows>,
) -> error::Result<Vec<CommonRows>> {
    let mut retained = 0;
    let mut common: Vec<CommonRows> = Vec::new();
    for definition in query.node.materialized_with_clause().definitions() {
        let name = definition.name.as_text();
        if common.iter().any(|entry| entry.name == name) {
            return Err(Diagnostic::error(
                SqlState::DUPLICATE_ALIAS,
                format!(
                    "WITH query name \"{}\" specified more than once",
                    String::from_utf8_lossy(name)
                ),
            )
            .into());
        }
        let terms = if query.node.materialized_with_clause().is_recursive() {
            binding::recursive_terms(&definition, query.settings.binding(b"", false))?
        } else { None };
        let node = terms.map_or(definition.query, |(seed, _)| seed);
        let distinct = terms.is_some() && definition.query.as_query().and_then(|q| q.set_query())
            .is_some_and(|set| set.operator == parser::SetOperator::Union);
        let mut seen = distinct.then(std::collections::HashSet::new);
        let (mut columns, mut rows) = {
            let scope = access.with_common(&common);
            let part = QuerySource { node, ..query };
            if required.get(common.len()) == Some(&false) {
                // Bind unused reads for names, types and privileges without
                // evaluating volatile expressions such as set_config.
                (compile_read(&scope, part, types)?.columns().to_vec(), Vec::new())
            } else {
                visit(&scope, part)?
            }
        };
        if definition.columns.len() > columns.len() {
            return Err(Diagnostic::error(
                SqlState::INVALID_COLUMN_REFERENCE,
                "WITH query has more column names than columns",
            )
            .into());
        }
        for (column, alias) in columns.iter_mut().zip(definition.columns) {
            column.name = alias.as_text().to_vec();
        }
        retain_iteration(control, &mut retained, &mut seen, &mut rows)?;
        common.push(CommonRows {
            name: name.to_vec(),
            columns,
            rows: rows.into(),
        });
        if let Some((_, step)) = terms {
            // The recursive term reads only the previous iteration. Keep
            // the complete result separate until the working table is empty.
            // Describe and empty seeds still bind the recursive term once.
            let part = QuerySource { node: step, ..query };
            validate_step(&access.with_common(&common), part, types)?;
            let mut result = Vec::new();
            loop {
                control.check()?;
                let (columns, mut next) = visit(&access.with_common(&common), part)?;
                let work = common.last_mut().ok_or_else(sql_error::invalid_row)?;
                if work.columns.len() != columns.len() || work.columns.iter().zip(&columns)
                    .any(|(a, b)| a.descriptor.sql_type.oid() != b.descriptor.sql_type.oid()) {
                    return Err(Diagnostic::error(SqlState::DATATYPE_MISMATCH,
                        "recursive query column types do not match the non-recursive term").into());
                }
                retain_iteration(control, &mut retained, &mut seen, &mut next)?;
                result.append(std::sync::Arc::make_mut(&mut work.rows));
                if next.is_empty() {
                    work.rows = result.into();
                    break;
                }
                work.rows = next.into();
            }
        }
    }
    Ok(common)
}

// UNION filters duplicates against all previous iterations, including the
// seed and other rows in the same batch. NULLs compare equal for this purpose.
fn retain_iteration(
    control: ExecContext<'_>,
    used: &mut usize,
    seen: &mut Option<std::collections::HashSet<Vec<u8>>>,
    rows: &mut Vec<Vec<ScalarValue>>,
) -> error::Result<()> {
    if let Some(seen) = seen {
        let mut keep = 0;
        for i in 0..rows.len() {
            control.check()?;
            let key = row_store::not_distinct_key(&rows[i])?;
            let bytes = size_of::<Vec<u8>>().saturating_add(key.capacity());
            if seen.insert(key) {
                control.account_bytes(used, bytes)?;
                rows.swap(keep, i);
                keep += 1;
            }
        }
        rows.truncate(keep);
    }
    control.account_rows(used, rows)?;
    Ok(())
}

// A global aggregate can produce a row even for an empty working table.
// Check the bound expressions once, before any recursive iteration runs.
fn validate_step(access: &Access<'_>, part: QuerySource<'_>, types: Parameters<'_>) -> error::Result<()> {
    use crate::select::{SelectPurpose, analyze_select};
    let term = analyze_select(access.resolver()?, b"", part, SelectPurpose::Execute(types), || Ok(access))?.query;
    if term.projection.iter().any(|column| column.expression.contains_aggregate()) {
        return Err(Diagnostic::error(SqlState::INVALID_RECURSION,
            "aggregate functions are not allowed in a recursive query's recursive term").into());
    }
    if term.grouping.is_some() || !term.having.is_empty() || !term.order.is_empty() || term.limit.is_some() {
        return Err(sql_error::unsupported());
    }
    Ok(())
}
