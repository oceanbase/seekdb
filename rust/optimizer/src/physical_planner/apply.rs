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

//! Plan correlated EXISTS and computed membership before binding scalar
//! apply children. Their estimates depend on the parent filter and outputs.
use super::{
    probe::ProbeMethod,
    scan::choose::{Demand, covering},
};
use crate::{LogicalOperator, ScalarProbe, Statistics};
use query::{ColumnRef, Comparison, Expr, Predicate, TargetEntry};
use sql_types::Oid;

pub mod pair;

#[derive(Default)]
pub struct ApplyPlan {
    pub pair: Option<Box<pair::PairProbe>>,
    pub semi_build: Option<bool>,
    pub computed: Option<Computed>,
    pub membership: Option<Membership>,
    pub nested: bool,
    pub existence: Option<Existence>,
}

pub struct Computed {
    pub hash: bool,
    /// Stable scalar probe identity and the index chosen for a CASE test.
    pub tests: Vec<(usize, Oid)>,
}
pub enum Membership {
    Indexed,
    Values,
}

pub enum Existence {
    Indexed {
        outer: Option<Restriction>,
        inner: Option<Lookup>,
    },
    Partitioned(Vec<(usize, ProbeBuild)>),
}
pub enum ProbeBuild {
    Rescan,
    HashInner,
}
#[derive(Clone, Copy)]
pub struct Restriction {
    pub index: Oid,
    pub value: i64,
    pub bitmap: bool,
}
#[derive(Clone, Copy)]
pub struct Lookup {
    pub index: Oid,
    pub point: bool,
}

pub(crate) fn select<C: Statistics>(
    catalog: &mut C,
    node: &LogicalOperator<'_>,
    demand: Demand<'_>,
) -> Result<Option<ApplyPlan>, C::Error> {
    use LogicalOperator::*;
    let (input, columns, plain) = match node {
        Project { input, columns, .. } | Window { input, columns, .. } => (input, columns, true),
        Aggregate {
            input,
            columns,
            keys,
            having,
            sets,
            ..
        } => (
            input,
            columns,
            keys.is_empty() && having.is_empty() && sets.is_empty(),
        ),
        _ => return Ok(None),
    };
    let ScalarApply { outer, probes, .. } = input.as_ref() else {
        return Ok(None);
    };
    let (outer, filters) = match outer.as_ref() {
        Filter { input, predicates } => (input.as_ref(), predicates.as_slice()),
        outer => (outer, &[][..]),
    };
    let methods = catalog.join_methods();
    if demand.correlated {
        let membership = if matches!(filters, [Predicate::Truth(Expr::Subquery { .. })])
            && columns
                .iter()
                .all(|t| matches!(t.expression, Expr::Column(_)))
        {
            match probes.as_slice() {
                [(_, ScalarProbe::RowTest { input, .. })] => {
                    let mut node = input.as_ref();
                    while let Project { input, .. } | Filter { input, .. } | Inline { input, .. } =
                        node
                    {
                        node = input
                    }
                    match node {
                        Set { values: true, .. } | Values { .. } if methods.hash => {
                            Some(Membership::Values)
                        }
                        _ if methods.nested_loop => Some(Membership::Indexed),
                        _ => None,
                    }
                }
                _ => None,
            }
        } else {
            None
        };
        return Ok(Some(ApplyPlan {
            membership,
            ..Default::default()
        }));
    }
    let nested = methods.nested_loop
        && matches!(outer, Scan { lock: None, .. })
        && matches!(filters, [Predicate::Exists { negated: false, .. }])
        && matches!(probes.as_slice(),[(_,ScalarProbe::Rows(row))] if !row.independent);
    let semi_build = if !demand.startup && catalog.join_methods().hash && probes.len() == 1 {
        build_left(catalog, outer)?
    } else {
        None
    };
    let computed = if probes.len() > 1
        && matches!(
            filters,
            [Predicate::Truth(Expr::Call {
                function: query::Function::ArrayMember,
                ..
            })]
        )
        && columns
            .iter()
            .all(|target| matches!(target.expression, Expr::Column(_)))
    {
        compute(outer, probes, catalog, filters)?
    } else {
        None
    };
    let projection = (plain && demand.order.is_empty()).then_some(columns.as_slice());
    let existence = estimate(outer, filters, probes, catalog, projection)?;
    let pair = if plain && demand.order.is_empty() && demand.distinct.is_none() {
        pair::choose(catalog, outer, filters, probes, columns)?.map(Box::new)
    } else {
        None
    };
    Ok(Some(ApplyPlan {
        pair,
        semi_build,
        computed,
        nested,
        membership: None,
        existence,
    }))
}

fn required(
    projection: &[TargetEntry<'_>],
    filters: &[Predicate],
    column: u64,
    probe: usize,
) -> Option<Vec<u64>> {
    let mut required = std::collections::BTreeSet::from([column]);
    for target in projection {
        if !covering::supported(&target.expression) {
            return None;
        }
        target.expression.read_columns(&mut required);
    }
    for predicate in filters {
        if predicate.any_child(|expr| !covering::supported_with_probe(expr, Some(probe))) {
            return None;
        }
        predicate.for_each_child(|expr| expr.read_columns(&mut required));
    }
    Some(required.into_iter().collect())
}

fn estimate<C: Statistics>(
    outer: &LogicalOperator<'_>,
    filters: &[Predicate],
    probes: &[(usize, ScalarProbe<'_>)],
    catalog: &mut C,
    projection: Option<&[TargetEntry<'_>]>,
) -> Result<Option<Existence>, C::Error> {
    let LogicalOperator::Scan {
        table: lhs,
        lock: None,
        ..
    } = outer
    else {
        return Ok(None);
    };
    let [(id, ScalarProbe::Rows(probe))] = probes else {
        return Ok(None);
    };
    let LogicalOperator::Scan {
        table: rhs,
        lock: None,
        ..
    } = &probe.input
    else {
        return Ok(None);
    };
    if !matches!(
        probe.strategy.as_ref().map(|strategy| &strategy.method),
        Some(ProbeMethod::Exists)
    ) || !catalog.index_scans_enabled()
        || [lhs, rhs]
            .iter()
            .any(|t| t.index_hints.is_some() || t.sampling.is_some())
        || !filters.iter().any(|p| {
            matches!(
                p,
                Predicate::Logical {
                    operator: query::LogicalOperator::Or,
                    ..
                }
            )
        })
    {
        return Ok(None);
    }
    let [Predicate::Compare { left, right, .. }] = probe.predicates.as_slice() else {
        return Ok(None);
    };
    let Some(key) = [left, right].into_iter().find_map(|expr| match expr {
        Expr::Column(ColumnRef::Column(v)) => v.catalog_id().map(|id| id.0),
        _ => None,
    }) else {
        return Ok(None);
    };
    let Some(correlation) = [left, right].into_iter().find_map(|expr| match expr {
        Expr::OuterColumn {
            levels: 1,
            value: ColumnRef::Column(v),
        } => v.catalog_id().map(|id| id.0),
        _ => None,
    }) else {
        return Ok(None);
    };
    let (Some(left), Some(right)) = (catalog.estimated_rows(lhs)?, catalog.estimated_rows(rhs)?)
    else {
        return Ok(None);
    };
    let mut calls = f64::from(left);
    let mut bitmap = None;
    use super::cost::{heap_pages, index_pages_cost};
    for p in filters {
        let Predicate::Compare {
            left: Expr::Column(ColumnRef::Column(v)),
            operator,
            right: Expr::SignedInteger { value, .. },
            ..
        } = p
        else {
            continue;
        };
        if !v.column_type.sql_type.is_signed_integer()
            || crate::access::key_comparison(*operator) != Some(Comparison::Eq)
        {
            continue;
        }
        let Some(id) = v.catalog_id() else { continue };
        let Some(groups) = catalog.estimated_groups(lhs, id.0)? else {
            continue;
        };
        calls = (calls / f64::from(groups).max(1.)).max(1.);
        if 4. * (1. + calls) < heap_pages(f64::from(left), catalog.estimated_payload(lhs)?) {
            bitmap = Some((id.0, *value));
        }
        break;
    }
    let rows = f64::from(right);
    let heap = heap_pages(rows, catalog.estimated_payload(rhs)?);
    let covering = index_pages_cost(rows, 8);
    let build = heap.min(covering) + rows * 0.0125;
    let point = calls * (4. + 0.0025 * rows.max(1.).log2()) < build;

    let outer = if let Some((column, value)) = bitmap {
        catalog.prepare_access(lhs, &[])?;
        let cover = if let Some(keys) =
            projection.and_then(|outputs| required(outputs, filters, correlation, *id))
        {
            catalog
                .ordered_access(lhs, &[column], &keys, true)?
                .filter(|path| !path.fetch_heap && path.positions == [0])
        } else {
            None
        };
        match cover {
            Some(path) => Some(Restriction {
                index: path.index,
                value,
                bitmap: false,
            }),
            None => catalog
                .bitmap_access(lhs, column)?
                .map(|index| Restriction {
                    index,
                    value,
                    bitmap: true,
                }),
        }
    } else {
        None
    };
    let inner = if point || covering < heap {
        catalog.prepare_access(rhs, &[])?;
        catalog
            .ordered_access(rhs, &[key], &[key], true)?
            .filter(|path| !path.fetch_heap && path.positions == [0])
            .map(|path| Lookup {
                index: path.index,
                point,
            })
    } else {
        None
    };
    if outer.is_some() || inner.is_some() {
        return Ok(Some(Existence::Indexed { outer, inner }));
    }
    // Each partition builds its own set of matching keys. With at most one
    // call the local build cannot amortize the cost of scanning the input.
    catalog.prepare_access(lhs, &[])?;
    catalog.prepare_access(rhs, &[])?;
    let leaves = catalog.probe_leaves(lhs, rhs)?;
    if leaves.len() < 2 {
        return Ok(None);
    }
    Ok(Some(Existence::Partitioned(
        leaves
            .into_iter()
            .map(|(position, rows)| {
                let build = if rows <= 1. {
                    ProbeBuild::Rescan
                } else {
                    ProbeBuild::HashInner
                };
                (position, build)
            })
            .collect(),
    )))
}

fn build_left<C: Statistics>(
    catalog: &C,
    outer: &LogicalOperator<'_>,
) -> Result<Option<bool>, C::Error> {
    let LogicalOperator::Join {
        left,
        right,
        kind: query::JoinKind::Inner,
        ..
    } = outer
    else {
        return Ok(None);
    };
    let (
        LogicalOperator::Scan {
            table: a,
            lock: None,
            ..
        },
        LogicalOperator::Scan {
            table: b,
            lock: None,
            ..
        },
    ) = (left.as_ref(), right.as_ref())
    else {
        return Ok(None);
    };
    let left = catalog.estimated_rows(a)?;
    let right = catalog.estimated_rows(b)?;
    Ok(Some(matches!((left,right),(Some(l),Some(r)) if l<=r)))
}

fn compute<C: Statistics>(
    outer: &LogicalOperator<'_>,
    probes: &[(usize, ScalarProbe<'_>)],
    catalog: &mut C,
    filters: &[Predicate],
) -> Result<Option<Computed>, C::Error> {
    let LogicalOperator::Scan {
        lock: None, table, ..
    } = outer
    else {
        return Ok(None);
    };
    let Some((_, ScalarProbe::Rows(last))) = probes.last() else {
        return Ok(None);
    };
    if !last.independent || last.kind != query::SubqueryKind::Array {
        return Ok(None);
    }
    let LogicalOperator::Scan {
        lock: None,
        table: rhs,
        ..
    } = &last.input
    else {
        return Ok(None);
    };
    let methods = catalog.join_methods();
    let left = catalog.estimated_rows(table)?.unwrap_or(1000.0);
    let right = catalog.estimated_rows(rhs)?.unwrap_or(1000.0);
    // For repeated keys a semi join stops after the first matching row.
    // Estimate sqrt(N) probes before a hit without column statistics.
    let hash = methods.hash && (!methods.nested_loop || left * right.sqrt() >= right);
    let mut tests = vec![];
    if let [Predicate::Truth(Expr::Call { operands, .. })] = filters {
        if let [Expr::Subquery { index, .. }, key @ Expr::Case(case)] = operands.as_ref() {
            if *index == probes.last().unwrap().0 && case.operand.is_none() {
                for [when, _] in &case.arms {
                    let Some(id) = membership(when) else { continue };
                    if occurrences(key, id) != 1 {
                        continue;
                    }
                    let Some((_, ScalarProbe::Rows(probe))) = probes.iter().find(|(i, _)| *i == id)
                    else {
                        continue;
                    };
                    if !probe.independent
                        || !probe.predicates.is_empty()
                        || !probe.order.is_empty()
                        || probe.limit.count.is_some()
                        || probe.limit.offset != 0
                        || probe.distinct
                        || !probe.children.is_empty()
                    {
                        continue;
                    }
                    let LogicalOperator::Scan {
                        table, lock: None, ..
                    } = &probe.input
                    else {
                        continue;
                    };
                    let Expr::Column(ColumnRef::Column(v)) = &probe.target.expression else {
                        continue;
                    };
                    let Some(column) = v.catalog_id() else {
                        continue;
                    };
                    // CASE WHEN treats FALSE and UNKNOWN identically here.
                    catalog.prepare_access(table, &[])?;
                    if let Some(index) = catalog.positive_access(table, column.0)? {
                        tests.push((id, index));
                    }
                }
            }
        }
    }
    Ok(Some(Computed { hash, tests }))
}

fn membership(condition: &Expr) -> Option<usize> {
    let expr = match condition {
        Expr::Predicate(p) => match p.as_ref() {
            Predicate::Truth(value) => value,
            _ => return None,
        },
        expr => expr,
    };
    let Expr::Call {
        function: query::Function::ArrayMember,
        operands,
        ..
    } = expr
    else {
        return None;
    };
    let [Expr::Subquery { index, .. }, _] = operands.as_ref() else {
        return None;
    };
    Some(*index)
}
fn occurrences(key: &Expr, id: usize) -> usize {
    let mut count = usize::from(matches!(key,Expr::Subquery{index,..} if *index==id));
    key.for_each_child(|child| count += occurrences(child, id));
    count
}
