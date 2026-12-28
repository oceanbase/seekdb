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

//! Exact lookup, hash and merge candidates for a comparison with a scan.
//! Keep the declared range identities until the consuming block binds its slots.
use super::JoinStrategy;
use crate::physical_planner::{cost, scan::choose::Demand};
use crate::{LogicalOperator, Statistics, access};
use query::{ColumnRef, Expr, JoinKind, Predicate, RelationIndex, Var};
use sql_types::Oid;

pub struct Equality {
    pub outer: Vec<Var>,
    pub column: u64,
    pub method: Method,
}

pub enum Method {
    Lookup { primary: bool, index: Option<Oid> },
    Hash,
    HashLeft,
    Merge,
}

fn keys(
    conditions: &[Predicate],
    filters: &[Predicate],
    relation: RelationIndex,
    ranges: &[RelationIndex],
    hash: bool,
) -> Option<(Vec<Var>, u64, bool)> {
    let tests = conditions.iter().chain(filters);
    // A reordered prefix need not have increasing range numbers. Only
    // the test for membership in the prefix needs the inverse ordering.
    let position = |id: RelationIndex| {
        if ranges.is_empty() {
            Some(id)
        } else {
            ranges
                .iter()
                .position(|&range| range == id)
                .map(RelationIndex)
        }
    };
    let inner = position(relation)?;
    let lookup = |term: &Predicate, widen| {
        let mut mapped;
        let predicate = if ranges.is_empty() {
            term
        } else {
            mapped = term.clone();
            mapped.substitute_columns(&mut |mut var: Var, levels| {
                if levels != 0 {
                    return None;
                }
                var.relation = position(var.relation)?;
                Some(Expr::Column(ColumnRef::Column(var)))
            });
            &mapped
        };
        let (mut outer, key) = if widen {
            let (var, key) = access::hash_equality(predicate, inner)?;
            (vec![var], key)
        } else {
            access::join_keys(predicate, inner)?
        };
        if !ranges.is_empty() {
            for var in &mut outer {
                var.relation = *ranges.get(var.relation.0)?;
            }
        }
        Some((outer, key, widen))
    };
    tests.clone().find_map(|p| lookup(p, false)).or_else(|| {
        hash.then(|| tests.clone().find_map(|p| lookup(p, true)))
            .flatten()
    })
}

pub(in crate::physical_planner) fn select<C: Statistics>(
    catalog: &mut C,
    node: &LogicalOperator<'_>,
    demand: Demand<'_>,
) -> Result<Option<JoinStrategy>, C::Error> {
    use LogicalOperator::*;
    let Join {
        left,
        right,
        kind,
        conditions,
        ..
    } = node
    else {
        return Ok(None);
    };
    if matches!(kind, JoinKind::Right | JoinKind::Full) {
        return Ok(None);
    }
    let (right, local) = match right.as_ref() {
        Filter { input, predicates } => (input.as_ref(), predicates.as_slice()),
        node => (node, &[][..]),
    };
    let Scan {
        table, relation, ..
    } = right
    else {
        return Ok(None);
    };
    let filters = if *kind == JoinKind::Inner && !demand.nullable {
        demand.filters
    } else {
        &[]
    };
    let methods = catalog.join_methods();
    let Some((outer, column, widen)) =
        keys(conditions, filters, *relation, demand.ranges, methods.hash)
    else {
        return Ok(None);
    };
    let direct = !demand.correlated && !demand.prefix && !demand.startup;
    let source = match left.as_ref() {
        Scan { table, .. } => Some(table),
        _ => None,
    };
    let small_self = direct
        && *kind == JoinKind::Inner
        && !methods.merge
        && !methods.hash
        && methods.nested_loop
        && catalog.seqscan_enabled()
        && local.is_empty()
        && table.sampling.is_none()
        && table.index_hints.is_none()
        && source.is_some_and(|left| left.id == table.id && left.sampling.is_none());
    let small = local.is_empty()
        && (small_self || *kind == JoinKind::Left)
        && catalog
            .estimated_rows(table)?
            .is_some_and(cost::cheap_rescan);
    let signed = outer[0].column_type.sql_type.is_signed_integer();
    let single = outer.len() == 1;
    let unmatched = *kind == JoinKind::Left
        && direct
        && methods.hash
        && matches!(demand.filters,[Predicate::NullTest{operand:Expr::Column(ColumnRef::Column(var)),negated:false,row_width:None}]
            if var.relation==*relation && var.catalog_id().is_some_and(|id| id.0==column));
    let want_loop = !unmatched
        && !widen
        && (methods.nested_loop || !signed || !(methods.hash || methods.merge && single));
    let primary = catalog.scan_metadata(table)?.primary;
    let mut method = None;
    if want_loop && !small && single && primary.is_some() {
        let primary = primary == Some(column) && outer[0].column_type.sql_type.is_integer();
        let index = if catalog.index_scans_enabled() {
            catalog.prepare_access(table, local)?;
            catalog
                .index_access(table, |_| true, |id, _| (id == column).then_some(()))?
                .map(|(id, _)| id)
        } else {
            None
        };
        if primary || index.is_some() {
            method = Some(Method::Lookup { primary, index });
        }
    }
    if widen
        && !small
        && !unmatched
        && single
        && *kind == JoinKind::Left
        && !demand.prefix
        && methods.nested_loop
        && catalog.index_scans_enabled()
        && table.sampling.is_none()
        && table.index_hints.is_none()
    {
        if let Some(left) = source.filter(|l| l.sampling.is_none()) {
            if matches!((catalog.estimated_rows(left)?,catalog.estimated_rows(table)?),(Some(l),Some(r)) if l*4.0<r)
            {
                catalog.prepare_access(table, local)?;
                method = catalog
                    .ordered_access(table, &[column], &[column], true)?
                    .filter(|path| path.positions == [0])
                    .map(|path| Method::Lookup {
                        primary: false,
                        index: Some(path.index),
                    });
            }
        }
    }
    let repeated = !demand.correlated && !demand.startup
        && (demand.prefix
            || matches!(&**left, Join { .. })
            || relation.0 > 1 && demand.ranges.is_empty());
    if method.is_none()
        && signed
        && (!want_loop || !small || repeated || !demand.filters.is_empty())
    {
        let input = source.filter(|_| direct && *kind == JoinKind::Inner && single);
        let shared = methods.merge
            && input.is_some_and(|l| {
                l.id == Oid::INVALID && l.id == table.id && l.version == table.version
            });
        let work = if input.is_some() && table.id == Oid::INVALID {
            catalog.prepare_access(table, local)?;
            catalog.working_table(table)?
        } else {
            false
        };
        let spool = input.is_some_and(|left| left.id == Oid::INVALID);
        let prefer_merge = demand.merge_prefix
            || direct
                && !demand.correlated
                && outer.len() == 1
                && demand.ranges.is_empty()
                && outer_merge(node, demand.filters, catalog, demand.startup)?;
        method =
            if work && spool && methods.hash && outer[0].column_type.sql_type.oid() == Oid::INT4 {
                Some(Method::HashLeft)
            } else if widen
                || methods.hash && !prefer_merge && !shared && !(work && !spool && methods.merge)
            {
                Some(Method::Hash)
            } else if methods.merge && single {
                Some(Method::Merge)
            } else {
                None
            };
    }
    Ok(method.map(|method| {
        JoinStrategy::Equality(Box::new(Equality {
            outer,
            column,
            method,
        }))
    }))
}

pub fn outer_merge<C: Statistics>(
    node: &LogicalOperator<'_>,
    filters: &[Predicate],
    catalog: &C,
    first_row: bool,
) -> Result<bool, C::Error> {
    let LogicalOperator::Join {
        left,
        right,
        kind,
        conditions,
        on_probes,
        lock: None,
        ..
    } = node
    else {
        return Ok(false);
    };
    if !first_row
        && catalog.join_methods().merge
        && catalog.sort_enabled()
        && on_probes.is_empty()
        && matches!(kind, JoinKind::Inner | JoinKind::Left)
    {
        if let (
            LogicalOperator::Scan {
                table: l,
                relation: li,
                ..
            },
            LogicalOperator::Scan {
                table: r,
                relation: ri,
                ..
            },
        ) = (&**left, &**right)
        {
            let predicate = match (conditions.as_slice(), filters) {
                ([on], []) => Some(on),
                ([], [filter]) if *kind == JoinKind::Inner => Some(filter),
                _ => None,
            };
            if let Some((outer, inner)) = predicate
                .and_then(|p| access::join_equality(p, *ri))
                .filter(|(v, _)| v.relation == *li)
            {
                if let Some(key) = outer
                    .catalog_id()
                    .filter(|_| outer.column_type.sql_type.is_signed_integer())
                {
                    return prefer_merge(catalog, l, key.0, r, inner);
                }
            }
        }
    }
    Ok(false)
}

pub fn prefer_merge<C: Statistics>(
    catalog: &C,
    l: &query::RelationRef<'_>,
    lhs: u64,
    r: &query::RelationRef<'_>,
    rhs: u64,
) -> Result<bool, C::Error> {
    // A merge walks duplicate ranges sequentially. Prefer it when a
    // hash lookup would revisit many entries in a bucket for both sides.
    let duplicates = |table, column| -> Result<f32, C::Error> {
        let rows = catalog.estimated_rows(table)?.unwrap_or(1000.);
        let distinct = catalog.estimated_groups(table, column)?.unwrap_or(200.);
        Ok(rows / distinct.max(1.))
    };
    Ok(duplicates(l, lhs)? > 4. && duplicates(r, rhs)? > 4.)
}

/// Projecting either side of a strict inner merge key preserves its
/// order. Verify the logical column identity before it becomes a slot.
pub fn forwards_join_key(node: &LogicalOperator<'_>) -> bool {
    let LogicalOperator::Inline {
        input,
        lateral: false,
        ..
    } = node
    else {
        return false;
    };
    let LogicalOperator::Project { input, columns, .. } = &**input else {
        return false;
    };
    let [item] = columns.as_slice() else {
        return false;
    };
    let LogicalOperator::Join {
        kind: query::JoinKind::Inner,
        conditions,
        left,
        right,
        ..
    } = &**input
    else {
        return false;
    };
    let (LogicalOperator::Scan { .. }, LogicalOperator::Scan { .. }, [p]) =
        (&**left, &**right, conditions.as_slice())
    else {
        return false;
    };
    let Predicate::Compare {
        left,
        right,
        operator,
        ..
    } = p
    else {
        return false;
    };
    access::key_comparison(*operator) == Some(query::Comparison::Eq)
        && matches!(item.expression, Expr::Column(_))
        && (left == &item.expression || right == &item.expression)
}

pub fn is_append(mut input: &LogicalOperator<'_>) -> bool {
    while let LogicalOperator::Project { input: child, .. } = input {
        input = child;
    }
    matches!(
        input,
        LogicalOperator::Set {
            operator: sql_types::query::SetOperator::UnionAll,
            ..
        }
    )
}

/// An ordered extension or lateral append can justify a merge in
/// the first pair even when it is not the root of this join chain.
pub(in crate::physical_planner) fn prefix_merge<C: Statistics>(
    catalog: &C,
    node: &LogicalOperator<'_>,
    demand: Demand<'_>,
) -> Result<bool, C::Error> {
    use LogicalOperator::*;
    if demand.prefix {
        return Ok(demand.merge_prefix);
    }
    if demand.correlated || !catalog.join_methods().merge {
        return Ok(false);
    }
    let Join {
        right, kind, left, ..
    } = node
    else {
        return Ok(false);
    };
    let fixed = matches!(demand.filters,[Predicate::Compare{left:Expr::Coalesce{..},right:Expr::SignedInteger{..},operator,..}]
        if access::key_comparison(*operator)==Some(query::Comparison::Eq));
    let ordered = !demand.startup
        && catalog.sort_enabled()
        && (*kind == JoinKind::Left && forwards_join_key(right)
            || *kind == JoinKind::Inner
                && matches!(right.as_ref(),Inline{lateral:true,input,..} if is_append(input)));
    if !ordered && !fixed {
        return Ok(false);
    }
    let mut first = &**left;
    while let Join { left, .. } = first {
        if !matches!(left.as_ref(), Join { .. }) {
            break;
        }
        first = left;
    }
    let Join {
        left,
        right,
        conditions,
        kind: JoinKind::Left | JoinKind::Inner,
        ..
    } = first
    else {
        return Ok(false);
    };
    let (
        Scan { table: a, .. },
        Scan {
            table: b, relation, ..
        },
    ) = (left.as_ref(), right.as_ref())
    else {
        return Ok(false);
    };
    if !fixed && conditions.len() != 1 {
        return Ok(false);
    }
    let Some((v, key)) = conditions
        .iter()
        .find_map(|p| access::join_equality(p, *relation))
    else {
        return Ok(false);
    };
    match v.catalog_id() {
        Some(id) if v.column_type.sql_type.is_signed_integer() => {
            prefer_merge(catalog, a, id.0, b, key)
        }
        _ => Ok(false),
    }
}
