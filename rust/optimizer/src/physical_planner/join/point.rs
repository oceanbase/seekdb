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

//! Derive point-lookup requirements from the output and filter of a join.
use super::super::scan::choose::Demand;
use crate::{LogicalOperator, access, logical_plan::logical_scan};
use query::{
    ColumnIdentity, ColumnRef, Comparison, Expr, JoinKind, LogicalOperator as Op, Predicate,
    RelationIndex,
};
use sql_types::Oid;
pub(super) mod product;
pub use product::Product;
mod dimensions;
mod indexed;
pub use indexed::Lookup as DimensionLookup;
mod projected;
mod propagate;
pub use dimensions::{Dimensions, Fixed, LoopQuals, join_key};
pub use projected::Pulled;
pub use propagate::Propagated;
mod foreign;
mod lookup;
pub use foreign::ForeignJoin;
pub use lookup::LookupOrder;

/// Decisions that depend on the consumer of the complete join, rather
/// than a single binary join in the left-deep input.
#[derive(Clone)]
pub struct Projected {
    pub point: Option<Access>,
    pub reorder: Option<Reorder>,
}
#[derive(Clone)]
pub enum Reorder {
    Product(Product),
    SmallLoops(LoopQuals),
    Pulled(Box<Pulled>),
    Propagated(Propagated),
    Dimensions(Box<Dimensions>),
    Optional,
    Fixed(Fixed),
    Lookup(Box<LookupOrder>),
    Foreign(ForeignJoin),
}
mod chain;
pub use chain::Chain;

struct Requirements<'a> {
    projection: &'a [query::TargetEntry<'a>],
    filter: &'a [Predicate],
    group_keys: &'a [query::SortKey],
    group_sets: &'a [Vec<usize>],
    having: &'a [Predicate],
    order: &'a [query::SortKey],
    distinct: bool,
    fixed_distinct: bool,
    nested_key: Option<(u64, i64)>,
}

pub(in crate::physical_planner) fn select<C: crate::Statistics>(
    catalog: &mut C,
    node: &LogicalOperator<'_>,
    demand: Demand<'_>,
    nested_key: Option<(u64, i64)>,
) -> Result<Option<Projected>, C::Error> {
    use LogicalOperator::*;
    let (input, columns) = match node {
        Project { input, columns, .. }
        | Window { input, columns, .. }
        | Aggregate { input, columns, .. } => (input, columns),
        _ => return Ok(None),
    };
    let (join, filter) = match input.as_ref() {
        Filter { input, predicates } => (input.as_ref(), predicates.as_slice()),
        input => (input, &[][..]),
    };
    let Join { lock: None, .. } = join else {
        return Ok(None);
    };
    let mut spec = Requirements {
        projection: columns,
        filter,
        group_keys: &[],
        group_sets: &[],
        having: &[],
        order: demand.order,
        distinct: demand.distinct.is_some(),
        fixed_distinct: demand.fixed_distinct,
        nested_key,
    };
    if let Aggregate {
        keys, sets, having, ..
    } = node
    {
        spec.group_keys = keys;
        spec.group_sets = sets;
        spec.having = having;
    }
    let point = if let Some(path) = Chain::choose(catalog, join, &spec)? {
        Some(Access::Chain(path))
    } else {
        access_path(&spec, join)
    };
    let startup = (demand.startup || demand.limit.count == Some(1) && demand.limit.offset == 0)
        && spec.order.is_empty()
        && !spec.distinct
        && spec.group_keys.is_empty()
        && filter.is_empty();
    let methods = catalog.join_methods();
    let independent = !demand.correlated;
    let loops = if independent && !demand.startup {
        dimensions::small_loops(join, &spec, catalog)?
    } else {
        None
    };
    let reorder = if let Some(plan) = loops {
        Some(Reorder::SmallLoops(plan))
    } else if let Some(path) =
        (independent && methods.hash && methods.nested_loop && !demand.startup)
            .then(|| Pulled::choose(join, spec.filter))
            .flatten()
    {
        Some(Reorder::Pulled(Box::new(path)))
    } else if matches!(point, Some(Access::Chain(_))) {
        None
    } else if let Some(path) =
        if independent && methods.hash && methods.nested_loop && catalog.index_scans_enabled() {
            Propagated::choose(join, &spec, catalog)?
        } else {
            None
        }
    {
        Some(Reorder::Propagated(path))
    } else if let Some(path) = Dimensions::choose(catalog, join, &spec)? {
        Some(Reorder::Dimensions(Box::new(path)))
    } else if independent
        && spec.filter.is_empty()
        && methods.nested_loop
        && dimensions::optional(join)
    {
        Some(Reorder::Optional)
    } else if methods.nested_loop && dimensions::fixed(join, spec.filter) {
        Some(Reorder::Fixed(dimensions::fixed_access(
            join,
            spec.filter,
            catalog,
        )?))
    } else if startup {
        None
    } else if let Some(path) = (demand.distinct == Some(0))
        .then(|| product::select(join, &spec, catalog))
        .flatten()
    {
        Some(Reorder::Product(path))
    } else if let Some(path) = lookup::request(catalog, join, &spec)? {
        Some(Reorder::Lookup(Box::new(path)))
    } else if !demand.correlated && catalog.join_methods().hash {
        foreign::estimate(catalog, join, &spec)?.map(Reorder::Foreign)
    } else {
        None
    };
    Ok((point.is_some() || reorder.is_some()).then_some(Projected { point, reorder }))
}

fn key(expr: &Expr) -> Option<(usize, u64)> {
    let Expr::Column(ColumnRef::Column(v)) = expr else {
        return None;
    };
    if v.column_type.sql_type.builtin() != Some(Oid::INT4) {
        return None;
    }
    Some((v.relation.0, v.catalog_id()?.0))
}

/// Point access chosen for this query block.
#[derive(Clone)]
pub enum Access {
    Chain(Chain),
    Record(Record),
    Single(Single),
    Derived(Derived),
    Reverse(Reverse),
    Lookup,
    KeyProduct,
    KeyAlternatives,
    Frequency,
    Composite(u64),
    FixedGroup,
    ProjectedKey,
    Driver(u64),
    Cover(Oid),
    NestedKey { column: u64, value: i64 },
}

fn access_path(spec: &Requirements<'_>, node: &LogicalOperator<'_>) -> Option<Access> {
    if let Some(key) = composite_driver(spec, node) {
        return Some(Access::Composite(key));
    }
    if filtered_count(spec, node) {
        return Some(Access::Frequency);
    }
    if count_alternatives(spec, node) {
        return Some(Access::KeyAlternatives);
    }
    if projected_key(spec, node).is_some() {
        return Some(Access::ProjectedKey);
    }
    if spec.fixed_distinct {
        return Some(Access::FixedGroup);
    }
    if key_product(spec, node).is_some() {
        return Some(Access::KeyProduct);
    }
    if let Some((column, value)) = spec.nested_key {
        return Some(Access::NestedKey { column, value });
    }
    if filtered_key(spec, node) {
        return Some(Access::Lookup);
    }
    if let Some(key) = driver_key(spec, node) {
        return Some(Access::Driver(key));
    }
    if let Some(path) = Reverse::request(spec, node) {
        return Some(Access::Reverse(path));
    }
    if let Some(path) = derived(spec, node) {
        return Some(Access::Derived(path));
    }
    if let Some(single) = single(spec, node) {
        return Some(Access::Single(single));
    }
    if let Some(record) = record(spec) {
        return Some(Access::Record(record));
    }
    if !spec.order.is_empty()
        || !spec.having.is_empty()
        || !spec.group_keys.is_empty()
        || !spec.group_sets.is_empty()
        || spec.distinct
        || spec.filter.len() != 1
        || !spec
            .projection
            .iter()
            .all(|p| matches!(&p.expression,Expr::Column(ColumnRef::Column(v)) if v.relation.0==0))
    {
        return None;
    }
    let Predicate::Compare {
        left: Expr::Column(ColumnRef::Column(v)),
        operator,
        right: Expr::SignedInteger { .. },
        ..
    } = &spec.filter[0]
    else {
        return None;
    };
    if v.relation.0 != 0
        || !v.column_type.sql_type.is_signed_integer()
        || access::key_comparison(*operator) != Some(Comparison::Eq)
    {
        return None;
    }
    let mut n = node;
    while let LogicalOperator::Join {
        left,
        right,
        kind: JoinKind::Inner,
        conditions,
        on_probes,
        lock: None,
        ..
    } = n
    {
        let LogicalOperator::Scan {
            relation,
            table,
            lock: None,
            ..
        } = right.as_ref()
        else {
            return None;
        };
        if table.index_hints.is_some() || !on_probes.is_empty() {
            return None;
        }
        let (eq, rest) = conditions.split_first()?;
        let (from, _) = access::join_equality(eq, *relation)?;
        if !from.column_type.sql_type.is_signed_integer() {
            return None;
        }
        for p in rest {
            let Predicate::Logical {
                operator: query::LogicalOperator::And,
                operands,
            } = p
            else {
                return None;
            };
            if !operands.iter().all(|e| {
                matches!(e, Expr::Boolean(_))
                    || matches!(e,Expr::Column(ColumnRef::Column(v)) if v.relation.0<relation.0)
            }) {
                return None;
            }
        }
        n = left;
    }
    matches!(n,LogicalOperator::Scan{table,lock:None,..} if table.index_hints.is_none())
        .then_some(Access::Lookup)
}

fn driver_key(spec: &Requirements<'_>, mut node: &LogicalOperator<'_>) -> Option<u64> {
    if !spec.filter.is_empty()
        || !spec.order.is_empty()
        || !spec.group_keys.is_empty()
        || !spec.having.is_empty()
        || !spec.group_sets.is_empty()
        || spec.distinct
        || !spec
            .projection
            .iter()
            .all(|p| matches!(&p.expression,Expr::Column(ColumnRef::Column(v)) if v.relation.0>0))
    {
        return None;
    }
    let mut trailing = false;
    while let LogicalOperator::Join {
        left,
        right,
        kind: JoinKind::Left,
        conditions,
        on_probes,
        lock: None,
        ..
    } = node
    {
        if !on_probes.is_empty() || !matches!(**right, LogicalOperator::Scan { lock: None, .. }) {
            return None;
        }
        if let LogicalOperator::Scan {
            table, lock: None, ..
        } = &**left
        {
            if !trailing || table.sampling.is_some() || table.index_hints.is_some() {
                return None;
            }
            let [eq] = conditions.as_slice() else {
                return None;
            };
            let (v, _) = access::join_equality(eq, query::RelationIndex(1))?;
            if v.relation.0 != 0 || !v.column_type.sql_type.is_signed_integer() {
                return None;
            }
            return Some(v.catalog_id()?.0);
        }
        if !matches!(
            conditions.as_slice(),
            [] | [Predicate::Truth(Expr::Boolean(true))]
        ) {
            return None;
        }
        trailing = true;
        node = left;
    }
    None
}

fn filtered_key(spec: &Requirements<'_>, node: &LogicalOperator<'_>) -> bool {
    let LogicalOperator::Join {
        left,
        right,
        kind: JoinKind::Left,
        conditions,
        on_probes,
        lock: None,
        ..
    } = node
    else {
        return false;
    };
    let [eq] = conditions.as_slice() else {
        return false;
    };
    if spec.filter.is_empty()
        || !on_probes.is_empty()
        || !spec.having.is_empty()
        || !spec.group_keys.is_empty()
        || !spec.group_sets.is_empty()
        || ![left, right].into_iter().all(|n| logical_scan(n).is_some())
    {
        return false;
    }
    let Some((a, key)) = access::join_equality(eq, query::RelationIndex(1)) else {
        return false;
    };
    fn safe(e: &Expr, key: u64) -> bool {
        match e {
            Expr::Column(ColumnRef::Column(v)) => {
                v.relation.0 == 0 || v.catalog_id().is_some_and(|id| id.0 == key)
            }
            Expr::Column(_) | Expr::Subquery { .. } | Expr::Window(_) | Expr::Aggregate(_) => false,
            _ => !e.any_child(|c| !safe(c, key)),
        }
    }
    a.column_type.sql_type.is_signed_integer()
        && spec
            .filter
            .iter()
            .any(|p| p.any_child(|e| matches!(e, Expr::Case(_) | Expr::Coalesce { .. })))
        && spec.filter.iter().all(|p| !p.any_child(|e| !safe(e, key)))
        && spec.projection.iter().all(|p| safe(&p.expression, key))
}

fn key_product(spec: &Requirements<'_>, node: &LogicalOperator<'_>) -> Option<()> {
    let LogicalOperator::Join {
        left,
        right,
        conditions,
        kind: JoinKind::Inner,
        lock: None,
        on_probes,
        ..
    } = node
    else {
        return None;
    };
    let LogicalOperator::Join {
        left: first,
        right: middle,
        conditions: cross,
        kind: JoinKind::Inner,
        lock: None,
        on_probes: extra,
        ..
    } = &**left
    else {
        return None;
    };
    let [condition] = conditions.as_slice() else {
        return None;
    };
    let (key, _) = access::join_equality(condition, query::RelationIndex(2))?;
    let [
        Predicate::Compare {
            left: field,
            operator,
            right: Expr::SignedInteger { .. },
            ..
        },
    ] = spec.filter
    else {
        return None;
    };
    if key.relation.0 != 1
        || !cross.is_empty()
        || !extra.is_empty()
        || !on_probes.is_empty()
        || !matches!(**first, LogicalOperator::Scan { lock: None, .. })
        || !matches!(**middle, LogicalOperator::Inline { lateral: false, .. })
        || !matches!(**right, LogicalOperator::Scan { lock: None, .. })
        || !matches!(field,Expr::Column(ColumnRef::Column(v)) if v.relation.0==0 && v.column_type.sql_type.is_signed_integer())
        || access::key_comparison(*operator) != Some(Comparison::Eq)
        || !spec.order.is_empty()
        || !spec.having.is_empty()
        || !spec.group_keys.is_empty()
        || !spec.group_sets.is_empty()
        || spec.distinct
        || !spec.projection.iter().all(|t| matches!((&t.expression,field),
            (Expr::Column(ColumnRef::Column(a)),Expr::Column(ColumnRef::Column(b))) if a.identity==b.identity && a.relation==b.relation))
    {
        return None;
    }
    Some(())
}

fn projected_key(spec: &Requirements<'_>, node: &LogicalOperator<'_>) -> Option<()> {
    let LogicalOperator::Join {
        left,
        right,
        conditions,
        kind: JoinKind::Left,
        lock: None,
        on_probes,
        ..
    } = node
    else {
        return None;
    };
    let LogicalOperator::Scan {
        relation,
        lock: None,
        ..
    } = &**right
    else {
        return None;
    };
    let [condition] = conditions.as_slice() else {
        return None;
    };
    let (v, key) = access::join_equality(condition, *relation)?;
    let LogicalOperator::Join {
        right: computed,
        kind: JoinKind::Left,
        conditions: join,
        lock: None,
        on_probes: extra,
        ..
    } = &**left
    else {
        return None;
    };
    let LogicalOperator::Inline {
        input,
        lateral: true,
        ..
    } = &**computed
    else {
        return None;
    };
    let LogicalOperator::Project { input, columns, .. } = &**input else {
        return None;
    };
    if !matches!(**input, LogicalOperator::OneRow)
        || !columns
            .iter()
            .all(|t| t.expression.is_immutable() && !t.expression.contains_set_returning_call())
        || !matches!(join.as_slice(), [Predicate::Truth(Expr::Boolean(true))])
        || !matches!(v.identity, query::ColumnIdentity::Output(_))
        || v.relation.0 + 1 != relation.0
        || !v.column_type.sql_type.is_signed_integer()
        || !on_probes.is_empty()
        || !extra.is_empty()
        || !spec.group_keys.is_empty()
        || !spec.having.is_empty()
        || !spec.order.is_empty()
        || spec.distinct
        || !spec
            .filter
            .iter()
            .all(|p| super::placement::prefix_filter(p, relation.0))
        || !spec.projection.iter().all(|t| {
            matches!(&t.expression,Expr::Column(ColumnRef::Column(c))
            if c.relation!=*relation || c.catalog_id().is_some_and(|id|id.0==key))
        })
    {
        return None;
    }
    Some(())
}

/// Prove that every optional relation is used only for the attributes
/// in its equality key. All probes read the same preserved input.
fn composite_driver(spec: &Requirements<'_>, mut node: &LogicalOperator<'_>) -> Option<u64> {
    if !spec.group_keys.is_empty()
        || !spec.group_sets.is_empty()
        || !spec.having.is_empty()
        || !spec.order.is_empty()
        || spec.distinct
    {
        return None;
    }
    let [
        Predicate::Compare {
            left,
            right: Expr::SignedInteger { .. },
            operator,
            ..
        },
    ] = spec.filter
    else {
        return None;
    };
    let (0, driver) = key(left)? else { return None };
    if access::key_comparison(*operator) != Some(Comparison::Eq) {
        return None;
    }
    let mut outputs = spec
        .projection
        .iter()
        .map(|p| key(&p.expression))
        .collect::<Option<Vec<_>>>()?;
    outputs.retain(|(side, _)| *side != 0);
    let mut joined = false;
    while let LogicalOperator::Join {
        left,
        right,
        kind: JoinKind::Left,
        conditions,
        on_probes,
        lock: None,
        ..
    } = node
    {
        let (relation, _) = logical_scan(right)?;
        if !on_probes.is_empty() || conditions.len() < 2 {
            return None;
        }
        for p in conditions {
            let (var, id) = access::join_equality(p, relation)?;
            if var.relation.0 != 0 || !var.column_type.sql_type.is_signed_integer() {
                return None;
            }
            outputs.retain(|item| *item != (relation.0, id));
        }
        joined = true;
        node = left;
    }
    (joined && outputs.is_empty() && logical_scan(node).is_some()).then_some(driver)
}

#[derive(Clone, Copy)]
pub struct Single {
    pub index: Option<Oid>,
    pub key: u64,
    pub field: usize,
    pub kind: JoinKind,
}

fn single(spec: &Requirements<'_>, node: &LogicalOperator<'_>) -> Option<Single> {
    let LogicalOperator::Join {
        kind,
        left,
        right,
        conditions,
        on_probes,
        lock: None,
        ..
    } = node
    else {
        return None;
    };
    logical_scan(left)?;
    let LogicalOperator::Inline {
        input,
        lateral: false,
        row_presence: false,
        ..
    } = &**right
    else {
        return None;
    };
    if !matches!(input.as_ref(),LogicalOperator::Project {input,..} if matches!(**input, LogicalOperator::OneRow))
        || !on_probes.is_empty()
        || !spec.order.is_empty()
        || !spec.group_keys.is_empty()
        || !spec.group_sets.is_empty()
        || !spec.having.is_empty()
        || spec.distinct
    {
        return None;
    }
    let predicate = match (kind, conditions.as_slice(), spec.filter) {
        (JoinKind::Inner, [], [p]) => p,
        (JoinKind::Left | JoinKind::Right | JoinKind::Full | JoinKind::Inner, [p], []) => p,
        _ => return None,
    };
    let Predicate::Compare {
        left: Expr::Column(ColumnRef::Column(a)),
        right: Expr::Column(ColumnRef::Column(b)),
        operator,
        ..
    } = predicate
    else {
        return None;
    };
    if access::key_comparison(*operator) != Some(Comparison::Eq) {
        return None;
    }
    let (base, derived) = if a.relation.0 == 0 { (a, b) } else { (b, a) };
    if base.relation.0 != 0
        || derived.relation.0 != 1
        || !base.column_type.sql_type.is_signed_integer()
        || base.column_type.sql_type != derived.column_type.sql_type
    {
        return None;
    }
    let ColumnIdentity::Output(field) = derived.identity else {
        return None;
    };
    let key = base.catalog_id()?.0;
    if !spec.projection.iter().all(|p| {
        matches!(&p.expression,Expr::Column(ColumnRef::Column(v))
        if v.relation.0==1 || v.catalog_id().is_some_and(|id|id.0==key))
    }) {
        return None;
    }
    Some(Single {
        index: None,
        key,
        field: field.0,
        kind: *kind,
    })
}

#[derive(Clone)]
pub struct Record {
    pub keys: [u64; 2],
    pub indexes: Option<Box<RecordIndexes>>,
}
#[derive(Clone)]
pub struct RecordIndexes {
    pub index: Oid,
    pub merge: Option<(Oid, Vec<sql_types::SqlType>)>,
}

fn record(spec: &Requirements<'_>) -> Option<Record> {
    let [
        Predicate::Compare {
            left: Expr::Column(ColumnRef::Column(a)),
            right: Expr::Column(ColumnRef::Column(b)),
            operator,
            ..
        },
    ] = spec.filter
    else {
        return None;
    };
    if !a.column_type.sql_type.is_composite()
        || a.column_type.sql_type != b.column_type.sql_type
        || access::key_comparison(*operator) != Some(Comparison::Eq)
        || !spec.order.is_empty()
        || !spec.group_keys.is_empty()
        || !spec.having.is_empty()
        || !spec.group_sets.is_empty()
        || spec.distinct
    {
        return None;
    }
    let (left, right) = match (a.relation.0, b.relation.0) {
        (0, 1) => (a, b),
        (1, 0) => (b, a),
        _ => return None,
    };
    let ids = [left.catalog_id()?.0, right.catalog_id()?.0];
    for p in spec.projection {
        let Expr::Column(ColumnRef::Column(x)) = &p.expression else {
            return None;
        };
        if x.catalog_id()?.0 != *ids.get(x.relation.0)? {
            return None;
        }
    }
    Some(Record {
        keys: ids,
        indexes: None,
    })
}

#[derive(Clone, Copy)]
pub struct Derived {
    pub index: Option<Oid>,
    pub outer: u64,
    pub inner: u64,
}

fn derived(spec: &Requirements<'_>, node: &LogicalOperator<'_>) -> Option<Derived> {
    let LogicalOperator::Join {
        left,
        right,
        kind: JoinKind::Left,
        conditions,
        on_probes,
        lock: None,
        ..
    } = node
    else {
        return None;
    };
    logical_scan(left)?;
    if !on_probes.is_empty()
        || !spec.filter.iter().any(|p| {
            matches!(p, Predicate::Compare { left: Expr::Column(ColumnRef::Column(v)), operator, right, .. }
                if v.relation.0 == 0 && !right.depends_on_row()
                    && access::key_comparison(*operator) == Some(Comparison::Eq))
        })
    {
        return None;
    }
    let [
        Predicate::Compare {
            left: Expr::Column(ColumnRef::Column(a)),
            right: Expr::Column(ColumnRef::Column(b)),
            operator,
            ..
        },
    ] = conditions.as_slice()
    else {
        return None;
    };
    let (outer, inner) = if a.relation.0 == 0 { (a, b) } else { (b, a) };
    if access::key_comparison(*operator) != Some(Comparison::Eq)
        || outer.relation.0 != 0
        || inner.relation.0 != 1
        || !outer.column_type.sql_type.is_signed_integer()
        || outer.column_type.sql_type != inner.column_type.sql_type
    {
        return None;
    }
    let ColumnIdentity::Output(field) = inner.identity else {
        return None;
    };
    let LogicalOperator::Inline {
        input,
        lateral: false,
        row_presence: false,
        ..
    } = &**right
    else {
        return None;
    };
    let LogicalOperator::Project { input, columns, .. } = &**input else {
        return None;
    };
    let Expr::Column(ColumnRef::Column(key)) = &columns.get(field.0)?.expression else {
        return None;
    };
    if key.relation.0 != 0 || columns.iter().any(|p| !p.expression.is_immutable()) {
        return None;
    }
    let LogicalOperator::Join {
        left,
        right,
        kind: JoinKind::Left,
        on_probes,
        conditions,
        lock: None,
        ..
    } = &**input
    else {
        return None;
    };
    if logical_scan(left).is_none()
        || !on_probes.is_empty()
        || conditions.iter().any(|p| !p.is_immutable())
    {
        return None;
    }
    let LogicalOperator::Inline {
        input,
        lateral: false,
        row_presence: false,
        ..
    } = &**right
    else {
        return None;
    };
    let LogicalOperator::Project { input, columns, .. } = &**input else {
        return None;
    };
    if !matches!(**input, LogicalOperator::OneRow)
        || columns.iter().any(|p| !p.expression.is_immutable())
    {
        return None;
    }
    Some(Derived {
        index: None,
        outer: outer.catalog_id()?.0,
        inner: key.catalog_id()?.0,
    })
}

/// A strict equality between a projected column and a projected constant
/// rejects NULL extension. The filtered derived rows can then drive the
/// loop, even though the original join preserved the other input.
#[derive(Clone, Copy)]
pub struct Reverse {
    pub index: Option<Oid>,
    pub lookup: u64,
    pub probe: usize,
}

impl Reverse {
    fn request(spec: &Requirements<'_>, node: &LogicalOperator<'_>) -> Option<Self> {
        let LogicalOperator::Join {
            left,
            right,
            kind: JoinKind::Left,
            conditions,
            on_probes,
            lock: None,
            ..
        } = node
        else {
            return None;
        };
        if logical_scan(left).is_none()
            || !on_probes.is_empty()
            || spec.filter.len() != 2
            || !spec.filter.iter().all(Predicate::is_immutable)
        {
            return None;
        }
        let LogicalOperator::Inline {
            input,
            lateral: false,
            row_presence: false,
            ..
        } = &**right
        else {
            return None;
        };
        let LogicalOperator::Project { input, columns, .. } = &**input else {
            return None;
        };
        if logical_scan(input).is_none()
            || !columns.iter().all(|p| {
                matches!(
                    p.expression,
                    Expr::Column(ColumnRef::Column(_)) | Expr::SignedInteger { .. }
                )
            })
        {
            return None;
        }
        let [
            Predicate::Compare {
                left: Expr::Column(ColumnRef::Column(a)),
                right: Expr::Column(ColumnRef::Column(b)),
                operator,
                ..
            },
        ] = conditions.as_slice()
        else {
            return None;
        };
        let (a, b) = if a.relation.0 == 0 { (a, b) } else { (b, a) };
        let ColumnIdentity::Output(probe) = b.identity else {
            return None;
        };
        if a.relation.0 != 0
            || b.relation.0 != 1
            || !a.column_type.sql_type.is_signed_integer()
            || a.column_type.sql_type != b.column_type.sql_type
            || access::key_comparison(*operator) != Some(Comparison::Eq)
            || !matches!(columns.get(probe.0)?.expression, Expr::Column(_))
        {
            return None;
        }
        let field = |v: &query::Var| {
            let ColumnIdentity::Output(i) = v.identity else {
                return None;
            };
            if v.relation.0 != 1 {
                return None;
            }
            Some(&columns.get(i.0)?.expression)
        };
        let selective = spec.filter.iter().any(|p| {
            let Predicate::Compare {
                left: Expr::Column(ColumnRef::Column(x)),
                right: Expr::Column(ColumnRef::Column(y)),
                operator,
                ..
            } = p
            else {
                return false;
            };
            access::key_comparison(*operator) == Some(Comparison::Eq)
                && matches!(
                    (field(x), field(y)),
                    (Some(Expr::Column(_)), Some(Expr::SignedInteger { .. }))
                        | (Some(Expr::SignedInteger { .. }), Some(Expr::Column(_)))
                )
        });
        selective.then_some(Self {
            index: None,
            lookup: a.catalog_id()?.0,
            probe: probe.0,
        })
    }
}
fn local(expr: &Expr) -> bool {
    match expr {
        Expr::Column(ColumnRef::Column(v)) => v.relation.0 == 1,
        Expr::Column(_)
        | Expr::OuterColumn { .. }
        | Expr::Subquery { .. }
        | Expr::OutputRef { .. } => false,
        _ => !expr.any_child(|c| !local(c)),
    }
}

/// Repeated index probes would fetch every duplicate before testing
/// an inner-local filter. Count the qualified build keys in one pass.
fn filtered_count(spec: &Requirements<'_>, node: &LogicalOperator<'_>) -> bool {
    let LogicalOperator::Join {
        left,
        right,
        kind: query::JoinKind::Inner,
        conditions,
        on_probes,
        lock: None,
        ..
    } = node
    else {
        return false;
    };
    if !conditions.is_empty()
        || !on_probes.is_empty()
        || spec.filter.len() < 2
        || ![left, right]
            .iter()
            .all(|p| matches!(&***p, LogicalOperator::Scan { lock: None, .. }))
        || !cardinality_only(spec)
    {
        return false;
    }
    let mut equality = false;
    for p in spec.filter {
        if let Some((v, _)) = access::join_equality(p, RelationIndex(1)) {
            if equality || v.relation.0 != 0 || !v.column_type.sql_type.is_signed_integer() {
                return false;
            }
            equality = true;
        } else if p.uses_parameter() || !p.is_immutable() || p.any_child(|e| !local(e)) {
            return false;
        }
    }
    equality
}

fn cardinality_only(spec: &Requirements<'_>) -> bool {
    spec.group_keys.is_empty()
        && spec.group_sets.is_empty()
        && spec.having.is_empty()
        && spec.order.is_empty()
        && !spec.projection.is_empty()
        && spec.projection.iter().all(|t| {
            matches!(&t.expression,Expr::Aggregate(a)
        if a.arguments.is_empty() && a.filter.is_none() && a.order.is_empty() && !a.distinct)
        })
}
/// A pure row count needs no payload from a matching index tuple.
fn count_alternatives(spec: &Requirements<'_>, node: &LogicalOperator<'_>) -> bool {
    let LogicalOperator::Join {
        conditions,
        lock: None,
        ..
    } = node
    else {
        return false;
    };
    matches!(
        (conditions.as_slice(), spec.filter),
        (
            [Predicate::Logical {
                operator: Op::Or,
                ..
            }],
            []
        ) | (
            [],
            [Predicate::Logical {
                operator: Op::Or,
                ..
            }]
        )
    ) && spec.order.is_empty()
        && spec.group_keys.is_empty()
        && spec.group_sets.is_empty()
        && spec.having.is_empty()
        && matches!(spec.projection,[item] if matches!(&item.expression,Expr::Aggregate(a)
            if a.function.as_ref().is_some_and(|p| p.oid == sql_types::postgres::builtins::procedure::COUNT_STAR)
            && a.filter.is_none() && a.order.is_empty() && a.arguments.is_empty() && a.ordered_alias.is_none()))
}

// Resolve a single candidate against authorized catalog entries before it
// joins the search. No physical input slot appears in the selected keys.
pub(in crate::physical_planner) fn resolve<C: crate::Statistics>(
    catalog: &mut C,
    node: &LogicalOperator<'_>,
    demand: Demand<'_>,
    candidate: super::nested::Candidate,
) -> Result<Option<Access>, C::Error> {
    use LogicalOperator::*;
    let Some(mut request) = demand.projected.and_then(|plan| plan.point.clone()) else {
        return Ok(None);
    };
    if demand.prefix {
        return Ok(None);
    }
    let Join { right, .. } = node else {
        return Ok(None);
    };
    let mut first = node;
    while let Join { left, .. } = first {
        first = left
    }
    if let Filter { input, .. } = first {
        first = input
    }
    let methods = catalog.join_methods();
    let indexed = methods.nested_loop && catalog.index_scans_enabled();
    let independent = candidate.base == 0 && !demand.correlated;
    match &mut request {
        Access::Single(path) => {
            let Scan { table, .. } = first else {
                return Ok(None);
            };
            if !independent || !catalog.index_scans_enabled() {
                return Ok(None);
            }
            if matches!(path.kind, JoinKind::Full | JoinKind::Left) {
                if catalog.seqscan_enabled() {
                    let rows = catalog.analyzed_rows(table)?;
                    let payload = catalog.estimated_payload(table)?;
                    let columns = catalog.scan_metadata(table)?.columns;
                    if !rows.is_some_and(|rows| {
                        super::super::cost::prefer_covering_columns(
                            rows,
                            payload,
                            columns,
                            &[path.key],
                        )
                    }) {
                        return Ok(None);
                    }
                }
            } else if !methods.nested_loop {
                return Ok(None);
            }
            path.index = super::super::scan::choose::covering::key(catalog, first, path.key)?;
            if path.index.is_none() {
                return Ok(None);
            }
        }
        Access::Record(record) => {
            let (Scan { table: a, .. }, Scan { table: b, .. }) = (first, right.as_ref()) else {
                return Ok(None);
            };
            if candidate.split != 1 || !independent {
                return Ok(None);
            }
            let [x, y] = record.keys;
            catalog.prepare_access(b, &[])?;
            let Some((index, fields)) = catalog.record_access(b, y)? else {
                return Ok(None);
            };
            let merge = if methods.merge {
                catalog.prepare_access(a, &[])?;
                let Some((left, _)) = catalog.record_access(a, x)? else {
                    return Ok(None);
                };
                Some((left, fields))
            } else if methods.nested_loop {
                None
            } else {
                return Ok(None);
            };
            record.indexes = Some(Box::new(RecordIndexes { index, merge }));
        }
        Access::Derived(path) => {
            if !independent || !indexed {
                return Ok(None);
            }
            let Inline { input, .. } = right.as_ref() else {
                return Ok(None);
            };
            let Project { input, .. } = input.as_ref() else {
                return Ok(None);
            };
            let Join { left, .. } = input.as_ref() else {
                return Ok(None);
            };
            let Scan { table, .. } = left.as_ref() else {
                return Ok(None);
            };
            catalog.prepare_access(table, &[])?;
            let Some(index) = catalog
                .ordered_access(table, &[path.inner], &[path.inner], true)?
                .filter(|i| i.positions == [0])
            else {
                return Ok(None);
            };
            path.index = Some(index.index);
        }
        Access::Reverse(path) => {
            if !independent || !indexed {
                return Ok(None);
            }
            let Scan { table, .. } = first else {
                return Ok(None);
            };
            catalog.prepare_access(table, &[])?;
            let Some(index) = catalog.strict_lookup(table, path.lookup)? else {
                return Ok(None);
            };
            path.index = Some(index);
        }
        Access::Composite(key) => {
            let Scan { table, .. } = first else {
                return Ok(None);
            };
            if !independent || !indexed || !catalog.strict_join_key(table, *key)? {
                return Ok(None);
            }
        }
        Access::Driver(key) => {
            let Scan { table, .. } = first else {
                return Ok(None);
            };
            if !candidate.probe.repeated
                || candidate.base != 0
                || !catalog.index_scans_enabled()
                || !methods.hash
            {
                return Ok(None);
            }
            if catalog.seqscan_enabled() {
                let payload = catalog.estimated_payload(table)?;
                let columns = catalog.scan_metadata(table)?.columns;
                if !candidate.first_rows.is_some_and(|rows| {
                    super::super::cost::prefer_covering_columns(rows, payload, columns, &[*key])
                }) {
                    return Ok(None);
                }
            }
            let Some(index) = super::super::scan::choose::covering::key(catalog, first, *key)?
            else {
                return Ok(None);
            };
            request = Access::Cover(index)
        }
        Access::Lookup if !indexed => return Ok(None),
        _ => (),
    }
    Ok(Some(request))
}
