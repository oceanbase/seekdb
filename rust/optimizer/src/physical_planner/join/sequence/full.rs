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

//! If COALESCE(l, r) is constrained to a single non-null value and
//! l = r is the only FULL JOIN condition, both inputs can be restricted
//! independently. This relies on each key becoming NULL when its entire
//! input is absent. In particular COALESCE inside a key is unsafe unless
//! it represents an already merged column.
use crate::{LogicalOperator, Statistics, access};
use query::{ColumnRef, Comparison, Expr, Function, JoinKind, Predicate};
use sql_types::Oid;

#[derive(Clone)]
pub struct Step {
    pub left: Option<Predicate>,
    pub right: Predicate,
    pub full: bool,
    pub gate: Option<Predicate>,
    pub outer: Option<(Oid, values::ScalarValue)>,
    pub inner: Option<(Oid, values::ScalarValue)>,
}

fn strict(e: &Expr) -> bool {
    match e {
        Expr::Column(_) => true,
        Expr::Call {
            function, operands, ..
        } => match function {
            Function::Procedure(p)
                if p.null_behavior == sql_types::postgres::routines::NullBehavior::Strict =>
            {
                operands.iter().any(strict)
            }
            Function::ArraySubscript(_)
            | Function::ArrayElement
            | Function::Cast
            | Function::Field(_) => operands.first().is_some_and(strict),
            _ => false,
        },
        _ => false,
    }
}

fn same(a: &Expr, b: &Expr) -> bool {
    fn clear(e: &mut Expr) {
        match e {
            Expr::Column(ColumnRef::Column(v)) => v.column_type.nullable = false,
            Expr::Call { nullable, .. } | Expr::Coalesce { nullable, .. } => *nullable = false,
            _ => {}
        }
        e.for_each_child_mut(clear);
    }
    if a == b {
        return true;
    }
    let (mut a, mut b) = (a.clone(), b.clone());
    clear(&mut a);
    clear(&mut b);
    a == b
}

fn local(e: &Expr, range: usize, right: bool) -> bool {
    match e {
        Expr::Column(ColumnRef::Column(v)) => {
            if right {
                v.relation.0 == range
            } else {
                v.relation.0 < range
            }
        }
        Expr::Column(_)
        | Expr::Subquery { .. }
        | Expr::Call {
            function: Function::WholeRow(..),
            ..
        } => false,
        _ => !e.any_child(|c| !local(c, range, right)),
    }
}

fn leaf(n: &LogicalOperator<'_>) -> bool {
    matches!(
        n,
        LogicalOperator::Scan { lock: None, .. }
            | LogicalOperator::Inline { lateral: false, .. }
            | LogicalOperator::Values { .. }
    )
}

fn request(node: &LogicalOperator<'_>, filters: &[Predicate]) -> Option<Vec<Option<Step>>> {
    let [
        filter @ Predicate::Compare {
            left: expr,
            right: value,
            operator,
            ..
        },
    ] = filters
    else {
        return None;
    };
    if access::key_comparison(*operator) != Some(Comparison::Eq)
        || !matches!(expr, Expr::Coalesce { .. })
        || !matches!(value, Expr::SignedInteger { .. })
        || !expr.sql_type()?.is_signed_integer()
    {
        return None;
    }
    let mut inputs = Vec::new();
    let mut first = node;
    while let LogicalOperator::Join {
        left,
        right,
        kind,
        conditions,
        on_probes,
        lock: None,
        ..
    } = first
    {
        if !leaf(right) {
            return None;
        }
        inputs.push((*kind, conditions, on_probes.as_slice()));
        first = left;
    }
    if !leaf(first) || inputs.first()?.0 != JoinKind::Full {
        return None;
    }
    let restriction = |key: &Expr| {
        let mut p = filter.clone();
        if let Predicate::Compare { left, .. } = &mut p {
            *left = key.clone();
        }
        p
    };
    let mut steps = Vec::new();
    let mut key = expr;
    let mut done = false;
    for (i, (kind, conditions, probes)) in inputs.iter().enumerate() {
        if done {
            steps.push(None);
            continue;
        }
        let range = inputs.len() - i;
        let (p, gate) = match (conditions.as_slice(), *probes) {
            ([p], []) => (p, None),
            ([a, b], [(id, crate::ScalarProbe::Rows(probe))])
                if *kind == JoinKind::Inner
                    && range == 1
                    && probe.independent
                    && matches!(probe.input, LogicalOperator::OneRow) =>
            {
                // l = scalar and l = constant imply scalar = constant. Put
                // the guard on this inner join only, below null extension.
                let guard = |p: &Predicate| {
                    let Predicate::Compare {
                        left,
                        right,
                        operator,
                        ..
                    } = p
                    else {
                        return None;
                    };
                    if access::key_comparison(*operator) != Some(Comparison::Eq) {
                        return None;
                    }
                    let (col, scalar) = if matches!(right, Expr::Subquery { .. }) {
                        (left, right)
                    } else {
                        (right, left)
                    };
                    if !same(key, col)
                        || !matches!(scalar,Expr::Subquery{index,width:1,kind:query::SubqueryKind::Scalar,..} if index==id)
                        || scalar.sql_type()? != key.sql_type()?
                    {
                        return None;
                    }
                    Some(restriction(scalar))
                };
                if let Some(g) = guard(a) {
                    (b, Some(g))
                } else {
                    (a, Some(guard(b)?))
                }
            }
            _ => return None,
        };
        let p @ Predicate::Compare {
            left: a,
            right: b,
            operator,
            ..
        } = p
        else {
            return None;
        };
        if !p.is_immutable()
            || p.any_child(Expr::references_outer)
            || access::key_comparison(*operator) != Some(Comparison::Eq)
            || a.sql_type()? != expr.sql_type()?
            || b.sql_type()? != expr.sql_type()?
        {
            return None;
        }
        let (l, r) = if local(a, range, true) {
            (b, a)
        } else {
            (a, b)
        };
        if !local(l, range, false) || !local(r, range, true) || !strict(r) {
            return None;
        }
        let full = *kind == JoinKind::Full;
        if full {
            let Expr::Coalesce { operands, .. } = key else {
                return None;
            };
            let [x, y] = operands.as_ref() else {
                return None;
            };
            if !(same(x, l) && same(y, r) || same(y, l) && same(x, r)) {
                return None;
            }
        } else if *kind != JoinKind::Inner || !same(key, l) && !same(key, r) {
            return None;
        }
        let descend = matches!(inputs.get(i + 1), Some((JoinKind::Inner, ..)))
            || matches!(l, Expr::Coalesce { .. })
                && matches!(inputs.get(i + 1), Some((JoinKind::Full, ..)));
        if !strict(l)
            && !(descend
                && matches!(l, Expr::Coalesce { .. })
                && matches!(inputs.get(i + 1), Some((JoinKind::Full, ..))))
        {
            return None;
        }
        steps.push(Some(Step {
            outer: None,
            inner: None,
            left: (!descend).then(|| restriction(l)),
            right: restriction(r),
            full,
            gate,
        }));
        key = l;
        done = !descend;
    }
    done.then_some(steps)
}

fn seek<C: Statistics>(
    catalog: &mut C,
    node: &LogicalOperator<'_>,
    test: &Predicate,
) -> Result<Option<(Oid, values::ScalarValue)>, C::Error> {
    let LogicalOperator::Scan { table, .. } = node else {
        return Ok(None);
    };
    let Predicate::Compare {
        left: Expr::Column(ColumnRef::Column(v)),
        ..
    } = test
    else {
        return Ok(None);
    };
    let Some(column) = v.catalog_id() else {
        return Ok(None);
    };
    let keys = access::search_keys(std::slice::from_ref(test));
    let Some(value) = access::equality_key(&keys, column.0) else {
        return Ok(None);
    };
    catalog.prepare_access(table, &[])?;
    Ok(catalog
        .strict_lookup(table, column.0)?
        .map(|index| (index, value)))
}

/// Steps follow the spine from root to driver, including untouched levels.
pub(super) fn select<C: Statistics>(
    catalog: &mut C,
    mut node: &LogicalOperator<'_>,
    filters: &[Predicate],
) -> Result<Option<Vec<Option<Step>>>, C::Error> {
    let Some(mut steps) = request(node, filters) else {
        return Ok(None);
    };
    if catalog.index_scans_enabled() {
        for step in &mut steps {
            let LogicalOperator::Join { left, right, .. } = node else {
                return Err(crate::Unsupported.into());
            };
            if let Some(step) = step {
                if let Some(test) = &step.left {
                    step.outer = seek(catalog, left, test)?;
                }
                step.inner = seek(catalog, right, &step.right)?;
            }
            node = left;
        }
    }
    Ok(Some(steps))
}
