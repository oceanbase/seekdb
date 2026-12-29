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

//! Decide membership semantics while the original child scopes and
//! comparison expressions are available. A child can use one strategy.
pub mod anti;
mod branch;
mod keys;
mod parallel;
pub mod projection;
pub mod semi;
pub use branch::BranchPlan;
pub use keys::{ComparisonProbe, Member};
pub use parallel::ParallelSemi;
pub(crate) mod values;
use super::{cte, join::equality, membership::UniquePairs};
use crate::{
    LogicalOperator, Statistics, SubqueryTest, access, fixed_exists, logical_plan::logical_scan,
};
use query::{ColumnRef, Expr, JoinKind, Predicate, RelationIndex};
pub use values::{Deduplicate, ValuesProbe};

pub enum SubqueryStrategy {
    Common(cte::Membership),
    Fixed(fixed_exists::Restrictions),
    Required(Required),
    Probe(Probe),
}

pub struct Probe {
    pub partitions:Option<super::partition::membership::Membership>,
    pub member_leaves:Vec<usize>,
    pub joined: Option<std::sync::Arc<super::partition::Aligned>>,
    pub branch: Option<BranchPlan>,
    pub unique_probe: Option<(u64, sql_types::Oid)>,
    pub filtered: Option<FilteredKey>,
    pub values: Option<ValuesProbe>,
    pub pairs: Option<Box<UniquePairs>>,
    pub semi: Option<semi::SemiJoin>,
    pub parallel: Option<ParallelSemi>,
    pub expansion: Option<bool>,
    pub restrict_driver: bool,
    pub projected:Option<projection::Projected>,
    pub restrict_preserved:bool,
    pub lateral:Option<(u64,Expr)>,
    pub anti: Option<anti::AntiJoin>,
    pub right_anti: Option<anti::RightAnti>,
    pub point_anti: Option<anti::PointAnti>,
    pub merge_anti: bool,
    pub member: Option<Member>,
    pub comparison: Option<ComparisonProbe>,
}

fn scan_at(node: &LogicalOperator<'_>, index: usize) -> bool {
    logical_scan(node).is_some_and(|(relation, _)| relation.0 == index)
}

pub(crate) fn select<C: Statistics>(
    catalog: &mut C,
    node: &LogicalOperator<'_>,
    demand: super::scan::choose::Demand<'_>,
    pairs: Option<Box<UniquePairs>>,
) -> Result<Option<SubqueryStrategy>, C::Error> {
    use LogicalOperator::*;
    let (input, projection) = match node {
        Project { input, columns, .. } | Window { input, columns, .. } => {
            (input.as_ref(), Some(columns.as_slice()))
        }
        Aggregate {
            input,
            columns,
            keys,
            sets,
            having,
            ..
        } => (
            input.as_ref(),
            (keys.is_empty() && sets.is_empty() && having.is_empty()).then_some(columns.as_slice()),
        ),
        _ => return Ok(None),
    };
    let (input, filters) = match input {
        Filter { input, predicates } => (input.as_ref(), predicates.as_slice()),
        input => (input, &[][..]),
    };
    let filtered = !filters.is_empty();
    let SubqueryFilter {
        outer,
        inner,
        predicates,
        test,
        negated,
        ..
    } = input
    else {
        return Ok(None);
    };
    let methods = catalog.join_methods();
    let positive = !*negated;
    let independent = positive && !demand.correlated && !filtered;
    let exists = matches!(test.as_ref(), SubqueryTest::Exists { negated: false });
    if independent && !demand.startup && methods.hash && demand.order.is_empty() {
        if let Some((key, covered)) =
            projection.and_then(|columns| required(outer, inner, predicates, test, columns))
        {
            let index = match outer.as_ref() {
                Join { left, .. } if covered => {
                    super::scan::choose::covering::key(catalog, left, key[0])?
                }
                _ => None,
            };
            return Ok(Some(SubqueryStrategy::Required(Required { key, index })));
        }
    }
    if independent && exists {
        if let Some(keys) = fixed(outer, inner, predicates) {
            return Ok(Some(SubqueryStrategy::Fixed(keys)));
        }
    }
    let parallel = if positive && methods.hash && exists && filtered && !demand.startup {
        parallel::select(catalog, outer, inner, filters, predicates)?
    } else {
        None
    };
    let simple = positive && predicates.is_empty();
    let unique_member = simple
        && methods.hash
        && !demand.startup
        && !filtered
        && matches!(
            outer.as_ref(),
            Scan { lock: None, .. } | Inline { .. } | FunctionScan { .. }
        )
        && unique_member(catalog, inner, test)?;
    let values = if simple && pairs.is_none() {
        let columns = if demand.distinct.is_none() {
            projection
        } else {
            None
        };
        values::membership(catalog, outer, inner, test, columns, demand.order)?
    } else {
        None
    };
    let direct = matches!(outer.as_ref(), Scan { lock: None, .. });
    let branch = if simple
        && !filtered
        && direct
        && !demand.startup
        && methods.hash
        && catalog.index_scans_enabled()
    {
        branch::select(catalog, inner, test)?
    } else {
        None
    };
    let unique_probe = if independent && direct && !demand.startup && exists {
        unique_probe(catalog, inner, predicates)?
    } else {
        None
    };
    let anti = anti::select(catalog, outer, inner, predicates, test, *negated)?;
    let point_anti = if independent && prefer_points(catalog, outer, inner, test)? {
        anti::point(catalog, inner, test, predicates, anti.as_ref())?
    } else {
        None
    };
    let right_anti = if positive && matches!(test.as_ref(), SubqueryTest::Exists { negated: true })
    {
        anti::right(catalog, outer, inner, predicates, filters)?
    } else {
        None
    };
    let merge_anti = positive
        && !demand.startup
        && methods.merge
        && catalog.sort_enabled()
        && matches!(outer.as_ref(), Scan { lock: None, .. })
        && matches!(inner.as_ref(), Inline { .. })
        && matches!(test.as_ref(), SubqueryTest::Exists { negated: true });
    let member = if direct
        && !filtered
        && !demand.startup
        && methods.hash
        && anti.is_none()
        && right_anti.is_none()
        && point_anti.is_none()
        && values.is_none()
        && unique_probe.is_none()
    {
        let only_constants = demand.order.is_empty()
            && projection.is_some_and(|targets| {
                targets
                    .iter()
                    .all(|p| matches!(p.expression, Expr::SignedInteger { .. }))
            });
        keys::member(
            catalog,
            outer,
            inner,
            predicates,
            test,
            *negated,
            unique_member,
            branch.is_some(),
            only_constants,
        )?
    } else {
        None
    };
    let comparison = if predicates.is_empty() {
        keys::comparison(catalog, inner, test, positive)?
    } else {
        None
    };
    let filtered = if independent
        && !demand.startup
        && methods.nested_loop
        && !methods.hash
        && !methods.merge
        && !predicates.is_empty()
        && !matches!(outer.as_ref(), Join { .. } | Scan { lock: Some(_), .. })
    {
        filtered_key(catalog, inner, test, predicates)?
    } else {
        None
    };
    let merge_outer = simple
        && matches!(test.as_ref(), SubqueryTest::Quantified { any: false, .. })
        && prefer_merge(catalog, outer)?;
    let restrict_driver = positive
        && !merge_outer
        && !demand.correlated
        && direct
        && matches!(inner.as_ref(), Scan { .. })
        && quantified_driver_filter(test, predicates, filters);
    let expansion = if simple && anti.is_none() && repeated_output(test, inner) {
        let hash = hash_expansion(catalog, outer, inner)?;
        (hash || methods.nested_loop).then_some(hash)
    } else {
        None
    };
    let joined=if pairs.is_none() && independent && !demand.startup && methods.partitionwise && methods.hash
        && predicates.is_empty() && matches!(test.as_ref(),SubqueryTest::Quantified{any:true,..})
        && matches!(outer.as_ref(),Join{kind:query::JoinKind::Inner,conditions,..} if conditions.len()==1)
        && super::join::fractional::plain_scan(inner)==Some(0) {
        let targets=match node {Project{columns,..}|Window{columns,..}|Aggregate{columns,..}=>columns,_=>unreachable!()};
        super::partition::Aligned::select(catalog,outer,filters,matches!(node,Aggregate{keys,..} if !keys.is_empty()),targets)?
    }else{None};
    let partitions=if positive && !demand.startup && !demand.correlated {
        super::partition::membership::select(catalog,outer,inner,test,predicates,filters,demand.order)?
    }else{None};
    Ok(Some(SubqueryStrategy::Probe(Probe {
        member_leaves:match &joined{
            Some(path)=>super::partition::membership::joined(catalog,outer,inner,test,path)?,
            None=>vec![],
        },
        partitions,joined,
        branch,
        unique_probe,
        filtered,
        values,
        pairs,
        parallel,
        semi: if positive
            && methods.hash
            && matches!(outer.as_ref(), Scan { lock: None, .. })
            && matches!(inner.as_ref(), Scan { .. })
        {
            semi::select(
                test,
                predicates,
                catalog.hash_aggregation_enabled() && !demand.startup,
            )
        } else {
            None
        },
        expansion,
        restrict_driver,
        projected:if methods.hash&&simple&&direct&&anti.is_none(){projection::projected(catalog,inner,test)?}else{None},
        lateral:if methods.hash&&demand.correlated{projection::right_keys(input,filters)}else{None},
        anti,
        point_anti,
        right_anti,
        merge_anti,
        restrict_preserved:merge_outer&&methods.hash&&projection::restrict(catalog,outer,inner,test)?,
        member,
        comparison,
    })))
}

pub struct Required {
    pub key: [u64; 2],
    pub index: Option<sql_types::Oid>,
}

fn local(e: &Expr, child: bool) -> bool {
    match e {
        Expr::Column(ColumnRef::Column(v)) => v.relation.0 == if child { 0 } else { 1 },
        Expr::OuterColumn {
            value: ColumnRef::Column(v),
            levels: 1,
        } => child && v.relation.0 == 1,
        Expr::OuterColumn { .. } | Expr::Column(_) | Expr::Subquery { .. } => false,
        _ => !e.any_child(|c| !local(c, child)),
    }
}

fn required(
    outer: &LogicalOperator<'_>,
    inner: &LogicalOperator<'_>,
    predicates: &[Predicate],
    test: &SubqueryTest,
    columns: &[query::TargetEntry<'_>],
) -> Option<([u64; 2], bool)> {
    let LogicalOperator::Join {
        left,
        right,
        kind: JoinKind::Left,
        conditions,
        on_probes,
        lock: None,
        ..
    } = outer
    else {
        return None;
    };
    let [on] = conditions.as_slice() else {
        return None;
    };
    if !on_probes.is_empty() || !scan_at(left, 0) || !scan_at(right, 1) || !scan_at(inner, 0) {
        return None;
    }
    let (a, b) = access::join_equality(on, query::RelationIndex(1))?;
    if !a.column_type.sql_type.is_signed_integer() {
        return None;
    }
    let key = [a.catalog_id()?.0, b];
    let SubqueryTest::Quantified {
        left: Expr::Row(fields),
        right: Expr::Row(outputs),
        operator,
        any: true,
    } = test
    else {
        return None;
    };
    if access::key_comparison(*operator) != Some(query::Comparison::Eq)
        || !fields
            .iter()
            .any(|e| matches!(e, Expr::Column(ColumnRef::Column(_))))
        || !fields.iter().all(|e| local(e, false))
        || !outputs.iter().all(|e| local(e, true))
        || predicates.iter().any(|p| p.any_child(|e| !local(e, true)))
    {
        return None;
    }
    let covered=columns.iter().all(|p|matches!(&p.expression,Expr::Column(ColumnRef::Column(v)) if v.relation.0==1 || v.catalog_id().is_some_and(|id|id.0==key[0])));
    Some((key, covered))
}

fn fixed(
    outer: &LogicalOperator<'_>,
    inner: &LogicalOperator<'_>,
    predicates: &[Predicate],
) -> Option<fixed_exists::Restrictions> {
    if !scan_at(inner, 0) {
        return None;
    }
    let width = match outer {
        n if scan_at(n, 0) => 1,
        LogicalOperator::Join {
            left,
            right,
            kind: query::JoinKind::Inner,
            conditions,
            on_probes,
            lock: None,
            ..
        } if scan_at(left, 0)
            && scan_at(right, 1)
            && conditions.is_empty()
            && on_probes.is_empty() =>
        {
            2
        }
        _ => return None,
    };
    crate::fixed_exists::restrictions(predicates, width)
}

fn prefer_merge<C: Statistics>(
    catalog: &C,
    mut node: &LogicalOperator<'_>,
) -> Result<bool, C::Error> {
    if !catalog.join_methods().merge || !catalog.sort_enabled() {
        return Ok(false);
    }
    loop {
        match node {
            LogicalOperator::Inline {
                input,
                lateral: false,
                ..
            }
            | LogicalOperator::Project { input, .. }
            | LogicalOperator::Filter { input, .. } => node = input,
            LogicalOperator::Join {
                left,
                right,
                kind,
                conditions,
                on_probes,
                lock: None,
                ..
            } if on_probes.is_empty() && matches!(kind, JoinKind::Inner | JoinKind::Left) => {
                if *kind == JoinKind::Left
                    && matches!(
                        conditions.as_slice(),
                        [] | [Predicate::Truth(Expr::Boolean(true))]
                    )
                {
                    node = left;
                    continue;
                }
                let (
                    LogicalOperator::Scan { table: l, .. },
                    LogicalOperator::Scan { table: r, .. },
                    [predicate],
                ) = (&**left, &**right, conditions.as_slice())
                else {
                    return Ok(false);
                };
                let Some((var, id)) = access::join_equality(predicate, RelationIndex(1)) else {
                    return Ok(false);
                };
                let Some(key) = var.catalog_id() else {
                    return Ok(false);
                };
                if !var.column_type.sql_type.is_signed_integer() {
                    return Ok(false);
                }
                return equality::prefer_merge(catalog, l, key.0, r, id);
            }
            _ => return Ok(false),
        }
    }
}

/// A small set of candidates can check absence without building the
/// complete exclusion set. Only use equality after the NOT IN null proof.
fn prefer_points<C: Statistics>(
    catalog: &C,
    outer: &crate::LogicalOperator<'_>,
    inner: &crate::LogicalOperator<'_>,
    test: &SubqueryTest,
) -> Result<bool, C::Error> {
    use crate::LogicalOperator::Scan;
    if !catalog.join_methods().nested_loop
        || !catalog.index_scans_enabled()
        || !matches!(
            test,
            SubqueryTest::Exists { negated: true } | SubqueryTest::Quantified { any: false, .. }
        )
    {
        return Ok(false);
    }
    let (
        Scan {
            table: left,
            lock: None,
            ..
        },
        Scan {
            table: right,
            lock: None,
            ..
        },
    ) = (outer, inner)
    else {
        return Ok(false);
    };
    Ok(
        matches!((catalog.estimated_rows(left)?,catalog.estimated_rows(right)?),
        (Some(n),Some(m)) if n*3.0<m),
    )
}

/// A positive equality test against a unique base key cannot multiply
/// outer rows. Keep the comparison recheck and hide the extra columns.
fn unique_member<C: Statistics>(
    catalog: &C,
    inner: &LogicalOperator<'_>,
    test: &crate::SubqueryTest,
) -> Result<bool, C::Error> {
    let Some((_, table)) = logical_scan(inner) else {
        return Ok(false);
    };
    let crate::SubqueryTest::Quantified {
        operator,
        right: Expr::Column(query::ColumnRef::Column(v)),
        any: true,
        ..
    } = test
    else {
        return Ok(false);
    };
    let Some(id) = v.catalog_id() else {
        return Ok(false);
    };
    Ok(
        access::key_comparison(*operator) == Some(query::Comparison::Eq)
            && v.column_type.sql_type.is_signed_integer()
            && catalog.grouping_key(table, &[id.0])?.is_some(),
    )
}

/// Estimate a grouped scan with ProjectSet and an equality between
/// two projected columns. A nested loop can return its first match before
/// consuming the inner, so prefer it when total costs agree within 1%.
fn hash_expansion<C: Statistics>(
    catalog: &C,
    outer: &LogicalOperator<'_>,
    inner: &LogicalOperator<'_>,
) -> Result<bool, C::Error> {
    if !catalog.join_methods().hash {
        return Ok(false);
    }
    if !catalog.join_methods().nested_loop {
        return Ok(true);
    }
    let LogicalOperator::Scan { table: left, .. } = outer else {
        return Ok(false);
    };
    let LogicalOperator::Inline { input, .. } = inner else {
        return Ok(false);
    };
    let LogicalOperator::Aggregate { input, columns, .. } = &**input else {
        return Ok(false);
    };
    let LogicalOperator::Scan { table: right, .. } = &**input else {
        return Ok(false);
    };
    fn expansion(e: &Expr) -> Option<u64> {
        if e.returns_set() {
            return series_size(e);
        }
        let Expr::Call { operands, .. } = e else {
            return None;
        };
        operands.iter().filter_map(expansion).max()
    }
    let Some(factor) = columns
        .iter()
        .filter_map(|c| expansion(&c.expression))
        .max()
    else {
        return Ok(false);
    };
    let (Some(n), Some(m)) = (
        catalog.estimated_rows(left)?,
        catalog.estimated_rows(right)?,
    ) else {
        return Ok(false);
    };
    let (outer, groups) = (f64::from(n).max(1.), f64::from(m).max(1.));
    let expanded = groups * factor.max(1) as f64;
    let inner = (expanded * 0.005).round().max(1.);
    // Two scans, grouping, series evaluation, result projection and filter.
    let tuple = 0.01;
    let op = 0.0025;
    let common =
        2.0 + outer * tuple + groups * (2. * tuple + 3. * op) + expanded * (2. * tuple + 5. * op);
    let materialize = inner * 2. * op + (outer - 1.) * inner * op;
    let nested = common + materialize + outer * inner * (tuple + op);
    let hash = common + inner * (tuple + op) + outer * op + tuple;
    Ok(nested > hash * 1.01 && outer > 1.)
}

pub fn series_size(argument: &Expr) -> Option<u64> {
    use query::Function;
    use sql_types::postgres::builtins::procedure::*;
    let Expr::Call {
        function: Function::Procedure(p),
        operands,
        ..
    } = argument
    else {
        return None;
    };
    if !matches!(
        p.oid,
        GENERATE_SERIES
            | GENERATE_SERIES_STEP
            | GENERATE_SERIES_BIGINT
            | GENERATE_SERIES_BIGINT_STEP
    ) {
        return None;
    }
    let integer = |e: &Expr| match e {
        Expr::SignedInteger { value, .. } => Some(i128::from(*value)),
        _ => None,
    };
    let first = integer(operands.first()?)?;
    let last = integer(operands.get(1)?)?;
    let step = match operands.get(2) {
        Some(e) => integer(e)?,
        None => 1,
    };
    if step == 0 {
        return None;
    }
    let size = if (last - first) * step.signum() < 0 {
        0
    } else {
        (last - first) / step + 1
    };
    u64::try_from(size).ok()
}

/// A positive EXISTS may emit the matching pair and project away the inner
/// columns only if the correlation alone proves at most one matching row.
/// Local restrictions still have to be checked on that row.
fn unique_probe<C: Statistics>(
    catalog: &mut C,
    inner: &LogicalOperator<'_>,
    predicates: &[Predicate],
) -> Result<Option<(u64, sql_types::Oid)>, C::Error> {
    let methods = catalog.join_methods();
    let LogicalOperator::Scan {
        table, lock: None, ..
    } = inner
    else {
        return Ok(None);
    };
    if !methods.nested_loop
        || methods.hash
        || methods.merge
        || !catalog.index_scans_enabled()
        || table.index_hints.is_some()
        || table.sampling.is_some()
        || predicates.len() < 2
    {
        return Ok(None);
    }
    let mut probe = None;
    for p in predicates {
        let Predicate::Compare {
            operator,
            left,
            right,
            ..
        } = p
        else {
            return Ok(None);
        };
        let Some(op) = access::key_comparison(*operator) else {
            return Ok(None);
        };
        if !p.is_immutable() {
            return Ok(None);
        }
        let (a, b) = match (left, right) {
            (
                Expr::OuterColumn {
                    levels: 1,
                    value: ColumnRef::Column(a),
                },
                Expr::Column(ColumnRef::Column(b)),
            )
            | (
                Expr::Column(ColumnRef::Column(b)),
                Expr::OuterColumn {
                    levels: 1,
                    value: ColumnRef::Column(a),
                },
            ) => (a, b),
            (Expr::Column(ColumnRef::Column(_)), Expr::SignedInteger { .. }) => continue,
            _ => return Ok(None),
        };
        if probe.is_some()
            || op != query::Comparison::Eq
            || !a.column_type.sql_type.is_signed_integer()
            || a.column_type.sql_type != b.column_type.sql_type
        {
            return Ok(None);
        }
        let (Some(x), Some(y)) = (a.catalog_id(), b.catalog_id()) else {
            return Ok(None);
        };
        if a.relation.0 != 0 || !catalog.strict_join_key(table, y.0)? {
            return Ok(None);
        }
        probe = Some((x.0, y.0));
    }
    let Some((driver, key)) = probe else {
        return Ok(None);
    };
    catalog.prepare_access(table, &[])?;
    Ok(catalog
        .strict_point_access(table, key)?
        .map(|index| (driver, index)))
}

// If grouping removes enough repeated candidates, pay the one-time
// hash build instead of repeatedly comparing the same inner keys.
pub struct FilteredKey {
    pub column: u64,
    pub group: bool,
}

fn filtered_key<C: Statistics>(
    catalog: &C,
    inner: &LogicalOperator<'_>,
    test: &SubqueryTest,
    predicates: &[Predicate],
) -> Result<Option<FilteredKey>, C::Error> {
    let SubqueryTest::Quantified {
        left: Expr::Column(ColumnRef::Column(a)),
        right: Expr::Column(ColumnRef::Column(b)),
        operator,
        any: true,
    } = test
    else {
        return Ok(None);
    };
    if !matches!(inner,LogicalOperator::Scan{..}) || !a.column_type.sql_type.is_signed_integer()
        || !b.column_type.sql_type.is_signed_integer() || access::key_comparison(*operator)!=Some(query::Comparison::Eq)
        || !predicates.iter().all(|p|matches!(p,Predicate::NullTest{row_width:None,negated:true,operand:Expr::Column(ColumnRef::Column(v))} if v.relation.0==0)){
        return Ok(None)
    }
    let Some(column) = b.catalog_id() else {
        return Ok(None);
    };
    Ok(Some(FilteredKey {
        column: column.0,
        group: prefer_groups(catalog, inner, test)?,
    }))
}

fn repeated_output(test: &SubqueryTest, inner: &LogicalOperator<'_>) -> bool {
    let SubqueryTest::Quantified {
        left: Expr::Row(left),
        right: Expr::Row(right),
        operator,
        any: true,
    } = test
    else {
        return false;
    };
    let ([x, y], [a, b]) = (left.as_slice(), right.as_slice()) else {
        return false;
    };
    matches!(inner, LogicalOperator::Inline { .. })
        && x == y
        && a != b
        && access::key_comparison(*operator) == Some(query::Comparison::Eq)
        && [x, a, b]
            .iter()
            .all(|expr| expr.sql_type().is_some_and(|t| t.is_signed_integer()))
}

fn prefer_groups<C: Statistics>(
    catalog: &C,
    inner: &LogicalOperator<'_>,
    test: &SubqueryTest,
) -> Result<bool, C::Error> {
    let (
        LogicalOperator::Scan { table, .. },
        SubqueryTest::Quantified {
            right: Expr::Column(ColumnRef::Column(key)),
            any: true,
            ..
        },
    ) = (inner, test)
    else {
        return Ok(false);
    };
    let Some(id) = key.catalog_id() else {
        return Ok(false);
    };
    if !catalog.hash_aggregation_enabled() {
        return Ok(false);
    }
    Ok(
        matches!((catalog.estimated_groups(table,id.0)?,catalog.estimated_rows(table)?),
            (Some(groups),Some(rows)) if groups*2.0<=rows),
    )
}

// A quantified WHERE test may scan the inner relation for every driver
// row. Evaluate cheap, non-throwing local restrictions first. Keep the
// original evaluation order if either side can have visible side effects.
fn quantified_driver_filter(
    test: &crate::SubqueryTest,
    inner: &[query::Predicate],
    filters: &[query::Predicate],
) -> bool {
    use query::{ColumnRef, Expr, Predicate};
    let crate::SubqueryTest::Quantified {
        left,
        right,
        operator,
        ..
    } = test
    else {
        return false;
    };
    let atom = |e: &Expr| match e {
        Expr::Column(ColumnRef::Column(v)) => {
            v.relation.0 == 0
                && !v.generated
                && v.catalog_id().is_some()
                && v.column_type.sql_type.is_signed_integer()
        }
        Expr::SignedInteger { .. } => true,
        _ => false,
    };
    !filters.is_empty()
        && operator.is_immutable()
        && left.is_immutable()
        && right.is_immutable()
        && inner.iter().all(Predicate::is_immutable)
        && filters.iter().all(|p| {
            matches!(p,
            Predicate::Compare { operator, left, right, .. }
                if access::key_comparison(*operator).is_some() && atom(left) && atom(right))
        })
}
