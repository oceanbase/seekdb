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

//! A shared program owns no snapshot, caller services or argument values.
//! Each binding owns its first evaluation and can be dropped independently.
use super::*;
use crate::{select::ScalarProgram, session::prepared::ReadScope};
use std::cell::{Cell, RefMut};

pub(super) struct ScalarPlan {
    pub(super) expression: physical_expr::PreparedExpression,
    pub(super) ids: Vec<usize>,
    pub(super) columns: Vec<Column>,
    pub(super) scope: Option<Arc<ReadScope>>,
    constant: bool,
    // A live execution can outlast its cache entry. Only charged programs
    // may remain in a caller's frame after the first evaluation.
    pub(super) charge: Option<executor::Reservation>,
}

impl ScalarPlan {
    pub(super) fn prepare(
        query: &ReadPlan,
        access: &Access<'_>,
        info: &spi::Expression,
        types: &[Option<SqlType>],
        mut ids: Vec<usize>,
        allow_calls: bool,
    ) -> error::Result<Option<Self>> {
        if !info.simple || !access.bindings.borrow().is_empty() || (!info.immutable && !allow_calls)
        {
            return Ok(None);
        }
        // Both the original query and the final program must permit the
        // chosen execution environment. Optimization can erase dependencies.
        let (expression, scope) = match query.prepare_expression(types, &ids) {
            Some(ScalarProgram::Builtins(program)) if info.immutable => (program, None),
            Some(ScalarProgram::StoredCalls(program)) if allow_calls => {
                let Some(scope) = ReadScope::capture(access, None)? else {
                    return Ok(None);
                };
                (program, Some(Arc::new(scope)))
            }
            _ => return Ok(None),
        };
        if ids.is_empty() {
            ids.extend(0..types.len());
        }
        Ok(Some(Self {
            expression,
            ids,
            columns: columns(query.columns())?,
            scope,
            constant: info.constant,
            charge: None,
        }))
    }

    pub(super) fn retained_bytes(&self) -> usize {
        size_of::<Self>() + 2 * size_of::<usize>() + self.expression.retained_bytes()
            + self.columns.capacity() * size_of::<Column>()
            + self.columns.iter().map(|(name, _)| name.capacity()).sum::<usize>()
            + self.ids.capacity() * size_of::<usize>()
            + self.scope.as_deref().map_or(0, size_of_val)
    }

    // Select services once per binding. Both kinds run the same prepared
    // SQL program, with different lifetimes for their execution context.
    pub(super) fn bind<'a>(
        self: Arc<Self>,
        host: &'a Invocation<'_, '_>,
        initial: Row,
        env: Environment<'a>,
        snapshot: engine::Snapshot,
    ) -> Box<dyn Plan + 'a> {
        if let Some(scope) = &self.scope {
            let services = Statement {
                host,
                scope: scope.clone(),
                first: Cell::new(Some((env, snapshot))),
            };
            Box::new(ScalarExecution {
                plan: self,
                initial: Cell::new(Some(initial)),
                services,
            })
        } else {
            self.bind_immutable(host, initial)
        }
    }

    /// Only a validated immutable program can borrow this frame's inputs.
    /// A miss must precede evaluation, including for short-circuited slots.
    pub(super) fn bind_slots<'a>(
        self: &Arc<Self>,
        host: &'a Invocation<'_, '_>,
        locals: &dyn sql_spi::Parameters,
        usage: sql_spi::ExpressionUse,
    ) -> Option<sql_spi::Expression<'a>> {
        debug_assert!(self.scope.is_none());
        if matches!(usage, sql_spi::ExpressionUse::Once) {
            let [(_, ty)] = &*self.columns else { return None };
            let ty = ty.builtin()?;
            if !self.ids.iter().all(|&id| locals.scalar(id).is_some()) {
                return None;
            }
            let result = self.expression.evaluate_lazy(&|id| locals.scalar(id), host.scalar_context())
                .map_err(|error| host.scalar_calls().execution_error(error.into()));
            return Some(sql_spi::Expression::Scalar {
                ty, parameterized: !self.ids.is_empty(), constant: self.constant, result,
            });
        }
        let mut values = Row::with_capacity(self.ids.len());
        for &id in &self.ids {
            values.push(locals.scalar(id)?.clone());
        }
        Some(sql_spi::Expression::Plan(self.clone().bind_immutable(host, values)))
    }

    fn bind_immutable<'a>(
        self: Arc<Self>, host: &'a Invocation<'_, '_>, initial: Row,
    ) -> Box<dyn Plan + 'a> {
        debug_assert!(self.scope.is_none());
        let services = Immutable::new(host);
        Box::new(ScalarExecution { plan: self, initial: Cell::new(Some(initial)), services })
    }
}

struct ScalarExecution<S> {
    plan: Arc<ScalarPlan>,
    initial: Cell<Option<Row>>,
    services: S,
}

enum Evaluation {
    First,
    Repeat,
}

trait Services {
    fn first(
        &self,
        run: impl FnOnce(&physical_expr::EvalContext<'_>) -> Result<ScalarValue, physical_expr::Error>,
    ) -> error::Result<ScalarValue> {
        self.evaluate(Evaluation::First, run)?.ok_or_else(sql_error::invalid_row)
    }

    fn evaluate(
        &self,
        evaluation: Evaluation,
        run: impl FnOnce(&physical_expr::EvalContext<'_>) -> Result<ScalarValue, physical_expr::Error>,
    ) -> error::Result<Option<ScalarValue>>;
}

struct Immutable<'a, 'call> {
    calls: &'a functions::Calls<'call>,
    context: &'a physical_expr::EvalContext<'call>,
    generation: &'a Cell<u64>,
    epoch: u64,
}

impl<'a, 'call> Immutable<'a, 'call> {
    fn new(host: &'a Invocation<'call, '_>) -> Self {
        Self {
            calls: host.scalar_calls(),
            context: host.scalar_context(),
            generation: &host.expression_epoch,
            epoch: host.expression_epoch.get(),
        }
    }
}

impl Services for Immutable<'_, '_> {
    fn evaluate(
        &self,
        evaluation: Evaluation,
        run: impl FnOnce(&physical_expr::EvalContext<'_>) -> Result<ScalarValue, physical_expr::Error>,
    ) -> error::Result<Option<ScalarValue>> {
        if matches!(evaluation, Evaluation::Repeat) && self.epoch != self.generation.get() {
            return Ok(None);
        }
        run(self.context)
            .map(Some)
            .map_err(|e| self.calls.execution_error(e.into()))
    }
}

struct Statement<'a, 'call, 'tx> {
    host: &'a Invocation<'call, 'tx>,
    scope: Arc<ReadScope>,
    first: Cell<Option<(Environment<'a>, engine::Snapshot)>>,
}

type StatementSpi<'a> = spi::Spi<'a, Access<'a>>;
type SpiSlot<'a> = OnceCell<Option<StatementSpi<'a>>>;
type CallSlot<'a> = Option<functions::Calls<'a>>;

/// The caller keeps these fixed-size slots on its stack. Retaining them on
/// the query heap could starve a later operator of working memory. Calls
/// borrows the access and deferred checks from the longer-lived SPI slot.
pub(in crate::session::ddl::language) struct StatementFrame<'a> {
    owner: &'a engine::Transaction,
    pub(super) enclosing: &'a engine::Snapshot,
    retained: &'a SpiSlot<'a>,
    calls: RefCell<CallSlot<'a>>,
}

impl<'a> StatementFrame<'a> {
    pub(in crate::session::ddl::language) fn new(
        owner: &'a engine::Transaction,
        enclosing: &'a engine::Snapshot,
        retained: &'a SpiSlot<'a>,
    ) -> Self {
        Self { owner, enclosing, retained, calls: RefCell::default() }
    }

    fn acquire(
        &self,
        host: &Invocation<'a, '_>,
        snapshot: &engine::Snapshot,
    ) -> Option<(&'a StatementSpi<'a>, RefMut<'_, CallSlot<'a>>)> {
        // A recursive evaluation must get independent scratch and checks.
        let calls = self.calls.try_borrow_mut().ok()?;
        let retained = self.retained.get_or_init(|| {
            if host.transactions.is_some() || !host.transitions.is_empty() {
                return None;
            }
            let snapshot = snapshot.retain_shared_read(self.enclosing)?;
            let env = host.session.environment(self.owner, host.run.settings);
            let access = env.session_access(snapshot)?;
            let writable = host.pending.borrow().is_some();
            Some(spi::Spi::new(host.session, access, host.run, writable))
        });
        let spi = retained.as_ref()?;
        let access = spi.access();
        // The access borrows one execution identity. ReadScope independently
        // rechecks the plan's role, settings and catalog before dispatch.
        if !access.snapshot.can_share_read_view(snapshot)
            || !std::ptr::eq(access.settings?.1, host.session.execution_settings())
            || !access.bindings.borrow().is_empty()
        {
            return None;
        }
        Some((spi, calls))
    }
}

impl Services for Statement<'_, '_, '_> {
    fn evaluate(
        &self,
        evaluation: Evaluation,
        run: impl FnOnce(&physical_expr::EvalContext<'_>) -> Result<ScalarValue, physical_expr::Error>,
    ) -> error::Result<Option<ScalarValue>> {
        let host = self.host;
        // Consume the planning snapshot on the first pull. Each subsequent
        // execution observes the caller's current transaction and settings.
        let (env, snapshot) = match evaluation {
            Evaluation::First => self.first.take().ok_or_else(sql_error::invalid_row)?,
            Evaluation::Repeat => {
                if !host.can_reuse_expression() {
                    return Ok(None);
                }
                let env = host.environment();
                let snapshot = host.query_snapshot(&env)?;
                if let ExpressionServices::Borrowed { frame, .. } = &host.expression_services {
                    if let Some((spi, mut slot)) = frame.acquire(host, &snapshot) {
                        let bound = slot.get_or_insert_with(|| spi.calls());
                        let result = self.execute(evaluation, spi, bound, run);
                        if result.is_err() {
                            slot.take();
                        }
                        return result;
                    }
                }
                (env, snapshot)
            }
        };
        let spi = spi::Spi::new(
            host.session, env.access_at(snapshot), host.run, host.pending.borrow().is_some(),
        );
        self.execute(evaluation, &spi, &spi.calls(), run)
    }
}

impl Statement<'_, '_, '_> {
    fn execute(
        &self,
        evaluation: Evaluation,
        spi: &StatementSpi<'_>,
        calls: &functions::Calls<'_>,
        run: impl FnOnce(&physical_expr::EvalContext<'_>) -> Result<ScalarValue, physical_expr::Error>,
    ) -> error::Result<Option<ScalarValue>> {
        let host = self.host;
        // A miss must precede all effects. After dispatch even an error is
        // final, since the routine may already have written or emitted notices.
        if matches!(evaluation, Evaluation::Repeat) && !self.scope.reopen(spi.access())? {
            return Ok(None);
        }
        host.invalidate_expressions();
        let control = host.run.control;
        let execution = control.execution();
        let context = physical_expr::EvalContext {
            interrupt_poll: control.frontend_poll(host.interrupt_poll),
            ..calls.value_context(&execution)
        };
        let value = calls.evaluate_in(context, |eval| Ok(run(&eval)?));
        if value.is_ok() {
            spi.publish(host.pending.borrow_mut().as_deref_mut());
        } else {
            spi.publish(None);
        }
        value.map(Some)
    }
}

impl<S: Services> Plan for ScalarExecution<S> {
    fn columns(&self) -> &[Column] {
        &self.plan.columns
    }

    fn parameterized(&self) -> bool {
        !self.plan.ids.is_empty()
    }

    fn constant(&self) -> bool {
        self.plan.constant
    }

    fn expression_parameters(&self) -> Option<&[usize]> {
        self.plan.charge.as_ref().map(|_| self.plan.ids.as_slice())
    }

    fn try_evaluate_with<'a>(
        &self,
        fetch: &'a dyn Fn(usize) -> Option<&'a ScalarValue>,
    ) -> error::Result<Option<ScalarValue>> {
        self.services.evaluate(Evaluation::Repeat, |ctx| {
            self.plan.expression.evaluate_lazy(fetch, ctx)
        })
    }

    fn read_scalar(&self) -> error::Result<ScalarValue> {
        let initial = self.initial.take().ok_or_else(sql_error::invalid_row)?;
        self.services.first(|ctx| self.plan.expression.evaluate(&initial, ctx))
    }

    fn read(&self, demand: Demand) -> error::Result<Output> {
        let value = self.read_scalar()?;
        Ok(Output {
            processed: 1,
            first: (!matches!(demand, Demand::Discard)).then(|| vec![value]),
        })
    }

    fn stream(
        &self,
        _: StreamMode,
        receive: &mut dyn FnMut(Row) -> error::Result<bool>,
    ) -> error::Result<()> {
        receive(vec![self.read_scalar()?])?;
        Ok(())
    }

    fn open(self: Box<Self>, _: &str, _: &[u8], _: Option<bool>, _: bool) -> error::Result<u64> {
        // OPEN requires Purpose::Cursor, whose preparation keeps the full query.
        Err(sql_error::unsupported())
    }
}
