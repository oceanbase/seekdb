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

//! Join two ordinary relations once before applying MERGE actions. A match
//! on the ON key excludes both rows from the unmatched arms even when no
//! WHEN predicate succeeds.
use super::{Access, Candidate, ExecContext, ScalarValue};
use crate::rows::BindingId;
use crate::select::{PlanStorage, PlanningMemory};
use crate::{write::{Interval, ModifyTarget}, CompiledWrite, WriteKind};
use catalog::Relation;
use error::Result;
use query::{ColumnRef, Expr, Predicate};
use std::sync::Arc;
use std::time::{Duration, Instant};

type Program = Arc<physical_expr::PhysicalExpr>;

#[derive(Clone, Copy, PartialEq)]
enum Category {
    Matched,
    TargetOnly,
    SourceOnly,
}

pub(in crate::session) struct Side {
    pub table: Relation,
    pub alias: Vec<u8>,
    pub key: usize,
    pub unique: bool,
    pub required: std::collections::BTreeSet<usize>,
    pub projection: Vec<Program>,
    pub filters: Vec<Program>,
    selectivity: f64,
}

fn scannable(r: &Relation) -> bool {
    !r.has_descendants()
        && !r.has_row_security()
        && !r.is_system()
        && r.virtual_columns().is_empty()
        && r.leaves().iter().all(|leaf| leaf.leaf().is_ok())
}

impl Side {
    fn account(&self, storage: &mut PlanStorage<'_>) {
        storage.vector(&self.alias);
        storage.fixed(self.required.len() * size_of::<usize>());
        storage.expressions(&self.projection);
        storage.expressions(&self.filters);
    }

    fn default_rows(&self) -> f64 {
        (10.0
            * super::super::heap_density(&self.table)
            * self.table.leaves().len() as f64
            * self.selectivity)
            .max(1.0)
    }

    fn width(&self) -> usize {
        if self.projection.is_empty() {
            self.table.codec().columns().len()
        } else {
            self.projection.len()
        }
    }
}

mod joined;
mod scalar_cte;
pub(in crate::session) use joined::Joined;

pub(in crate::session) enum SourceInput {
    Scan(Side),
    Query { plan: Arc<Joined>, key: usize },
}

impl SourceInput {
    fn width(&self) -> usize {
        match self {
            Self::Scan(side) => side.width(),
            Self::Query { plan, .. } => plan.fields.len(),
        }
    }
}

/// The binder lays out the two input ranges followed by any scalar probes.
/// Keep them separate until an accepted action actually needs a field.
fn joined_inputs<'a>(
    target: &'a [ScalarValue],
    source: Option<&'a Keyed>,
    source_width: usize,
    probes: &'a [ScalarValue],
) -> impl Fn(physical_expr::InputSlot) -> std::result::Result<column_batch::Vector, physical_expr::Error> + 'a {
    use column_batch::Vector;
    use physical_expr::Error::MissingInput;
    move |slot| {
        if let Some(value) = target.get(slot.0) {
            return Ok(Vector::Constant(value.clone()));
        }
        let index = slot.0 - target.len();
        if index >= source_width {
            return probes.get(index - source_width).cloned().map(Vector::Constant).ok_or(MissingInput);
        }
        match source.map(|input| &input.row) {
            None => Ok(Vector::Constant(ScalarValue::NULL)),
            Some(InputRow::Stored(values)) => values.get(index).cloned().map(Vector::Constant).ok_or(MissingInput),
            Some(InputRow::Position(chunk, position)) => {
                // A validity check only needs the bitmap, even when a wide
                // source field is tested against many target candidates.
                Ok(chunk.columns().get(index).ok_or(MissingInput)?.slice(*position, 1))
            }
        }
    }
}

struct Branch {
    category: Category,
    guards: Vec<Program>,
    fields: Vec<Program>,
    probes: Vec<scalar_cte::Probe>,
    locator: bool,
}

pub(in crate::session::write) struct Arm {
    target: Side,
    source: SourceInput,
    branch: Branch,
}

impl Arm {
    pub(in crate::session::write) fn bind(
        access: &Access<'_>,
        q: &query::Query<'_>,
        target: &CompiledWrite<BindingId>,
        missing_source: bool,
        key_width: usize,
        joined: Option<Arc<Joined>>,
        aliases: &mut std::collections::BTreeMap<usize, usize>,
    ) -> Option<Self> {
        if !target.views.is_empty() {
            return None;
        }
        let ModifyTarget::Table(id) = &target.table else {
            return None;
        };
        let table = access.resolve(id).ok()?;
        Self::from_query(
            access,
            q,
            table,
            matches!(target.kind, WriteKind::Insert),
            missing_source,
            key_width,
            joined,
            aliases,
        )
    }

    fn from_query(
        access: &Access<'_>,
        q: &query::Query<'_>,
        table: Relation,
        insert: bool,
        missing_source: bool,
        key_width: usize,
        joined: Option<Arc<Joined>>,
        aliases: &mut std::collections::BTreeMap<usize, usize>,
    ) -> Option<Self> {
        if (!q.subqueries.is_empty() && joined.is_none())
            || !q.common_tables.is_empty()
            || q.relations.len() != 1 + joined.as_ref().map_or(1, |j| j.count)
            || q.grouping.is_some()
            || q.lock.is_some()
        {
            return None;
        }
        let t = if insert { q.relations.len() - 1 } else { 0 };
        let s = usize::from(!insert);
        if table.oid() != q.relations[t].named_table()?.id || !scannable(&table) {
            return None;
        }
        // Fold a simple, immutable projection and its restrictions into the
        // source scan. Keep DISTINCT, correlated and cardinality-changing
        // subqueries on the general read-plan path.
        let derived = if joined.is_some() {
            None
        } else {
            match &q.relations[s] {
                query::RangeTableEntry::Derived {
                    query,
                    snapshot: None,
                    lateral: false,
                    hybrid_search: false,
                    ..
                } if query.relations.len() == 1
                    && !query.options.distinct
                    && query.lock.is_none()
                    && query.grouping.is_none()
                    && query.having.is_empty()
                    && query.order.is_empty()
                    && query.limit.is_none()
                    && query.set.is_none()
                    && query.subqueries.is_empty()
                    && query.common_tables.is_empty() =>
                {
                    Some(query.as_ref())
                }
                _ => None,
            }
        };
        let source = derived.map_or(&q.relations[s], |sub| &sub.relations[0]);
        let other = if joined.is_some() {
            None
        } else {
            let reference = source.named_table()?;
            if reference.sampling.is_some()
                || reference.snapshot.is_some()
                || reference.partitions.is_some()
            {
                return None;
            }
            let other = access
                .resolver()
                .ok()?
                .stored_relation(reference)
                .ok()?
                .open_for_scan()
                .ok()?;
            if other.is_partitioned() || !scannable(&other) {
                return None;
            }
            Some(other)
        };
        let joins = q.sources.nodes.iter().flat_map(|(_, n)| match n {
            query::Source::Join { conditions, .. } => conditions.as_slice(),
            _ => &[],
        });
        let (left, right, equality) = joins.chain(&q.filter).find_map(|p| {
            let Predicate::Compare {
                left: Expr::Column(ColumnRef::Column(a)),
                right: Expr::Column(ColumnRef::Column(b)),
                operator,
                ..
            } = p
            else {
                return None;
            };
            if optimizer::access::key_comparison(*operator) != Some(query::Comparison::Eq)
                || (a.relation.0 == t) == (b.relation.0 == t)
            {
                return None;
            }
            if a.column_type.sql_type.builtin() != Some(sql_types::Oid::INT4)
                || b.column_type.sql_type.builtin() != Some(sql_types::Oid::INT4)
            {
                return None;
            }
            Some(if a.relation.0 == t {
                (a, b, p)
            } else {
                (b, a, p)
            })
        })?;
        let slot = |r: &Relation, v: &query::Var| {
            let id = v.catalog_id()?.0;
            r.codec().columns().iter().position(|c| c.id == id)
        };
        let mut filters = Vec::new();
        let mut selectivity = 1.0;
        let mut projection = Vec::new();
        let source_slot = |var: &query::Var| {
            if let Some(plan) = &joined {
                plan.slot(var, s)
            } else if let Some(sub) = derived {
                let query::ColumnIdentity::Output(query::OutputOrdinal(i)) = var.identity else {
                    return None;
                };
                (i < sub.projection.len()).then_some(i)
            } else {
                slot(other.as_ref()?, var)
            }
        };
        let source_key = source_slot(right)?;
        if let Some(sub) = derived {
            let other = other.as_ref()?;
            let columns = other
                .codec()
                .columns()
                .iter()
                .map(|c| c.id)
                .collect::<Vec<_>>();
            let program = |expr: &Expr| {
                if !expr.is_immutable()
                    || expr.references_outer()
                    || expr.contains_set_returning_call()
                {
                    return None;
                }
                plan_builder::build_row_expression(expr, &columns).ok()
            };
            for predicate in &sub.filter {
                if let Predicate::Compare { operator, .. } = predicate {
                    use query::Comparison::*;
                    selectivity *= match optimizer::access::key_comparison(*operator) {
                        Some(Lt | Le | Gt | Ge) => 1.0 / 3.0,
                        Some(Eq) => 1.0 / 200.0,
                        _ => 1.0,
                    };
                }
                let expr = Expr::Predicate(Box::new(predicate.clone()));
                // Preserve the candidate planner's eligibility check.
                // EXPLAIN reads the lowered filter, not its original text.
                access.resolver().ok()?.plan_term(None, sub, &expr, false).ok()?;
                filters.push(program(&expr)?);
            }
            for item in &sub.projection {
                projection.push(program(&item.expression)?);
            }
        }
        let scan_key = if let Some(sub) = derived {
            let Expr::Column(ColumnRef::Column(var)) = &sub.projection[source_key].expression
            else {
                return None;
            };
            slot(other.as_ref()?, var)?
        } else {
            source_key
        };
        let width = table.codec().columns().len();
        let source_width = match (&joined, derived) {
            (Some(plan), _) => plan.fields.len(),
            (_, Some(sub)) => sub.projection.len(),
            _ => other.as_ref()?.codec().columns().len(),
        };
        let base = width + source_width;
        let layout = vec![0; base + q.subqueries.len()];
        let mut probes = Vec::new();
        for sub in &q.subqueries {
            let source_slot = joined.as_ref().and_then(|p| p.cte_slot);
            probes.push(scalar_cte::Probe::bind(
                access,
                q,
                sub,
                t,
                &table,
                source_slot,
                aliases,
            )?);
        }
        let mut target_fields = std::collections::BTreeSet::new();
        let mut source_fields = std::collections::BTreeSet::new();
        let mut compile = |mut expr: Expr| {
            if expr.references_outer() {
                return None;
            }
            let mut valid = true;
            expr.substitute_columns(&mut |mut var, level| {
                let pos = if var.relation.0 == t {
                    slot(&table, &var)
                } else {
                    source_slot(&var).map(|i| i + width)
                };
                let Some(pos) = pos.filter(|_| level == 0) else {
                    valid = false;
                    return None;
                };
                if pos < width {
                    target_fields.insert(pos);
                } else if derived.is_none() {
                    source_fields.insert(pos - width);
                }
                var.identity = query::ColumnIdentity::Output(query::OutputOrdinal(pos));
                var.relation = query::RelationIndex(0);
                Some(Expr::Column(ColumnRef::Column(var)))
            });
            if !valid {
                return None;
            }
            if !probes.is_empty() {
                scalar_cte::project(&mut expr, base, probes.len())?;
            }
            if !expr.is_immutable() {
                return None;
            }
            plan_builder::build_row_expression(&expr, &layout).ok()
        };
        let category = if insert {
            Category::SourceOnly
        } else if missing_source {
            Category::TargetOnly
        } else {
            Category::Matched
        };
        let locator = key_width == 1 && crate::rows::heap_locator(&table).is_some();
        if !probes.is_empty()
            && q.filter
                .iter()
                .any(|p| p.any_child(scalar_cte::has_subquery))
        {
            return None;
        }
        let guards = q
            .filter
            .iter()
            // The pair operator already tested this equality. Do not
            // require the key above the join for a redundant guard.
            .filter(|p| {
                !joined.as_ref().is_some_and(|j| j.count == 1) || !std::ptr::eq(*p, equality)
            })
            .map(|p| compile(Expr::Predicate(Box::new(p.clone()))))
            .collect::<Option<_>>()?;
        let fields = q
            .projection
            .iter()
            .skip(usize::from(locator))
            .map(|entry| compile(entry.expression.clone()))
            .collect::<Option<_>>()?;
        Some(Self {
            target: Side {
                required: target_fields,
                unique: false,
                projection: Vec::new(),
                filters: Vec::new(),
                selectivity: 1.0,
                key: slot(&table, left)?,
                alias: q.relations[t].visible_name().to_vec(),
                table,
            },
            source: if let Some(plan) = joined {
                SourceInput::Query {
                    plan,
                    key: source_key,
                }
            } else {
                SourceInput::Scan(Side {
                    required: source_fields,
                    unique: false,
                    filters,
                    selectivity,
                    projection,
                    key: scan_key,
                    alias: source.visible_name().to_vec(),
                    table: other?,
                })
            },
            branch: Branch {
                category,
                guards,
                fields,
                probes,
                locator,
            },
        })
    }
}

/// Indexed in candidate execution order (outer, inner), not SQL order.
#[derive(Default)]
pub(in crate::session) struct JoinTimes {
    pub leaves: [Vec<[Duration; 2]>; 2],
    pub append: [Option<[Duration; 2]>; 2],
    pub projection: [Option<[Duration; 2]>; 2],
    pub build: [Option<Duration>; 2],
    pub join: Option<[Duration; 2]>,
}

#[derive(Default)]
pub(in crate::session) struct JoinStats {
    pub times: Option<Box<JoinTimes>>,
    pub inputs: [Option<(usize, usize)>; 2],
    pub leaves: [Vec<(u64, u64)>; 2],
    pub read: executor::PlanMetrics,
    pub sorted: [usize; 2],
    pub joined: u64,
    pub probes: Vec<Vec<scalar_cte::ProbeStats>>,
    pub inserted: u64,
    pub updated: u64,
    pub deleted: u64,
    pub returned: usize,
}

pub(in crate::session) struct PairJoin {
    pub stats: Option<Box<JoinStats>>,
    pub target: Side,
    pub source: SourceInput,
    pub hash: bool,
    pub source_outer: bool,
    pub preserve_outer: bool,
    pub preserve_inner: bool,
    branches: Vec<Branch>,
    discard: bool,
}

impl PairJoin {
    // Candidate selection owns one input pair shared by all WHEN branches.
    // The write plan accounts for action targets separately. Leave execution
    // statistics and display-only origins out of the retained plan.
    pub(in crate::session) fn planning_memory(&self) -> PlanningMemory {
        let mut storage = PlanStorage::default();
        storage.fixed(size_of_val(self));
        self.target.account(&mut storage);
        match &self.source {
            SourceInput::Scan(side) => side.account(&mut storage),
            SourceInput::Query { plan, .. } => {
                // The read's own charge includes its inline storage in Joined.
                storage.fixed(size_of::<Joined>() - size_of_val(&plan.read));
                storage.totals += plan.read.planning_memory();
                for (_, _, name) in storage.vector(&plan.fields) {
                    storage.totals.used_bytes += name.len();
                    storage.totals.allocated_bytes += name.capacity();
                }
            }
        }
        for branch in storage.vector(&self.branches) {
            storage.expressions(&branch.guards);
            storage.expressions(&branch.fields);
            for probe in storage.vector(&branch.probes) {
                probe.account(&mut storage);
            }
        }
        storage.totals
    }

    pub(in crate::session::write) fn observe(&mut self, timing: bool) {
        self.stats = Some(Box::new(JoinStats {
            times: timing.then(Default::default),
            read: executor::PlanMetrics::with_timing(timing),
            ..Default::default()
        }));
    }

    pub(in crate::session) fn probes(&self) -> impl Iterator<Item = &scalar_cte::Probe> {
        self.branches.iter().flat_map(|branch| &branch.probes)
    }

    // The read binder already authorized both relations. Only single-input,
    // immutable ON terms can move below this inner join.
    pub(in crate::session) fn read_only(
        access: &Access<'_>,
        q: &query::Query<'_>,
    ) -> Option<Self> {
        if q.projection.len() != 2 || q.relations.len() != 2 {
            return None;
        }
        let resolver = access.resolver().ok()?;
        let target = q.relations[0].named_table()?;
        if target.sampling.is_some() || target.snapshot.is_some() || target.partitions.is_some() {
            return None;
        }
        let table = resolver
            .stored_relation(target)
            .ok()?
            .open_for_scan()
            .ok()?;
        let mut arm = Arm::from_query(
            access,
            q,
            table,
            false,
            false,
            0,
            None,
            &mut Default::default(),
        )?;
        let mut found_key = false;
        for predicate in &q.filter {
            if let Predicate::Compare {
                left: Expr::Column(ColumnRef::Column(a)),
                right: Expr::Column(ColumnRef::Column(b)),
                operator,
                ..
            } = predicate
            {
                if !found_key
                    && a.relation != b.relation
                    && optimizer::access::key_comparison(*operator) == Some(query::Comparison::Eq)
                {
                    found_key = true;
                    continue;
                }
            }
            let mut expr = Expr::Predicate(Box::new(predicate.clone()));
            resolver.plan_term(None, q, &expr, false).ok()?;
            let mut relation = None;
            let mut valid = true;
            expr.substitute_columns(&mut |mut var, level| {
                if level != 0
                    || relation
                        .replace(var.relation.0)
                        .is_some_and(|i| i != var.relation.0)
                {
                    valid = false;
                }
                var.relation = query::RelationIndex(0);
                Some(Expr::Column(ColumnRef::Column(var)))
            });
            if !valid {
                return None;
            }
            let side = match relation? {
                0 => &mut arm.target,
                1 => match &mut arm.source {
                    SourceInput::Scan(side) => side,
                    _ => return None,
                },
                _ => return None,
            };
            let columns: Vec<_> = side.table.codec().columns().iter().map(|c| c.id).collect();
            side.filters
                .push(plan_builder::build_row_expression(&expr, &columns).ok()?);
        }
        if !found_key {
            return None;
        }
        arm.branch.guards.clear();
        let mut pair = Self::plan(access, vec![arm]).ok()??;
        if !pair.hash
            && matches!(&pair.source, SourceInput::Scan(side) if side.filters.len() > pair.target.filters.len())
        {
            pair.source_outer = true;
        }
        pair.discard = true;
        Some(pair)
    }

    pub(super) fn plan(access: &Access<'_>, arms: Vec<Arm>) -> Result<Option<Self>> {
        let resolver = access.resolver()?;
        let mut arms = arms.into_iter();
        let Some(Arm {
            mut target,
            mut source,
            branch,
        }) = arms.next()
        else {
            return Ok(None);
        };
        let mut branches = vec![branch];
        for arm in arms {
            if target.table.oid() != arm.target.table.oid() || target.key != arm.target.key {
                return Ok(None);
            }
            target.required.extend(arm.target.required);
            match (&mut source, arm.source) {
                (SourceInput::Scan(a), SourceInput::Scan(b))
                    if a.table.oid() == b.table.oid() && a.key == b.key =>
                {
                    a.required.extend(b.required)
                }
                (
                    SourceInput::Query { plan: a, key: k },
                    SourceInput::Query { plan: b, key: l },
                ) if Arc::ptr_eq(a, &b) && *k == l => (),
                _ => return Ok(None),
            }
            branches.push(arm.branch);
        }
        let keep_target = branches.iter().any(|a| a.category == Category::TargetOnly);
        let keep_source = branches.iter().any(|a| a.category == Category::SourceOnly);
        let enabled = |key| {
            access
                .settings
                .is_none_or(|(_, settings)| settings.boolean(key))
        };
        let merge = enabled(variables::Key::EnableMergejoin);
        let hash = enabled(variables::Key::EnableHashjoin);
        if !merge && !hash {
            return Ok(None);
        }
        let col = &target.table.codec().columns()[target.key];
        target.unique = resolver.unique_attribute(target.table.oid(), &col.name)?;
        let (hash, source_outer) = match &mut source {
            SourceInput::Query { plan, .. } => {
                // A selective source join probes a hash of matching target
                // rows. Otherwise order both streams by the MERGE key.
                let hash = hash && (!merge || plan.selective || target.unique);
                if plan.count == 1 {
                    (hash, false)
                } else {
                    (hash, hash || (keep_source && !keep_target))
                }
            }
            SourceInput::Scan(source) => {
                let target_rows = resolver.estimated_rows(target.table.oid())?;
                let source_rows = resolver.estimated_rows(source.table.oid())?;
                {
                    let side = &mut *source;
                    let column = &side.table.codec().columns()[side.key];
                    side.unique = resolver.unique_attribute(side.table.oid(), &column.name)?;
                }
                let unique_target = target.unique;
                // A selective derived input can make building a hash table cheaper
                // even without statistics. Compare CPU work in operator cost units.
                let filtered_build = if source.selectivity < 1.0
                    && target_rows.is_none()
                    && source_rows.is_none()
                    && !unique_target
                {
                    let t = target.default_rows();
                    let s = source.default_rows();
                    let sort_cost = |n: f64| 2.0 * n * (n.log2() + 1.0);
                    // Probe half a bucket on average, with unknown bucket fraction 0.1.
                    let hash_cost = 5.0 * t.min(s) + t.max(s) + t * s * 0.05;
                    (hash_cost < sort_cost(t) + sort_cost(s)).then_some(t < s)
                } else {
                    None
                };
                let hash = hash
                    && (!merge
                        || target_rows.is_some()
                        || source_rows.is_some()
                        || unique_target
                        || filtered_build.is_some());
                let source_outer = if hash && unique_target && keep_source && !keep_target {
                    true
                } else if hash {
                    filtered_build.unwrap_or(
                        target_rows.unwrap_or(f32::MAX) < source_rows.unwrap_or(f32::MAX),
                    )
                } else {
                    keep_source && !keep_target
                };

                (hash, source_outer)
            }
        };
        let (preserve_outer, preserve_inner) = if source_outer {
            (keep_source, keep_target)
        } else {
            (keep_target, keep_source)
        };
        Ok(Some(Self {
            stats: None,
            target,
            source,
            hash,
            source_outer,
            preserve_outer,
            preserve_inner,
            branches,
            discard: false,
        }))
    }

    pub(in crate::session::write) fn candidates(
        &mut self,
        access: &Access<'_>,
        control: ExecContext<'_>,
        params: &[ScalarValue],
        eval: physical_expr::EvalContext<'_>,
    ) -> Result<(Vec<Candidate>, executor::Reservation)> {
        // The read plan charges shared Arrow owners directly. Reserve
        // directories and owned fields against the same execution budget.
        let budget = access.memory.for_execution(control);
        let mut retained = budget.reserve();
        let mut output = budget.reserve();
        let mut times = self.stats.as_mut().and_then(|s| s.times.take());
        let mut join = times.as_ref().map(|_| Interval::start());
        let mut scan = |index: usize| -> Result<Vec<Keyed>> {
            let side = if (index == 0) == self.source_outer {
                match &self.source {
                    SourceInput::Scan(side) => side,
                    SourceInput::Query { plan, key } => {
                        let start = retained.remaining_bytes();
                        let context = self.stats.as_ref().map_or(control, |s| control.with_metrics(&s.read));
                        let rows = plan.scan(*key, access, context, params, eval, &mut retained)?;
                        if let Some(stats) = &mut self.stats {
                            stats.inputs[index] = Some((rows.len(), start.saturating_sub(retained.remaining_bytes())));
                        }
                        return Ok(rows);
                    }
                }
            } else {
                &self.target
            };
            let start = retained.remaining_bytes();
            let mut input = Vec::new();
            let leaves = side.table.leaves();
            let mut projection = times.as_ref().filter(|_| !side.projection.is_empty()).map(|_| Interval::start());
            let mut append = times.as_ref().filter(|_| leaves.len() > 1).map(|_| Interval::start());
            for leaf in leaves {
                let mut clock = times.as_ref().map(|_| Interval::start());
                let start_rows = input.len();
                let mut removed = self.stats.as_ref().map(|_| 0u64);
                let read = access.instance.engine().read(
                    leaf.leaf()?.base.tablet,
                    &access.snapshot,
                    None,
                )?;
                let mut rows = row_store::scan(leaf.codec(), &read, None, None)?;
                let mut next = || -> Result<Option<values::Row>> {
                    while let Some(row) = rows.advance()? {
                        control.check()?;
                        let row = if leaf.converts_partition_row() {
                            values::Row::from_values(
                                leaf.parent_values(&row.into_values())?.into_owned(),
                            )
                        } else {
                            row
                        };
                        if !physical_expr::matches_filter(&side.filters, &row, params, eval)? {
                            if let Some(n) = &mut removed {
                                *n += 1;
                            }
                            continue;
                        }
                        return Ok(Some(row));
                    }
                    Ok(None)
                };
                let mut collect = |row: values::Row| -> Result<()> {
                    let row = row.into_values();
                    let key = row
                        .get(side.key)
                        .ok_or_else(sql_error::invalid_row)?
                        .as_i64()
                        .map_err(physical_expr::Error::from)?
                        .map(|n| n as i32);
                    let row = if side.projection.is_empty() {
                        row
                    } else {
                        let evaluation = physical_expr::ColumnEvaluation::values(&row, params, eval);
                        side.projection
                            .iter()
                            .map(|expr| evaluation.value(expr))
                            .collect::<std::result::Result<Vec<_>, _>>()?
                    };
                    retained.retain_row(&row)?;
                    retained.reserve_slot(&mut input)?;
                    input.push(Keyed {
                        key,
                        row: InputRow::Stored(row),
                        leaf: leaf.oid(),
                    });
                    Ok(())
                };
                // Observe the first filtered row before projection, and the
                // first projected tuple after it. The rest need no clock check.
                if let Some(first) = next()? {
                    if let Some(clock) = &mut clock {
                        clock.delivered();
                    }
                    if let Some(append) = &mut append {
                        append.delivered();
                    }
                    collect(first)?;
                    if let Some(projection) = &mut projection {
                        projection.delivered();
                    }
                    while let Some(row) = next()? {
                        collect(row)?;
                    }
                }
                if let (Some(times), Some(clock)) = (&mut times, clock) {
                    times.leaves[index].push(clock.finish());
                }
                if let (Some(stats), Some(rejected)) = (&mut self.stats, removed) {
                    stats.leaves[index].push(((input.len() - start_rows) as u64, rejected));
                }
            }
            if let Some(times) = &mut times {
                times.append[index] = append.map(Interval::finish);
                times.projection[index] = projection.map(Interval::finish);
            }
            if let Some(stats) = &mut self.stats {
                stats.inputs[index] = Some((input.len(), start.saturating_sub(retained.remaining_bytes())));
            }
            Ok(input)
        };
        let mut left = scan(0)?;
        let mut right = if left.is_empty() && !self.preserve_inner {
            Vec::new()
        } else {
            scan(1)?
        };
        let mut out = Vec::new();
        let null_target = vec![ScalarValue::NULL; self.target.table.codec().columns().len()];
        let source_width = self.source.width();
        if self.hash {
            retained.grow(executor::IntChains::bytes(right.len()) + right.len() * size_of::<bool>())?;
        }
        let mut joined = self.stats.as_ref().map(|_| 0);
        let mut observations = self.stats.as_ref().map(|_| {
            self.branches.iter().map(|branch| {
                branch.probes.iter().map(|_| scalar_cte::ProbeStats::default()).collect::<Vec<_>>()
            }).collect::<Vec<_>>()
        });
        let mut cached = self
            .branches
            .iter()
            .map(|b| vec![None; b.probes.len()])
            .collect::<Vec<_>>();
        let mut emit = |outer: Option<&Keyed>, inner: Option<&Keyed>| -> Result<()> {
            control.check()?;
            if let Some(n) = &mut joined {
                if *n == 0 {
                    if let Some(clock) = &mut join {
                        clock.delivered();
                    }
                }
                *n += 1;
            }
            let (target, source) = if self.source_outer {
                (inner, outer)
            } else {
                (outer, inner)
            };
            let category = match (target, source) {
                (None, _) => Category::SourceOnly,
                (_, None) => Category::TargetOnly,
                _ => Category::Matched,
            };
            let t = match target.map(|item| &item.row) {
                Some(InputRow::Stored(values)) => values,
                Some(InputRow::Position(..)) => return Err(sql_error::invalid_row()),
                None => &null_target,
            };
            let pair = joined_inputs(t, source, source_width, &[]);
            let guard = physical_expr::ColumnEvaluation::borrowed_columns(&pair, params, eval);
            for (action, branch) in self.branches.iter().enumerate() {
                if branch.category != category
                    || !guard.matches(&branch.guards, |_| {})?
                {
                    continue;
                }
                let mut probes = Vec::with_capacity(branch.probes.len());
                for (index, (probe, cache)) in branch.probes.iter().zip(&mut cached[action]).enumerate() {
                    let stats = observations.as_mut().map(|counts| &mut counts[action][index]);
                    probes.push(probe.evaluate(access, t, params, eval, control, cache, stats)?);
                }
                let input = joined_inputs(t, source, source_width, &probes);
                let evaluation = physical_expr::ColumnEvaluation::borrowed_columns(&input, params, eval);
                let mut fields = Vec::new();
                if branch.locator && !self.discard {
                    fields.push(t[0].clone());
                }
                for expr in &branch.fields {
                    let value = evaluation.value(expr)?;
                    if !self.discard {
                        fields.push(value);
                    }
                }
                if self.discard {
                    break;
                }
                if self.target.table.is_partitioned() && branch.category != Category::SourceOnly {
                    let oid = target.ok_or_else(sql_error::invalid_row)?.leaf;
                    fields.push(ScalarValue::bigint(oid.0.into()));
                }
                output.retain_row(&fields)?;
                output.reserve_slot(&mut out)?;
                out.push(Candidate { action, fields });
                break;
            }
            Ok(())
        };
        if self.hash {
            self.hash_join(&left, &right, &mut emit, times.as_deref_mut())?;
        } else {
            let sorted = self.merge_join(&mut left, &mut right, &mut emit, times.as_deref_mut())?;
            if let Some(stats) = &mut self.stats { stats.sorted = sorted; }
        }
        if let (Some(stats), Some(n), Some(probes)) = (&mut self.stats, joined, observations) {
            if let Some(times) = &mut times {
                times.join = join.map(Interval::finish);
            }
            stats.times = times;
            stats.joined = n;
            stats.probes = probes;
        }
        Ok((out, output))
    }

    fn hash_join(
        &self, left: &[Keyed], right: &[Keyed], emit: &mut Emit<'_>, times: Option<&mut JoinTimes>,
    ) -> Result<()> {
        let start = times.as_ref().map(|_| Instant::now());
        let chains = executor::IntChains::build(right.iter().map(|row| row.key));
        let mut used = vec![false; right.len()];
        if let (Some(times), Some(start)) = (times, start) {
            times.build[1] = Some(start.elapsed());
        }
        for item in left {
            let mut found = false;
            if let Some(key) = item.key {
                let mut link = chains.first(key);
                while let Some(i) = link {
                    link = chains.next(i);
                    if right[i].key != Some(key) {
                        continue;
                    }
                    found = true;
                    used[i] = true;
                    emit(Some(item), Some(&right[i]))?;
                }
            }
            if !found && self.preserve_outer {
                emit(Some(item), None)?;
            }
        }
        if self.preserve_inner {
            for i in chains.order() {
                if !used[i] {
                    emit(None, Some(&right[i]))?;
                }
            }
        }
        Ok(())
    }

    fn merge_join(
        &self,
        left: &mut [Keyed],
        right: &mut [Keyed],
        emit: &mut Emit<'_>,
        mut times: Option<&mut JoinTimes>,
    ) -> Result<[usize; 2]> {
        let key = |row: &Keyed| (row.key.is_none(), row.key);
        for (index, input) in [&mut *left, &mut *right].into_iter().enumerate() {
            let start = times.as_ref().map(|_| Instant::now());
            input.sort_unstable_by_key(key);
            if let (Some(times), Some(start)) = (&mut times, start) {
                times.build[index] = Some(start.elapsed());
            }
        }
        let mut j = 0;
        let mut matched_end = 0;
        let mut consumed = [0; 2];
        for l in left.iter() {
            consumed[0] += 1;
            while j < right.len() && key(&right[j]) < key(l) {
                if self.preserve_inner && j >= matched_end {
                    emit(None, Some(&right[j]))?;
                }
                j += 1;
            }
            if j == right.len() && !self.preserve_outer {
                consumed[1] = right.len();
                matched_end = j;
                break;
            }
            let mut k = j;
            while l.key.is_some() && k < right.len() && l.key == right[k].key {
                emit(Some(l), Some(&right[k]))?;
                k += 1;
            }
            if k == j && self.preserve_outer {
                emit(Some(l), None)?;
            }
            // The first unequal key is the lookahead for the next group.
            consumed[1] = right.len().min(k + 1);
            matched_end = k;
        }
        if self.preserve_inner {
            consumed[1] = right.len();
            for r in &right[matched_end..] {
                emit(None, Some(r))?;
            }
        }
        Ok(consumed)
    }
}

enum InputRow {
    Stored(Vec<ScalarValue>),
    Position(Arc<column_batch::DataChunk>, usize),
}

struct Keyed {
    leaf: catalog::Oid,
    key: Option<i32>,
    row: InputRow,
}
type Emit<'a> = dyn FnMut(Option<&Keyed>, Option<&Keyed>) -> Result<()> + 'a;
