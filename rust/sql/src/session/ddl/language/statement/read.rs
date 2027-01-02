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

//! Retain static reads by statement position for one invocation. Each
//! execution rebinds local values and reopens the current read scope.
use super::*;
use crate::session::prepared::ReadScope;

pub(in crate::session::ddl::language) struct SavedRead {
    source: Box<[u8]>,
    _charge: executor::Reservation,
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
        memory: &executor::MemoryBudget,
    ) -> error::Result<Option<Arc<Self>>> {
        if resolution.expanded || resolution.names.is_none()
            || ids.len() != args.types.len()
            || !parameter_types_match(plan, args)
        {
            return Ok(None);
        }
        let Some((Some(binding), bytes)) = plan.generic_read() else { return Ok(None) };
        let Some(scope) = ReadScope::capture(access, Some(binding))? else { return Ok(None) };
        let bytes = bytes + size_of::<Self>() + source.len() + scope.heap_bytes()
            + resolution.heap_bytes() + size_of_val(ids) + 6 * size_of::<usize>();
        let mut charge = memory.reserve();
        if charge.grow(bytes).is_err() {
            return Ok(None);
        }
        Ok(Some(Arc::new(Self {
            source: source.into(),
            _charge: charge,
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
        !dynamic && source.len() <= 4096 && self.cache_identity.is_some()
            && self.session.routine_stack.is_top_level()
            && self.session.worker.is_none() && self.session.temporary.get().is_none()
            && self.run.settings.borrow().is_none()
    }

    pub(super) fn try_saved_read(
        &self,
        site: usize,
        source: &[u8],
        locals: &mut dyn sql_spi::Parameters,
        demand: Demand,
        names: bool,
        access: &Access<'_>,
    ) -> error::Result<Option<Executed>> {
        // Release the borrow before calling the parameter provider or SQL.
        let Some(saved) = self.saved_reads.borrow().get(&site).cloned() else { return Ok(None) };
        if saved.source.as_ref() != source || !saved.scope.current(access) || !saved.resolution.matches(locals) {
            self.saved_reads.borrow_mut().remove(&site);
            return Ok(None);
        }
        let args = arguments(locals, &saved.ids, names, &[]).map_err(|err| {
            if matches!(demand, Demand::Discard) { err } else { sql_context(err, source) }
        })?;
        let result = if parameter_types_match(&saved.plan, &args) {
            self.execute_read(source, args, demand, None, |access, _| saved.reopen(access))?
        } else {
            None
        };
        if result.is_none() {
            self.saved_reads.borrow_mut().remove(&site);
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
        let env = self.environment();
        let nested = self.nested(env.transaction());
        let writable = self.pending.borrow().is_some();
        let capture = !matches!(demand, Demand::Discard);
        let execute = |access: &Access<'_>, checks: &mut DeferredChecks| {
            let plan = prepare(access, &args);
            // A DDL lock wait can invalidate any earlier lookup.
            if outer.is_none() && nested.can_rebind() && access.needs_rebind(&plan)? {
                return Err(error::transaction::Failure::StaleWrite.into());
            }
            let Some(plan) = plan? else { return Ok(None) };
            self.session.check_worker_read(access, &plan)?;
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
