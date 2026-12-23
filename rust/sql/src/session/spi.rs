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

// Each execution owns its startup values. Do not pull a row at OPEN:
// projection, volatile predicates, and row locks still belong to FETCH.
#[derive(Default)]
pub(super) struct CursorBounds(Vec<std::sync::Arc<scalar::PhysicalExpr>>);

impl CursorBounds {
    fn bind(
        &mut self,
        select: &mut crate::select::AnalyzedSelect<'_, &Access<'_>>,
        resolver: catalog::Resolver<'_, '_>,
        parameters: usize,
    ) -> error::Result<()> {
        use query::{BoundParameter, ColumnRef, Expr, Predicate, RangeTableEntry};
        fn depends_on_row(expr: &Expr) -> bool {
            matches!(expr, Expr::Column(_) | Expr::Subquery { .. }) || expr.any_child(depends_on_row)
        }
        let [RangeTableEntry::Table(range)] = select.query.relations.as_slice() else { return Ok(()) };
        if range.only || select.query.filter.is_empty() { return Ok(()); }
        let Some(table) = select.single_base_table() else { return Ok(()) };
        let crate::rows::Source::Stored(source, ..) = &table.handle else { return Ok(()) };
        let Some(slot) = source.range_key_slot(resolver)? else { return Ok(()) };
        let key = *table.slots.get(slot).ok_or_else(sql_error::invalid_row)?;
        for test in &mut select.query.filter {
            let Predicate::Compare { operator, left, right, .. } = test else { continue };
            if codegen::key_comparison(*operator).is_none() { continue; }
            let (var, bound) = match (left, right) {
                (Expr::Column(ColumnRef::Column(v)), bound)
                | (bound, Expr::Column(ColumnRef::Column(v))) => (v, bound),
                _ => continue,
            };
            if var.catalog_id() != Some(query::CatalogColumnId(key))
                || depends_on_row(bound) || bound.is_volatile()
                || !bound.exceeds_volatility(Volatility::Immutable)
                || bound.contains_aggregate() || bound.contains_window()
                || bound.contains_set_returning_call()
            {
                continue;
            }
            let Some(ty) = bound.try_return_type().filter(|ty| ty.is_signed_integer()) else { continue };
            let program = codegen::session_expression(bound, &[])?;
            *bound = Expr::Parameter(BoundParameter::Value {
                index: parameters + self.0.len(),
                parameter_type: ty.clone(),
            });
            self.0.push(program);
        }
        Ok(())
    }

    pub(super) fn initialize(&self, spi: &Spi<'_>, values: &mut Vec<ScalarValue>) -> error::Result<()> {
        if self.0.is_empty() { return Ok(()); }
        spi.evaluate(|eval| {
            for program in &self.0 {
                values.push(program.evaluate_with_values(&[], values, eval)?);
            }
            Ok(())
        })
    }
}

pub(super) enum Purpose<'a> {
    Query,
    ReturnQuery,
    Cursor {
        locator: Option<&'a mut Option<catalog::RelationVersion>>,
        bounds: &'a mut CursorBounds,
        parameters: usize,
    },
    Expression(&'a mut bool),
}

/// A cursor may need an extra physical locator column. Expression callers
/// can request the planner's constant-expression classification separately.
pub(super) fn prepare(
    access: &Access<'_>,
    parsed: &crate::ParsedStatement<'_>,
    statement: crate::Statement<'_>,
    mode: Parameters<'_>,
    purpose: Purpose<'_>,
) -> error::Result<Option<ReadPlan>> {
    let query = match statement {
        crate::Statement::Select {
            query,
            explain: None,
        } if matches!(purpose, Purpose::ReturnQuery) => {
            return prepare_select(access, query, mode)
                .map(Some)
                .map_err(|err| parsed.locate(err));
        }
        crate::Statement::Ddl(crate::DdlStatement::CreateAs { .. })
            if matches!(purpose, Purpose::ReturnQuery) =>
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
        crate::Statement::Write(write) if matches!(purpose, Purpose::Cursor { .. }) => {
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
    if let Purpose::Cursor { locator, bounds, parameters } = purpose {
        if let Some(locator) = locator {
            *locator = analyzed.cursor_locator()?;
        }
        bounds.bind(&mut analyzed, resolver, parameters)?;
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
    let catalog = binding::state::Binder::simple(access.resolver()?);
    let input = query::Expr::Parameter(query::BoundParameter::Value {
        index: 0,
        parameter_type: source.sql_type(),
    });
    let assigned = binding::assignment_expression(&catalog, input, target.sql_type())?;
    let program = codegen::row_assignment(&assigned, &[], target.sql_type())?;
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
