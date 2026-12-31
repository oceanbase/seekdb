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
use crate::select::ScalarProgram;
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

// A one-off operation borrows its access. A reusable execution keeps the
// access in the caller's frame, so individual expressions can borrow it.
pub(super) struct Spi<'a, A = &'a Access<'a>> {
    session: &'a Session,
    access: A,
    run: Run<'a>,
    checks: Option<RefCell<DeferredChecks>>,
}

impl<'a, A: std::borrow::Borrow<Access<'a>>> Spi<'a, A> {
    pub fn new(session: &'a Session, access: A, run: Run<'a>, writable: bool) -> Self {
        Self {
            session,
            access,
            run,
            checks: writable.then(Default::default),
        }
    }

    pub fn access(&self) -> &Access<'a> {
        self.access.borrow()
    }

    pub fn calls(&self) -> Calls<'_> {
        Calls::in_attempt(self.session, self.access(), Some(self.run.settings), self.checks.as_ref())
    }

    pub fn evaluate<T>(
        &self,
        consume: impl FnOnce(physical_expr::EvalContext<'_>) -> error::Result<T>,
    ) -> error::Result<T> {
        self.calls().evaluate(consume)
    }

    pub fn query(
        &self,
        plan: &ReadPlan,
        parameters: &[ScalarValue],
        consume: impl FnMut(QueryBatches<'_, error::Error>) -> error::Result<()>,
    ) -> error::Result<()> {
        self.evaluate(|eval| plan.execute(parameters, self.access(), self.run.control, eval, consume))
    }

    pub fn publish(&self, pending: Option<&mut DeferredChecks>) {
        if let Some(checks) = &self.checks {
            let statement = checks.take();
            if let Some(pending) = pending {
                pending.append(statement);
            }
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

#[derive(Default)]
pub(super) struct Expression {
    // Constant controls diagnostic context, independently of plan reuse.
    pub constant: bool,
    pub immutable: bool,
    pub simple: bool,
}

pub(super) enum Purpose<'a> {
    Query(Option<&'a mut bool>),
    ReturnQuery,
    Cursor(Option<&'a mut Option<catalog::RelationVersion>>),
    Expression(&'a mut Expression),
}

/// A cursor may need an extra physical locator column. Expression callers
/// can request the planner's constant-expression classification separately.
pub(super) fn prepare(
    access: &Access<'_>,
    parsed: &crate::ParsedStatement<'_>,
    statement: &crate::Statement<'_>,
    mode: Parameters<'_>,
    purpose: Purpose<'_>,
) -> error::Result<Option<ReadPlan>> {
    let query = match *statement {
        crate::Statement::Select {
            query,
            explain: None,
        } if matches!(purpose, Purpose::ReturnQuery) => {
            return prepare_select(access, query, mode)
                .map(Some)
                .map_err(|err| parsed.locate(err));
        }
        crate::Statement::Ddl(ref command)
            if matches!(purpose, Purpose::ReturnQuery) && command.creation().is_some() =>
        {
            return Err(Diagnostic::error(
                SqlState::SYNTAX_ERROR,
                "SELECT INTO query does not return tuples",
            )
            .into());
        }
        _ if matches!(purpose, Purpose::ReturnQuery) => return Err(sql_error::unsupported()),
        crate::Statement::Select {
            query,
            explain: None,
        } => query,
        crate::Statement::Write(write) if matches!(purpose, Purpose::Cursor(_)) => {
            validate_cursor_write(access, write, mode, parsed)?;
            return Ok(None);
        }
        _ => return Ok(None),
    };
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
    } else if let Purpose::Query(Some(reusable)) = purpose {
        // Check the original query before the optimizer can simplify away
        // dependencies. The physical plan must also be a single serial scan.
        let query = &analyzed.query;
        *reusable = matches!(query.relations.as_slice(), [query::RangeTableEntry::Table(table)]
            if table.sampling.is_none() && table.snapshot.is_none() && table.partitions.is_none())
            && query.subqueries.is_empty() && query.common_tables.is_empty()
            && query.lock.is_none() && query.set.is_none() && query.warnings.is_empty()
            && query.order.is_empty() && query.grouping.is_none() && query.having.is_empty()
            && query.limit.is_none() && query.named_window_columns.is_empty()
            && !query.options.calc_found_rows && !query.options.distinct
            && query.projection.iter().all(|item| item.expression.is_immutable()
                && !item.expression.contains_set_returning_call()
                && !item.expression.contains_window() && !item.expression.contains_aggregate())
            && query.filter.iter().all(query::Predicate::is_immutable)
            && query.called_functions().iter().all(|oid| *oid < catalog::Oid::FIRST_USER);
    } else if let Purpose::Expression(expression) = purpose {
        // Check before optimization can fold a subquery or prune a relation.
        let query = &analyzed.query;
        let standalone = query.relations.is_empty() && query.subqueries.is_empty();
        expression.immutable = standalone && query.projection.iter()
            .all(|target| !target.expression.exceeds_volatility(Volatility::Immutable));
        expression.constant = expression.immutable && matches!(mode, Parameters::Simple);
        // Only a plain, single-target SELECT can use the scalar executor.
        // A simplified physical plan cannot prove that the original query
        // did not have its own execution or visibility requirements.
        expression.simple = standalone
            && query.warnings.is_empty()
            && query.projection.len() == 1
            && query.filter.is_empty()
            && query.grouping.is_none()
            && query.having.is_empty()
            && query.order.is_empty()
            && query.limit.is_none()
            && query.lock.is_none()
            && query.common_tables.is_empty()
            && query.set.is_none()
            && query.named_window_columns.is_empty()
            && !query.options.distinct
            && !query.options.calc_found_rows
            && !query.options.values_list
            && !query.projection[0].expression.contains_window()
            && !query.projection[0].expression.contains_aggregate()
            && !query.projection[0].expression.contains_set_returning_call();
    }
    let plan = analyzed.plan(resolver).map_err(|err| parsed.locate(err))?;
    Ok(Some(plan))
}

pub(super) enum Assignment {
    Scalar(physical_expr::PreparedExpression),
    General(std::sync::Arc<physical_expr::PhysicalExpr>),
}

pub(super) fn prepare_assignment(
    access: &Access<'_>,
    source: catalog::Oid,
    target: catalog::Oid,
    allow_scalar: bool,
) -> error::Result<Assignment> {
    let catalog = binding::state::Binder::simple(access.resolver()?);
    let input = query::Expr::Parameter(query::BoundParameter::Value {
        index: 0,
        parameter_type: source.sql_type(),
    });
    let assigned = binding::assignment_expression(&catalog, input, target.sql_type())?;
    let program = plan_builder::build_row_assignment(&assigned, &[], target.sql_type())?;
    // A user cast needs its own authorization and error context even if
    // its SQL function can be inlined into an immutable expression.
    if allow_scalar && !assigned.exceeds_volatility(Volatility::Immutable)
        && assigned.called_functions().iter().all(|oid| *oid < catalog::Oid::FIRST_USER)
    {
        if let Some(ScalarProgram::Builtins(plan)) =
            crate::select::prepare_scalar(&program, &[Some(source.sql_type())], 0, &[])
        {
            return Ok(Assignment::Scalar(plan));
        }
    }
    Ok(Assignment::General(program))
}

pub(super) fn run_assignment(
    session: &Session,
    access: &Access<'_>,
    program: &physical_expr::PhysicalExpr,
    value: &ScalarValue,
) -> error::Result<ScalarValue> {
    let functions = Calls::new(session, access);
    let result = functions.evaluate(|ctx| {
        Ok(program.evaluate_with_values(&[], std::slice::from_ref(value), ctx)?)
    })?;
    if functions.changes().is_some() {
        return Err(sql_error::unsupported());
    }
    Ok(result)
}

use super::output_batch_size;
use std::num::NonZeroUsize;

pub(super) use sql_spi::{add_context, locate_body, Demand};

use sql_spi::Output as ResultRows;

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
    let limit = match demand {
        Demand::First => NonZeroUsize::MIN,
        Demand::CheckMany => NonZeroUsize::new(2).unwrap(),
        Demand::All | Demand::Discard => output_batch_size(plan, access)?,
    };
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
            let Some(remaining) = NonZeroUsize::new(limit.get() - rows.processed as usize) else {
                break;
            };
            request = remaining;
        }
        Ok(())
    })?;
    spi.publish(pending);
    Ok(rows)
}
