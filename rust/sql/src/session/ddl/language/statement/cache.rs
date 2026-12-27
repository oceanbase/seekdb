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

//! Session-local immutable SQL plans. Both casts and scalar expressions
//! share the same catalog and settings checks, retention limit and budget.

use super::{Invocation, Oid, RefCell, Resolution, Row, ScalarPlan, ScalarValue, SqlType};
use std::{cell::RefMut, collections::VecDeque, sync::Arc};

const MAX_PLANS: usize = 32;
const MAX_BYTES: usize = 256 * 1024;

/// One session owns these immutable plans. Retention is optional and
/// independently capped so it cannot consume a later query's working memory.
#[derive(Default)]
pub(in crate::session) struct ScalarPlans(RefCell<Option<PlanSet>>);

struct PlanSet {
    settings: variables::PlanSettings,
    generation: u64,
    entries: VecDeque<Entry>,
    memory: executor::MemoryBudget,
}

enum Entry {
    Scalar(Arc<SavedScalar>),
    Cast(Oid, Arc<SavedCast>),
}

pub(super) struct SavedCast {
    source: Oid,
    target: Oid,
    _charge: executor::Reservation,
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
        if entries.len() < MAX_PLANS {
            entries.push(cast);
        }
    }
}

struct SavedScalar {
    routine: (Oid, Oid),
    _charge: executor::Reservation,
    source: Box<[u8]>,
    parameters: Vec<Option<SqlType>>,
    resolution: Resolution,
    plan: Arc<ScalarPlan>,
}

#[derive(Clone, Copy)]
pub(super) struct Scope<'a> {
    pub(super) capture: Option<&'a std::cell::OnceCell<CapturedProjection>>,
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
        let bytes = size_of::<SavedCast>() + plan.retained_bytes();
        let mut shared = scope.as_ref().and_then(|s| s.writable().map(|set| (s.role, set)));
        let charge = match shared.as_mut().and_then(|(_, set)| set.reserve(bytes)) {
            Some(charge) => charge,
            None => {
                // Private plans must stay within the active query's budget.
                shared = None;
                let mut charge = self.session.memory.for_execution(self.run.control).reserve();
                if charge.grow(bytes).is_err() {
                    return;
                }
                charge
            }
        };
        let cast = Arc::new(SavedCast { source, target, plan, _charge: charge });
        if let Some((role, mut set)) = shared {
            set.entries.push_back(Entry::Cast(role, cast.clone()));
        }
        self.casts.bind(cast);
    }

    // Only a top-level call in the original role and settings can reuse
    // a plan. The generation check excludes private and stale catalog views.
    pub(super) fn plan_cache<'a>(
        &'a self,
        snapshot: &engine::Snapshot,
        settings: &'a variables::SessionSettings,
    ) -> Option<Scope<'a>> {
        let (routine, role) = self.routine?;
        if self.expression_epoch.get() != 0
            || self.run.settings.borrow().is_some()
            || self.session.temporary.get().is_some()
            || self.session.worker.is_some()
        {
            return None;
        }
        Some(Scope {
            capture: None,
            plans: &self.session.scalar_plans,
            settings,
            generation: snapshot.catalog_generation()?,
            routine,
            role,
        })
    }
}

impl Scope<'_> {
    fn lookup<T>(&self, find: impl FnOnce(&PlanSet) -> Option<T>) -> Option<T> {
        let mut slot = self.plans.0.borrow_mut();
        let set = slot.as_ref()?;
        if self.generation != set.generation || !set.settings.matches(self.settings) {
            *slot = None;
            return None;
        }
        find(set)
    }

    fn writable(&self) -> Option<RefMut<'_, PlanSet>> {
        let set = RefMut::map(self.plans.0.borrow_mut(), |slot| {
            slot.get_or_insert_with(|| PlanSet {
                settings: self.settings.plan_settings(),
                generation: self.generation,
                entries: VecDeque::new(),
                memory: executor::MemoryBudget::new(MAX_BYTES, None),
            })
        });
        // Preparation can reenter SQL. Never publish into another environment.
        if self.generation != set.generation || !set.settings.matches(self.settings) {
            return None;
        }
        Some(set)
    }

    pub(super) fn rebind(
        &self, sql: &[u8], locals: &mut dyn sql_spi::Parameters,
    ) -> error::Result<Option<(Arc<ScalarPlan>, Row)>> {
        // Release the cache borrow before callbacks into the language.
        let saved = self.lookup(|set| {
            set.entries.iter().rev().find_map(|entry| match entry {
                Entry::Scalar(p) if p.routine == (self.routine, self.role) && &*p.source == sql => {
                    Some(p.clone())
                }
                _ => None,
            })
        });
        let Some(saved) = saved else { return Ok(None) };
        Ok(saved.rebind(locals)?.map(|row| {
            self.capture(&saved);
            (saved.plan.clone(), row)
        }))
    }

    pub(super) fn save(
        &self, sql: &[u8], parameters: Vec<Option<SqlType>>,
        resolution: Resolution, plan: &Arc<ScalarPlan>,
    ) {
        if let Some(mut set) = self.writable() {
            set.save(self, sql, parameters, resolution, plan);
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
    fn reserve(&mut self, bytes: usize) -> Option<executor::Reservation> {
        if bytes > MAX_BYTES {
            return None;
        }
        // A full session must still be able to reuse the next expression.
        // Retire the oldest plans first. Live casts keep their reservations
        // until the invocation releases them, so the byte limit still applies.
        let mut charge = self.memory.reserve();
        if self.entries.len() >= MAX_PLANS {
            self.entries.pop_front()?;
        }
        while charge.grow(bytes).is_err() {
            self.entries.pop_front()?;
        }
        Some(charge)
    }

    fn save(
        &mut self, scope: &Scope<'_>, sql: &[u8], parameters: Vec<Option<SqlType>>,
        resolution: Resolution, plan: &Arc<ScalarPlan>,
    ) {
        let routine = (scope.routine, scope.role);
        self.entries.retain(|entry| {
            !matches!(entry, Entry::Scalar(p) if p.routine == routine && &*p.source == sql)
        });
        let names = resolution.names.iter().flatten()
            .map(|s| size_of::<String>() + s.capacity()).sum::<usize>();
        let bytes = size_of::<SavedScalar>() + size_of::<ScalarPlan>() + sql.len() + names
            + resolution.lookups.capacity() * size_of::<Option<usize>>()
            + plan.expression.retained_bytes() + plan.ids.capacity() * size_of::<usize>()
            + plan.columns.iter().map(|(name, _)| size_of::<sql_spi::Column>() + name.capacity()).sum::<usize>()
            + parameters.capacity() * size_of::<Option<SqlType>>();
        if let Some(charge) = self.reserve(bytes) {
            let saved = Arc::new(SavedScalar {
                routine, _charge: charge, source: sql.into(), parameters, resolution, plan: plan.clone(),
            });
            scope.capture(&saved);
            self.entries.push_back(Entry::Scalar(saved));
        }
    }
}

/// Statement-local reference to the immutable scalar bound during a
/// successful call. Eviction releases its charge and stops further reuse.
pub(in crate::session::ddl::language) struct Projection {
    scalar: std::sync::Weak<SavedScalar>,
}

pub(in crate::session::ddl::language) struct CapturedProjection {
    scalar: std::sync::Weak<SavedScalar>,
    settings: variables::PlanSettings,
    generation: u64,
}

impl Scope<'_> {
    // Capture only the entry actually used for this binding. A previous
    // invocation with the same routine and SQL need not have opted in.
    fn capture(&self, entry: &Arc<SavedScalar>) {
        if let Some(slot) = self.capture {
            slot.get_or_init(|| CapturedProjection {
                scalar: Arc::downgrade(entry),
                settings: self.settings.plan_settings(),
                generation: self.generation,
            });
        }
    }
}

impl CapturedProjection {
    // A volatile call can bind under a newer snapshot than its caller.
    // Publish only if both match. StatementRoutines checks the definition's
    // generation and settings on each subsequent lookup.
    pub(in crate::session::ddl::language) fn bind(
        self,
        def: &query::SqlFunction,
        generation: Option<u64>,
        settings: &variables::SessionSettings,
    ) -> Option<Projection> {
        if generation != Some(self.generation) || !self.settings.matches(settings) {
            return None;
        }
        // Both the language and the stored definition must allow a single
        // scalar. Only the plan actually used by this call is eligible.
        if !matches!(def.body, query::FunctionBody::Expression(_))
            || !def.notices.is_empty() || !def.assertions.is_empty()
        {
            return None;
        }
        // The language still owns casts, domains and constrained results.
        let plain = |ty: &SqlType| ty.builtin().is_some_and(|oid| !oid.pseudo())
            && ty.typmod() < 0 && !ty.is_domain();
        let saved = self.scalar.upgrade()?;
        let plan = &saved.plan;
        let matches = plain(&def.result) && def.args.iter().all(plain)
            && matches!(&*plan.columns, [(_, ty)] if ty == &def.result)
            && plan.ids.len() == saved.parameters.len()
            && plan.ids.iter().zip(&saved.parameters).all(|(&index, expected)|
                def.args.get(index).is_some_and(|ty| expected.as_ref() == Some(ty)));
        matches.then_some(Projection { scalar: self.scalar })
    }
}

impl Projection {
    #[inline(never)]
    pub(in crate::session::ddl::language) fn run(
        &self, args: &[ScalarValue], context: &physical_expr::EvalContext<'_>,
    ) -> Option<Result<ScalarValue, physical_expr::Error>> {
        let saved = self.scalar.upgrade()?;
        let plan = &saved.plan;
        Some(plan.expression.evaluate_lazy(&|i| args.get(i), context))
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
            let (ty, value) = locals.value(*id)?;
            if expected.as_ref() != Some(&ty) {
                return Ok(None);
            }
            values.push(value);
        }
        Ok(Some(values))
    }
}
