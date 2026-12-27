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

//! Keep one parameterized read plan in a routine invocation. A retained
//! plan owns no access, row values, catalog handles or execution state.
use super::*;
use crate::session::prepared::ReadScope;

pub(in crate::session::ddl::language) struct SavedRead {
    source: Box<[u8]>,
    scope: ReadScope,
    resolution: Resolution,
    ids: Box<[usize]>,
    plan: Arc<ReadPlan>,
}

fn parameter_types_match(plan: &ReadPlan, args: &Arguments) -> bool {
    args.types.iter().enumerate().all(|(i, ty)| ty.as_ref() == plan.parameter_type(i))
}

impl SavedRead {
    pub(super) fn new(
        access: &Access<'_>,
        source: &[u8],
        resolution: &Resolution,
        ids: &[usize],
        args: &Arguments,
        plan: &Arc<ReadPlan>,
    ) -> error::Result<Option<Box<Self>>> {
        if resolution.expanded || resolution.names.is_none()
            || plan.expanded || plan.locks_rows || plan.retained_ctes.is_some()
            || plan.timeout_hint_us().is_some()
            || ids.len() != args.types.len()
            || !parameter_types_match(plan, args)
        {
            return Ok(None);
        }
        let Some((binding, _)) = plan.plain_serial_scan() else { return Ok(None) };
        let Some(scope) = ReadScope::capture(access, Some(binding))? else { return Ok(None) };
        Ok(Some(Box::new(Self {
            source: source.into(),
            scope,
            resolution: resolution.clone(),
            ids: ids.into(),
            plan: plan.clone(),
        })))
    }

    fn reopen(&self, access: &Access<'_>) -> error::Result<Option<Arc<ReadPlan>>> {
        Ok(self.scope.reopen(access)?.then(|| self.plan.clone()))
    }
}

impl Invocation<'_, '_> {
    pub(super) fn can_save_read(&self, source: &[u8], dynamic: bool) -> bool {
        !dynamic && source.len() <= 4096 && self.routine.is_some()
            && self.session.routine_stack.is_top_level()
            && self.session.worker.is_none() && self.session.temporary.get().is_none()
            && self.run.settings.borrow().is_none()
    }

    pub(super) fn try_saved_read(
        &self,
        source: &[u8],
        locals: &mut dyn sql_spi::Parameters,
        demand: Demand,
        names: bool,
        access: &Access<'_>,
    ) -> error::Result<Option<Executed>> {
        // Release the borrow before calling the parameter provider or SQL.
        let saved = self.saved_read.borrow_mut().take_if(|read| read.source.as_ref() == source);
        let Some(saved) = saved else { return Ok(None) };
        if !saved.scope.current(access) || !saved.resolution.matches(locals) {
            return Ok(None);
        }
        let args = arguments(locals, &saved.ids, names).map_err(|err| {
            if matches!(demand, Demand::Discard) { err } else { sql_context(err, source) }
        })?;
        if !parameter_types_match(&saved.plan, &args) {
            return Ok(None);
        }
        let result = self.execute_read(source, args, demand, None, |access, _| saved.reopen(access))?;
        if result.is_some() {
            self.saved_read.replace(Some(saved));
        }
        Ok(result)
    }

    // A miss is reported only before reading a row. Both paths use the
    // same statement retry, pending checks, SQL errors and row demand.
    pub(super) fn execute_read(
        &self,
        source: &[u8],
        args: Arguments,
        demand: Demand,
        outer: Option<&Access<'_>>,
        prepare: impl Fn(&Access<'_>, &Arguments) -> error::Result<Option<Arc<ReadPlan>>>,
    ) -> error::Result<Option<Executed>> {
        let nested = self.nested();
        let writable = self.pending.borrow().is_some();
        let capture = !matches!(demand, Demand::Discard);
        let execute = |access: &Access<'_>, checks: &mut DeferredChecks| {
            let plan = prepare(access, &args);
            // A DDL lock wait can invalidate any earlier lookup.
            if outer.is_none() && nested.can_rebind() && access.needs_rebind(&plan)? {
                return Err(error::transaction::Failure::StaleWrite.into());
            }
            let Some(plan) = plan? else { return Ok(None) };
            self.check_worker_read(access, &plan)?;
            let run = spi::Run {
                settings: access.statement_settings.unwrap_or(self.run.settings),
                ..self.run
            };
            let rows = spi::read(
                self.session, access, &plan, &args.values, demand,
                writable.then_some(checks), run,
            ).map_err(|err| if capture { sql_context(err, source) } else { err })?;
            Ok(Some((rows, if capture { columns(plan.columns())? } else { Vec::new() })))
        };
        let (result, checks) = if let Some(access) = outer {
            let mut checks = DeferredChecks::default();
            (execute(access, &mut checks)?, checks)
        } else {
            nested.statement(execute)?
        };
        let Some((rows, columns)) = result else { return Ok(None) };
        if let Some(pending) = self.pending.borrow_mut().as_deref_mut() {
            pending.append(checks);
        }
        Ok(Some(Executed {
            kind: CommandKind::Query,
            columns,
            row: rows.first,
            arguments: args,
            processed: rows.processed,
        }))
    }
}
