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

//! SQL execution for callers nested in a session statement. The caller owns
//! its destination and decides when a batch's deferred checks become visible.
use super::{
    functions::{AttemptSettings, Calls},
    Parameters, ReadPlan, Session,
};
use crate::rows::{Access, DeferredChecks};
use executor::{ExecContext, QueryBatches};
use sql_error::{Diagnostic, SqlState};
use sql_types::postgres::routines::Volatility;
use std::cell::RefCell;
use values::ScalarValue;

#[derive(Clone, Copy)]
pub(super) struct Run<'a> {
    pub control: ExecContext<'a>,
    pub settings: &'a AttemptSettings,
}

pub(super) struct Spi<'a> {
    session: &'a Session,
    access: &'a Access<'a>,
    run: Run<'a>,
    checks: Option<RefCell<DeferredChecks>>,
}

impl<'a> Spi<'a> {
    pub fn new(session: &'a Session, access: &'a Access<'a>, run: Run<'a>, writable: bool) -> Self {
        Self {
            session,
            access,
            run,
            checks: writable.then(Default::default),
        }
    }

    pub fn evaluate<T>(
        &self,
        consume: impl FnOnce(scalar::EvalContext<'_>) -> error::Result<T>,
    ) -> error::Result<T> {
        let mut calls = Calls::new(self.session, self.access).with_settings(self.run.settings);
        if let Some(checks) = &self.checks {
            calls = calls.with_checks(checks);
        }
        calls.evaluate(consume)
    }

    pub fn query(
        &self,
        plan: &ReadPlan,
        parameters: &[ScalarValue],
        consume: impl FnMut(QueryBatches<'_, error::Error>) -> error::Result<()>,
    ) -> error::Result<()> {
        self.evaluate(|eval| plan.execute(parameters, self.access, self.run.control, eval, consume))
    }

    pub fn publish(&self, pending: Option<&mut DeferredChecks>) {
        if let (Some(pending), Some(checks)) = (pending, &self.checks) {
            pending.append(checks.take());
        }
    }
}

pub(super) fn annotate(error: error::Error, update: impl FnOnce(&mut Diagnostic)) -> error::Error {
    if engine::transaction_failure(&error).is_some() {
        return error;
    }
    match crate::into_diagnostic(error) {
        Ok(mut report) => {
            update(&mut report);
            report.into()
        }
        Err(cause) => crate::OutputError(cause).into(),
    }
}

fn validate_cursor_write(
    access: &Access<'_>,
    write: crate::WriteSource<'_>,
    mode: Parameters<'_>,
    parsed: &crate::ParsedStatement<'_>,
) -> error::Result<()> {
    crate::session::write::WritePlan::compile(access, write, mode).map_err(|error| {
        annotate(parsed.locate(error), |report| {
            if report.state != SqlState::UNDEFINED_TABLE || report.position.is_some() {
                return;
            }
            if let Some(target) = binding::write_target(write.node) {
                let table = target.source;
                let start = table.schema.unwrap_or(table.name).span().start;
                report.position = write
                    .source
                    .get(..start)
                    .map(|prefix| String::from_utf8_lossy(prefix).chars().count() + 1);
            }
        })
    })?;
    Ok(())
}

pub(super) fn prepare_select(
    access: &Access<'_>,
    query: crate::QuerySource<'_>,
    mode: Parameters<'_>,
) -> error::Result<ReadPlan> {
    super::compile_read(access, query, mode)
}

pub(super) enum Purpose<'a> {
    Query,
    Cursor(Option<&'a mut Option<catalog::RelationVersion>>),
    Expression(&'a mut bool),
}

/// A cursor may need an extra physical locator column. Expression callers
/// can request the planner's constant-expression classification separately.
pub(super) fn prepare(
    access: &Access<'_>,
    parsed: &crate::ParsedStatement<'_>,
    mode: Parameters<'_>,
    purpose: Purpose<'_>,
) -> error::Result<Option<ReadPlan>> {
    let query = match parsed.classify()? {
        crate::Statement::Select { query, explain: None } => query,
        crate::Statement::Select {
            query,
            explain: Some(parser::query::ExplainFormat::CostsOff { verbose }),
        } => {
            let (columns, rows) = crate::session::explain::describe(access, query, mode, verbose)
                .map_err(|err| parsed.locate(err))?;
            let plan = crate::session::ReadPlan::materialized(columns, rows)?;
            return Ok(Some(plan));
        }
        crate::Statement::Write(write) if matches!(purpose, Purpose::Cursor(_)) => {
            validate_cursor_write(access, write, mode, parsed)?;
            return Ok(None);
        }
        _ => return Ok(None),
    };
    crate::session::check_parallel_read(access, query)?;
    let resolver = access.resolver()?;
    let mut analyzed = crate::select::analyze_select(
        resolver,
        b"",
        query,
        crate::select::SelectPurpose::Execute(mode),
        || Ok(access),
    )
    .map_err(|err| parsed.locate(err))?;
    if let Purpose::Cursor(Some(locator)) = purpose {
        *locator = analyzed.cursor_locator()?;
    } else if let Purpose::Expression(constant) = purpose {
        // Only a constant can fail during PG's planning-time expression evaluation.
        *constant = matches!(mode, Parameters::Simple)
            && analyzed.query.relations.is_empty()
            && analyzed.query.subqueries.is_empty()
            && analyzed
                .query
                .projection
                .iter()
                .all(|target| !target.expression.exceeds_volatility(Volatility::Immutable));
    }
    let plan = analyzed.plan(resolver).map_err(|err| parsed.locate(err))?;
    Ok(Some(plan))
}

pub(super) fn assignment(
    session: &Session,
    access: &Access<'_>,
    source: catalog::Oid,
    target: catalog::Oid,
    value: &ScalarValue,
) -> error::Result<ScalarValue> {
    let catalog = crate::catalog::Snapshot::new((), Parameters::Simple, access.resolver()?);
    let input = query::Expr::Parameter(query::BoundParameter::Value {
        index: 0,
        parameter_type: source.sql_type(),
    });
    let assigned = binding::assignment_expression(&catalog, input, target.sql_type())?;
    let program = codegen::row_assignment(&assigned, &[], target.sql_type())?;
    let functions = Calls::new(session, access);
    let result = functions
        .evaluate(|ctx| Ok(program.evaluate_with_values(&[], std::slice::from_ref(value), ctx)?))?;
    if functions.changes().is_some() {
        return Err(sql_error::unsupported());
    }
    Ok(result)
}

use super::output_batch_size;
use std::num::NonZeroUsize;

pub(super) fn locate_body(error: error::Error, source: &[u8], span: parser::Span) -> error::Error {
    match error.downcast::<sql_error::LocatedDiagnostic>() {
        Ok(located) => {
            let padding = span.end.saturating_sub(span.start + source.len());
            if padding > 0 && padding.is_multiple_of(2) {
                located
                    .diagnostic
                    .at_offset(span.start + padding / 2 + located.offset)
                    .into()
            } else {
                let mut report = located.diagnostic;
                let position = String::from_utf8_lossy(&source[..located.offset])
                    .chars()
                    .count()
                    + 1;
                report.internal_query =
                    Some((String::from_utf8_lossy(source).into_owned(), position));
                report.into()
            }
        }
        Err(error) => error,
    }
}


#[derive(Clone, Copy)]
pub(super) enum Demand {
    First,
    CheckMany,
    All,
    Discard,
}

impl Demand {
    fn limit(self, plan: &ReadPlan, access: &Access<'_>) -> error::Result<NonZeroUsize> {
        Ok(match self {
            Self::First => NonZeroUsize::MIN,
            Self::CheckMany => NonZeroUsize::new(2).unwrap(),
            Self::All | Self::Discard => output_batch_size(plan, access)?,
        })
    }
}

pub(in crate::session) struct ResultRows {
    pub(in crate::session) processed: u64,
    pub(in crate::session) first: Option<Vec<ScalarValue>>,
}

pub(in crate::session) fn read(
    session: &Session,
    access: &Access<'_>,
    plan: &ReadPlan,
    parameters: &[ScalarValue],
    demand: Demand,
    pending: Option<&mut DeferredChecks>,
    run: Run<'_>,
) -> error::Result<ResultRows> {
    let spi = Spi::new(session, access, run, pending.is_some());
    let mut rows = ResultRows {
        processed: 0,
        first: None,
    };
    let limit = demand.limit(plan, access)?;
    spi.query(plan, parameters, |mut batches| {
        let mut request = limit;
        while let Some(batch) = batches.next_batch(request)? {
            rows.processed += batch.len() as u64;
            if matches!(demand, Demand::Discard) {
                continue;
            }
            if rows.first.is_none() {
                rows.first = batch.into_iter().next();
            }
            if matches!(demand, Demand::All) {
                continue;
            }
            let Some(remaining) = NonZeroUsize::new(limit.get() - rows.processed as usize)
            else {
                break;
            };
            request = remaining;
        }
        Ok(())
    })?;
    spi.publish(pending);
    Ok(rows)
}

pub(super) fn add_context(report: &mut Diagnostic, text: String) {
    if let Some(previous) = &mut report.context {
        previous.push('\n');
        previous.push_str(&text);
    } else {
        report.context = Some(text);
    }
}
