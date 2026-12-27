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
use std::cell::Cell;

pub(super) struct ScalarPlan {
    pub(super) expression: physical_expr::PreparedExpression,
    pub(super) ids: Vec<usize>,
    pub(super) columns: Vec<Column>,
    pub(super) scope: Option<Arc<ReadScope>>,
    constant: bool,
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
        }))
    }

    pub(super) fn retained_bytes(&self) -> usize {
        self.expression.retained_bytes()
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
                initial,
                services,
            })
        } else {
            let services = Immutable {
                calls: host.scalar_calls(),
                context: host.scalar_context(),
                generation: &host.expression_epoch,
                epoch: host.expression_epoch.get(),
            };
            Box::new(ScalarExecution {
                plan: self,
                initial,
                services,
            })
        }
    }
}

struct ScalarExecution<S> {
    plan: Arc<ScalarPlan>,
    initial: Row,
    services: S,
}

enum Evaluation {
    First,
    Repeat,
}

trait Services {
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
                (host.environment(), host.query_snapshot()?)
            }
        };
        let access = env.access_at(snapshot);
        // A miss must precede all effects. After dispatch even an error is
        // final, since the routine may already have written or emitted notices.
        if matches!(evaluation, Evaluation::Repeat) && !self.scope.reopen(&access)? {
            return Ok(None);
        }
        host.invalidate_expressions();
        let spi = spi::Spi::new(
            host.session,
            &access,
            host.run,
            host.pending.borrow().is_some(),
        );
        let control = host.run.control;
        let value = spi.evaluate(|eval| {
            let execution = control.execution();
            let context = physical_expr::EvalContext {
                interrupt_poll: control.frontend_poll(host.interrupt_poll),
                ..eval.with_control(&execution)
            };
            Ok(run(&context)?)
        })?;
        spi.publish(host.pending.borrow_mut().as_deref_mut());
        Ok(Some(value))
    }
}

impl<S: Services> Plan for ScalarExecution<S> {
    fn columns(&self) -> &[Column] {
        &self.plan.columns
    }

    fn parameterized(&self) -> bool {
        !self.initial.is_empty()
    }

    fn constant(&self) -> bool {
        self.plan.constant
    }

    fn expression_parameters(&self) -> Option<&[usize]> {
        Some(&self.plan.ids)
    }

    fn try_evaluate_with<'a>(
        &self,
        fetch: &'a dyn Fn(usize) -> Option<&'a ScalarValue>,
    ) -> error::Result<Option<ScalarValue>> {
        self.services.evaluate(Evaluation::Repeat, |ctx| {
            self.plan.expression.evaluate_lazy(fetch, ctx)
        })
    }

    fn try_evaluate(&self, values: &[ScalarValue]) -> error::Result<Option<ScalarValue>> {
        self.services.evaluate(Evaluation::Repeat, |ctx| {
            self.plan.expression.evaluate(values, ctx)
        })
    }

    fn read_scalar(&self) -> error::Result<ScalarValue> {
        self.services
            .evaluate(Evaluation::First, |ctx| {
                self.plan.expression.evaluate(&self.initial, ctx)
            })?
            .ok_or_else(sql_error::invalid_row)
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
