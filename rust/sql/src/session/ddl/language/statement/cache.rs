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

//! Only top-level built-ins can outlive a statement. Nested plans and
//! expressions with stored calls share a statement-local plan set.

use super::{
    ExpressionServices, ExpressionSite, Invocation, Oid, RefCell, Resolution, Row, ScalarPlan,
    SqlType,
};
use std::{cell::RefMut, sync::Arc};

const MAX_BOUND_CASTS: usize = 32;
const MAX_BYTES: usize = 256 * 1024;

pub(in crate::session) struct ScalarPlans {
    set: RefCell<Option<PlanSet>>,
    memory: executor::MemoryBudget,
}

impl ScalarPlans {
    pub(in crate::session) fn new(memory: executor::MemoryBudget) -> Self {
        Self { set: RefCell::default(), memory }
    }
}

struct PlanSet {
    settings: variables::PlanSettings,
    generation: u64,
    entries: Vec<Entry>,
    eviction: fastrand::Rng,
}

enum Entry {
    // The site can change on recompilation. Keep it with the session's
    // cache key so the shared plan remains immutable.
    Scalar(ExpressionSite, Arc<SavedScalar>),
    Cast(Oid, Arc<SavedCast>),
}

impl Entry {
    fn retained_bytes(&self) -> usize {
        match self {
            Self::Scalar(_, saved) => saved.plan.charge.as_ref().expect("cached scalar reservation").bytes(),
            Self::Cast(_, plan) => plan.charge.bytes(),
        }
    }
}

pub(super) struct SavedCast {
    source: Oid,
    target: Oid,
    charge: executor::Reservation,
    pub(super) plan: physical_expr::PreparedExpression,
}

impl SavedCast {
    fn accepts(&self, source: Oid, target: Oid) -> bool {
        self.source == source && self.target == target
    }
}

/// Cast execution bindings live until the next visibility change. A
/// subtransaction or nested routine may bind a plan without publishing it
/// to this session. Never hold a borrow across expression evaluation.
#[derive(Default)]
pub(in crate::session::ddl::language) struct BoundCasts(RefCell<Vec<Arc<SavedCast>>>);

impl BoundCasts {
    pub(in crate::session::ddl::language) fn clear(&self) {
        self.0.borrow_mut().clear();
    }

    pub(super) fn find(&self, source: Oid, target: Oid) -> Option<Arc<SavedCast>> {
        self.0.borrow().iter().find(|c| c.accepts(source, target)).cloned()
    }

    pub(super) fn bind(&self, cast: Arc<SavedCast>) {
        let mut entries = self.0.borrow_mut();
        if entries.len() < MAX_BOUND_CASTS {
            entries.push(cast);
        }
    }
}

struct SavedScalar {
    routine: (Oid, Oid),
    parameters: Vec<Option<SqlType>>,
    resolution: Resolution,
    plan: Arc<ScalarPlan>,
}

#[derive(Clone, Copy)]
pub(super) struct Scope<'a> {
    plans: &'a ScalarPlans,
    settings: &'a variables::SessionSettings,
    generation: u64,
    routine: Oid,
    role: Oid,
}

impl Invocation<'_, '_> {
    pub(super) fn save_cast(
        &self, scope: Option<Scope<'_>>, source: Oid, target: Oid,
        plan: physical_expr::PreparedExpression,
    ) {
        let bytes = size_of::<Entry>() + size_of::<SavedCast>() + 2 * size_of::<usize>()
            + plan.retained_bytes();
        let mut shared = scope.as_ref().and_then(|s| s.writable().map(|set| (s, set)));
        let charge = match shared.as_mut().and_then(|(s, set)| set.reserve(&s.plans.memory, bytes)) {
            Some(charge) => charge,
            None => {
                // Private plans must stay within the active query's budget.
                shared = None;
                let mut charge = self.session.memory.for_optional_cache(self.run.control).reserve();
                if charge.grow(bytes).is_err() {
                    return;
                }
                charge
            }
        };
        let cast = Arc::new(SavedCast { source, target, plan, charge });
        if let Some((scope, mut set)) = shared {
            set.entries.push(Entry::Cast(scope.role, cast.clone()));
        }
        self.casts.bind(cast);
    }

    fn statement_plans(&self) -> Option<&ScalarPlans> {
        let statement = self.session.statement.as_ref()?;
        Some(statement.scalar_plans.get_or_init(|| {
            Box::new(ScalarPlans::new(self.session.memory.for_optional_cache(self.run.control)))
        }))
    }

    // The temporary namespace is not part of PlanSettings. Keep its
    // expressions local to this statement and catalog generation, just
    // like expressions bound after a change of visibility.
    fn uses_session_plans(&self) -> bool {
        self.expression_epoch.get() == 0 && self.session.routine_stack.is_top_level()
            && self.session.temporary.get().is_none()
    }

    pub(super) fn save_expression(
        &self, entry: Option<(Scope<'_>, ExpressionSite)>, parameters: Vec<Option<SqlType>>,
        resolution: Resolution, mut plan: ScalarPlan,
    ) -> Arc<ScalarPlan> {
        // A stored call may only enter the statement, even at top level.
        let target = entry.and_then(|(mut scope, sql)| {
            if plan.scope.is_some() {
                scope.plans = self.statement_plans()?;
            }
            Some((scope, sql))
        });
        if let Some((scope, sql)) = target {
            if let Some(mut set) = scope.writable() {
                return set.save(&scope, sql, parameters, resolution, plan);
            }
        }
        // Private expressions (e.g. anonymous blocks) have no session entry.
        let mut charge = self.session.memory.for_optional_cache(self.run.control).reserve();
        if charge.grow(plan.retained_bytes()).is_ok() {
            plan.charge = Some(charge);
        }
        Arc::new(plan)
    }

    // Built-in immutable expressions need the current catalog but read no
    // rows. Reuse only the binding, never a previous call's values or frame.
    pub(super) fn bind_slots(
        &self, site: &ExpressionSite, locals: &dyn sql_spi::Parameters, usage: sql_spi::ExpressionUse,
    ) -> error::Result<Option<sql_spi::Expression<'_>>> {
        let ExpressionServices::Borrowed { frame, .. } = &self.expression_services else {
            return Ok(None);
        };
        let current = frame.enclosing;
        let Some(scope) = self.plan_cache(current, self.session.execution_settings()) else {
            return Ok(None);
        };
        let Some((_, saved)) = scope.find(|source| source.same_site(site)) else { return Ok(None) };
        if saved.plan.scope.is_some() {
            return Ok(None);
        }
        // Stable functions inherit the enclosing snapshot. A volatile
        // function must check the catalog that a fresh snapshot would see.
        if self.caller_snapshot.is_none() && self.session.instance.engine()
            .snapshot_catalog_generation(self.tx, current)? != Some(scope.generation)
        {
            return Ok(None);
        }
        Ok(saved.plan.bind_slots(self, locals, usage))
    }

    pub(super) fn rebind_expression(
        &self, scope: Scope<'_>, sql: &[u8], locals: &mut dyn sql_spi::Parameters,
        site: Option<&ExpressionSite>,
    ) -> error::Result<Option<(Arc<ScalarPlan>, Row)>> {
        // Only a session miss can require a second lookup. Never allocate
        // a statement plan set just to search it.
        let same_sql = |source: &ExpressionSite| &source[..] == sql;
        let saved = scope.find(same_sql).or_else(|| {
            if !self.uses_session_plans() {
                return None;
            }
            let plans = self.session.statement.as_ref()?.scalar_plans.get()?;
            Scope { plans, ..scope }.find(same_sql)
        });
        // Release all cache borrows before callbacks. If names or parameter
        // types changed, plan again instead of asking for the same input twice.
        let Some((found, saved)) = saved else { return Ok(None) };
        Ok(saved.rebind(locals)?.map(|row| {
            // Recompilation gives the expression a new site. Only adopt
            // it after replaying every name and declared type.
            if let Some(site) = site.filter(|_| saved.plan.scope.is_none()) {
                found.remember_site(&saved, site);
            }
            (saved.plan.clone(), row)
        }))
    }

    pub(super) fn can_reuse_expression(&self) -> bool {
        self.cache_identity.is_some() && self.run.settings.borrow().is_none()
            && self.session.worker.is_none()
    }

    // Never retain a private catalog view or a binding from a changed role.
    pub(super) fn plan_cache<'a>(
        &'a self,
        snapshot: &engine::Snapshot,
        settings: &'a variables::SessionSettings,
    ) -> Option<Scope<'a>> {
        let (routine, role) = self.cache_identity?;
        if role.0 != settings.current_role() || !self.can_reuse_expression() {
            return None;
        }
        let generation = snapshot.catalog_generation()?;
        Some(Scope {
            plans: if self.uses_session_plans() {
                self.session.plans.scalars()
            } else {
                self.statement_plans()?
            },
            settings,
            generation,
            routine,
            role,
        })
    }
}

impl Scope<'_> {
    fn lookup<T>(&self, find: impl FnOnce(&PlanSet) -> Option<T>) -> Option<T> {
        let mut slot = self.plans.set.borrow_mut();
        let set = slot.as_ref()?;
        if self.generation != set.generation || !set.settings.matches(self.settings) {
            *slot = None;
            return None;
        }
        find(set)
    }

    fn writable(&self) -> Option<RefMut<'_, PlanSet>> {
        let set = RefMut::map(self.plans.set.borrow_mut(), |slot| {
            slot.get_or_insert_with(|| PlanSet {
                settings: self.settings.plan_settings(),
                generation: self.generation,
                entries: Vec::new(),
                // Reproducible replacement, independent of SQL random().
                eviction: fastrand::Rng::with_seed(0),
            })
        });
        // Preparation can reenter SQL. Never publish into another environment.
        if self.generation != set.generation || !set.settings.matches(self.settings) {
            return None;
        }
        Some(set)
    }

    fn find(self, matches: impl Fn(&ExpressionSite) -> bool) -> Option<(Self, Arc<SavedScalar>)> {
        self.lookup(|set| {
            set.entries.iter().rev().find_map(|entry| match entry {
                Entry::Scalar(source, p) if p.routine == (self.routine, self.role) && matches(source) => {
                    Some((self, p.clone()))
                }
                _ => None,
            })
        })
    }

    fn remember_site(&self, saved: &Arc<SavedScalar>, site: &ExpressionSite) {
        // A callback can reenter SQL and evict the original entry.
        let mut slot = self.plans.set.borrow_mut();
        let Some(set) = slot.as_mut() else { return };
        for entry in set.entries.iter_mut().rev() {
            if let Entry::Scalar(source, plan) = entry {
                if Arc::ptr_eq(plan, saved) {
                    *source = site.clone();
                    return;
                }
            }
        }
    }

    pub(super) fn cast(&self, source: Oid, target: Oid) -> Option<Arc<SavedCast>> {
        self.lookup(|set| {
            set.entries.iter().rev().find_map(|entry| match entry {
                Entry::Cast(role, p) if *role == self.role && p.accepts(source, target) => {
                    Some(p.clone())
                }
                _ => None,
            })
        })
    }
}

impl PlanSet {
    // A repeated sequential scan just larger than the cache misses on
    // every entry with FIFO. Random replacement also admits later routines.
    fn evict(&mut self) -> Option<Entry> {
        if self.entries.is_empty() {
            return None;
        }
        let index = self.eviction.usize(..self.entries.len());
        Some(self.entries.swap_remove(index))
    }

    fn reserve(&mut self, memory: &executor::MemoryBudget, bytes: usize) -> Option<executor::Reservation> {
        if bytes > MAX_BYTES {
            return None;
        }
        // Bound the retained plans by their actual charges. A fixed entry
        // count evicts an entire working set of small expressions in a loop.
        let mut retained = self.entries.iter().map(Entry::retained_bytes).sum::<usize>();
        while retained > MAX_BYTES - bytes {
            retained -= self.evict()?.retained_bytes();
        }
        // Active callers may still hold reservations for evicted plans.
        let mut charge = memory.reserve();
        while charge.grow(bytes).is_err() {
            self.evict()?;
        }
        Some(charge)
    }

    fn save(
        &mut self, scope: &Scope<'_>, sql: ExpressionSite, parameters: Vec<Option<SqlType>>,
        resolution: Resolution, mut plan: ScalarPlan,
    ) -> Arc<ScalarPlan> {
        let routine = (scope.routine, scope.role);
        self.entries.retain(|entry| {
            !matches!(entry, Entry::Scalar(source, p) if p.routine == routine && source[..] == sql[..])
        });
        // The site and binding each add an Arc allocation to the shared plan.
        let bytes = size_of::<Entry>() + size_of::<SavedScalar>() + 4 * size_of::<usize>()
            + sql.len() + resolution.heap_bytes() + plan.retained_bytes()
            + parameters.capacity() * size_of::<Option<SqlType>>();
        let Some(charge) = self.reserve(&scope.plans.memory, bytes) else {
            return Arc::new(plan);
        };
        plan.charge = Some(charge);
        let plan = Arc::new(plan);
        let saved = Arc::new(SavedScalar {
            routine, parameters, resolution, plan: plan.clone(),
        });
        self.entries.push(Entry::Scalar(sql, saved));
        plan
    }
}

impl SavedScalar {
    // Replay every simple-name lookup, including negative results. IDs are
    // local to this binding and cannot be treated as language variable slots.
    fn rebind(&self, locals: &mut dyn sql_spi::Parameters) -> error::Result<Option<Row>> {
        // Scalar plans have no FROM, subqueries or output references.
        // There is no competing column, but locals can still shadow each other.
        if !self.resolution.names_match(locals) {
            return Ok(None);
        }
        let mut values = Row::with_capacity(self.parameters.len());
        for (id, expected) in self.plan.ids.iter().zip(&self.parameters) {
            let (ty, value) = locals.value(*id, false)?;
            if expected.as_ref() != Some(&ty) {
                return Ok(None);
            }
            values.push(value);
        }
        Ok(Some(values))
    }
}
