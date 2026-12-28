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

//! Cost and reorder independent, filtered inputs only after authorization.
//! A security barrier always keeps its own projection and filter scope.
use super::Statistics;
use crate::LogicalOperator;
use query::{ColumnRef, Expr, Function, Predicate, RelationIndex, RelationRef, TargetEntry, Var};
use sql_types::postgres::{routines::Volatility, Comparison};
use sql_types::Oid;

struct Input {
    relation: Oid,
    view: bool,
    key: Expr,
    filters: Vec<Predicate>,
    barrier: bool,
    rows: f64,
    base_rows: f64,
}

struct Base<'a, 'sql> {
    table: &'a RelationRef<'sql>,
    view: Option<Oid>,
    columns: Option<&'a [TargetEntry<'sql>]>,
    filters: &'a [Predicate],
}

fn base<'a, 'sql>(node: &'a LogicalOperator<'sql>, slot: usize) -> Option<Base<'a, 'sql>> {
    let (node, view, columns, filters, slot) = match node {
        LogicalOperator::Inline {
            view: Some(oid),
            lateral: false,
            row_presence: false,
            input,
            ..
        } => {
            let LogicalOperator::Project { input, columns, .. } = input.as_ref() else {
                return None;
            };
            if !super::plain_projection(columns, 1) {
                return None;
            }
            let (node, filters) = match input.as_ref() {
                LogicalOperator::Filter { input, predicates } => {
                    (input.as_ref(), predicates.as_slice())
                }
                node => (node, &[][..]),
            };
            (node, Some(*oid), Some(columns.as_slice()), filters, 0)
        }
        _ => (node, None, None, &[][..], slot),
    };
    let LogicalOperator::Scan {
        table,
        relation,
        lock: None, ..
    } = node
    else {
        return None;
    };
    (relation.0 == slot
        && table.sampling.is_none()
        && table.snapshot.is_none()
        && table.index_hints.is_none()
        && table.partitions.is_none()
        && !table.only)
        .then_some(Base {
            table,
            view,
            columns,
            filters,
        })
}

fn column(mut var: Var, view: Option<&[TargetEntry<'_>]>, relation: usize) -> Option<Expr> {
    if let Some(view) = view {
        let slot = var.catalog_id()?.0.checked_sub(1)?;
        let Expr::Column(ColumnRef::Column(base)) = &view.get(slot as usize)?.expression else {
            return None;
        };
        var = base.clone();
    }
    var.relation = RelationIndex(relation);
    Some(Expr::Column(ColumnRef::Column(var)))
}

fn restriction<'a>(resolver: &impl Statistics, p: &'a Predicate) -> Option<(Oid, &'a Expr, i64)> {
    let Predicate::Truth(Expr::Call {
        function: Function::Sql {
            operator: Some(op), ..
        },
        operands,
        ..
    }) = p
    else {
        return None;
    };
    let [expression, bound] = operands.as_ref() else {
        return None;
    };
    if let Predicate::Truth(test) = p {
        if test.exceeds_volatility(Volatility::Immutable)
            || test.references_outer()
            || test.uses_parameter()
        {
            return None;
        }
    }
    Some((*op, expression, resolver.constant_integer(bound)?))
}

fn estimate<C: Statistics>(
    resolver: &C,
    entry: &LogicalOperator<'_>,
    key: Var,
    filters: &[Predicate],
) -> Result<Option<Input>, C::Error> {
    let Some(Base {
        table: base,
        view: via,
        columns: scope,
        filters: local,
    }) = base(entry, key.relation.0)
    else {
        return Ok(None);
    };
    let barrier = via
        .map(|oid| resolver.security_barrier(oid))
        .transpose()?
        .unwrap_or(false);
    let Some(base_rows) = resolver.analyzed_rows(base)?.map(f64::from) else {
        return Ok(None);
    };
    let mut rows = base_rows;
    if rows < 1.0 {
        return Ok(None);
    }
    let mut local = local.to_vec();
    let mut above = 0;
    for filter in filters {
        if matches!(filter, Predicate::Compare { .. }) {
            continue;
        }
        let mut term = filter.clone();
        let mut sides = [false; 2];
        let mut resolved = true;
        term.substitute_columns(&mut |var, _| {
            let Some(side) = sides.get_mut(var.relation.0) else {
                resolved = false;
                return None;
            };
            *side = true;
            let result = column(var, scope, 0);
            resolved &= result.is_some();
            result
        });
        // A constant restriction cannot be assigned to either view. It
        // must survive even when the inner view is pulled up.
        if !sides[0] && !sides[1] {
            return Ok(None);
        }
        if !sides[key.relation.0] {
            continue;
        }
        if !resolved || sides.iter().all(|side| *side) {
            return Ok(None);
        }
        if barrier {
            above += 1;
        } else {
            local.push(term);
        }
    }
    for term in &local {
        let Some((op, expr, bound)) = restriction(resolver, term) else {
            return Ok(None);
        };
        rows *= resolver
            .scalar_selectivity(base, via, op, expr, bound)?
            .unwrap_or(1.0 / 3.0);
    }
    for _ in 0..above {
        rows *= 1.0 / 3.0;
    }
    let Some(key) = column(key, scope, 0) else {
        return Ok(None);
    };
    Ok(Some(Input {
        relation: base.id,
        key,
        filters: local,
        barrier,
        view: via.is_some(),
        rows: rows.max(1.0),
        base_rows,
    }))
}

pub(super) fn reorder<'sql, C: Statistics>(
    resolver: &C,
    left: &mut LogicalOperator<'sql>,
    right: &mut LogicalOperator<'sql>,
    projection: &mut [TargetEntry<'sql>],
    filters: &mut Vec<Predicate>,
) -> Result<(), C::Error> {
    let mut equality = None;
    for term in filters.iter() {
        match term {
            Predicate::Compare {
                operator,
                left: Expr::Column(ColumnRef::Column(a)),
                right: Expr::Column(ColumnRef::Column(b)),
                ..
            } if operator.operation() == Some(Comparison::Eq)
                && a.relation != b.relation
                && a.relation.0 < 2
                && b.relation.0 < 2
                && a.column_type.sql_type.is_signed_integer()
                && equality.is_none() =>
            {
                equality = Some(if a.relation.0 == 0 { (a, b) } else { (b, a) });
            }
            _ if restriction(resolver, term).is_some() => {}
            _ => return Ok(()),
        }
    }
    let Some((a, b)) = equality else {
        return Ok(());
    };
    if filters.len() == 1 && !matches!(left, LogicalOperator::Inline { view: Some(_), .. }) {
        return Ok(());
    }
    let Some(mut outer) = estimate(resolver, left, a.clone(), filters)? else {
        return Ok(());
    };
    let Some(mut inner) = estimate(resolver, right, b.clone(), filters)? else {
        return Ok(());
    };
    if outer.barrier != inner.barrier
        || outer.view != inner.view
        || outer.filters.is_empty() && inner.filters.is_empty()
    {
        return Ok(());
    }
    let indexed = |input: &Input| -> Result<bool, C::Error> {
        let Expr::Column(ColumnRef::Column(var)) = &input.key else {
            return Ok(false);
        };
        resolver.has_probe_index(input.relation, var)
    };
    let swapped = if outer.barrier {
        inner.rows < outer.rows
    } else {
        inner.rows * 8.0 < inner.rows + outer.base_rows && indexed(&outer)?
    };
    if swapped {
        std::mem::swap(&mut outer, &mut inner);
        std::mem::swap(left, right);
        if let LogicalOperator::Scan { relation, .. } = left {
            relation.0 = 0;
        }
        if let LogicalOperator::Scan { relation, .. } = right {
            relation.0 = 1;
        }
        let mut flip = |var: Var, _| {
            let slot = 1 - var.relation.0;
            column(var, None, slot)
        };
        for target in projection.iter_mut() {
            target.expression.substitute_columns(&mut flip);
        }
        for p in filters.iter_mut() {
            p.substitute_columns(&mut flip);
        }
    }
    if inner.view && !inner.barrier {
        let (outer_input, _) = view_input(left);
        if let LogicalOperator::Filter { predicates, .. } = outer_input {
            *predicates = outer.filters;
        } else if !outer.filters.is_empty() {
            *outer_input = LogicalOperator::Filter {
                input: Box::new(std::mem::replace(outer_input, LogicalOperator::OneRow)),
                predicates: outer.filters,
            };
        }
        let (inner_input, columns) = view_input(right);
        let mut pull_up = |var: Var, _| {
            (var.relation.0 == 1)
                .then(|| column(var, Some(columns), 1))
                .flatten()
        };
        for target in projection.iter_mut() {
            target.expression.substitute_columns(&mut pull_up);
        }
        filters.retain(|p| matches!(p, Predicate::Compare { .. }));
        for p in filters.iter_mut() {
            p.substitute_columns(&mut pull_up);
        }
        filters.extend(inner.filters.into_iter().map(|mut p| {
            p.substitute_columns(&mut |var, _| column(var, None, 1));
            p
        }));
        let scan = match inner_input {
            LogicalOperator::Filter { input, .. } => input.as_mut(),
            node => node,
        };
        let LogicalOperator::Scan { relation, .. } = scan else {
            unreachable!()
        };
        relation.0 = 1;
        *right = std::mem::replace(scan, LogicalOperator::OneRow);
    }
    Ok(())
}

/// Only called for simple, non-barrier views verified by base().
fn view_input<'a, 'sql>(
    view: &'a mut LogicalOperator<'sql>,
) -> (&'a mut LogicalOperator<'sql>, &'a [TargetEntry<'sql>]) {
    let LogicalOperator::Inline { input, .. } = view else {
        unreachable!()
    };
    let LogicalOperator::Project { input, columns, .. } = input.as_mut() else {
        unreachable!()
    };
    (input, columns)
}
