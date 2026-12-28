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

//! Drive a RIGHT JOIN from its single preserved constant row. Push the
//! resulting restriction through the preserved spine only. Tests of a
//! nullable prefix stay on that completed prefix, above null extension.
use crate::{LogicalOperator, Statistics, access};
use query::{ColumnRef, Expr, JoinKind, Predicate, RelationIndex};

pub struct Singleton {
    pub restriction: Predicate,
    pub filter_prefix: bool,
    pub buffer_prefix: bool,
}

pub(crate) fn select<C: Statistics>(
    node: &LogicalOperator<'_>,
    catalog: &C,
) -> Result<Option<Singleton>, C::Error> {
    let Some(restriction) = request(node) else {
        return Ok(None);
    };
    let mut plan = Singleton {
        restriction,
        filter_prefix: false,
        buffer_prefix: false,
    };
    if let LogicalOperator::Join { left, .. } = node {
        if let LogicalOperator::Join {
            kind: JoinKind::Inner,
            left: prior_input,
            right,
            conditions,
            ..
        } = left.as_ref()
        {
            if let LogicalOperator::Scan {
                relation, table, ..
            } = right.as_ref()
            {
                if conditions
                    .iter()
                    .all(|p| !p.any_child(|e| !prior(e, relation.0)))
                {
                    plan.filter_prefix = true;
                    plan.buffer_prefix = prefix_rows(prior_input, catalog)?
                        .zip(catalog.estimated_rows(table)?)
                        .is_some_and(|(n, m)| n < m);
                }
            }
        }
    }
    Ok(Some(plan))
}

fn request(node: &LogicalOperator<'_>) -> Option<Predicate> {
    let LogicalOperator::Join {
        left,
        right,
        kind: JoinKind::Right,
        conditions,
        on_probes,
        lock: None,
        ..
    } = node
    else {
        return None;
    };
    let LogicalOperator::Inline {
        input,
        lateral: false,
        row_presence: false,
        ..
    } = right.as_ref()
    else {
        return None;
    };
    let LogicalOperator::Project { input, columns, .. } = input.as_ref() else {
        return None;
    };
    let [field] = columns.as_slice() else {
        return None;
    };
    if !matches!(**input, LogicalOperator::OneRow)
        || !matches!(field.expression, Expr::SignedInteger { .. })
        || !on_probes.is_empty()
    {
        return None;
    }
    let [p] = conditions.as_slice() else {
        return None;
    };
    let mut pred = p.clone();
    let Predicate::Compare {
        left: a,
        right: b,
        operator,
        ..
    } = &mut pred
    else {
        return None;
    };
    access::key_comparison(*operator)?;
    let mut spine = left.as_ref();
    let mut count = 1;
    while let LogicalOperator::Join {
        left,
        right,
        kind: JoinKind::Inner | JoinKind::Left,
        conditions,
        on_probes,
        lock: None,
        ..
    } = spine
    {
        if !on_probes.is_empty()
            || conditions.iter().any(|p| !p.is_immutable())
            || !matches!(
                right.as_ref(),
                LogicalOperator::Scan { lock: None, .. }
                    | LogicalOperator::Inline { lateral: false, .. }
            )
        {
            return None;
        }
        spine = left;
        count += 1;
    }
    if count < 3
        || !matches!(
            spine,
            LogicalOperator::Scan {
                relation: RelationIndex(0),
                lock: None,
                ..
            }
        )
    {
        return None;
    }
    let replaces = |e: &Expr| matches!(e,Expr::Column(ColumnRef::Column(v)) if v.relation.0==count && matches!(v.identity,query::ColumnIdentity::Output(query::OutputOrdinal(0))));
    let (slot, base) = if replaces(a) {
        (a, b)
    } else if replaces(b) {
        (b, a)
    } else {
        return None;
    };
    if !matches!(base,Expr::Column(ColumnRef::Column(v)) if v.relation.0==0)
        || slot.sql_type()? != field.expression.sql_type()?
    {
        return None;
    }
    *slot = field.expression.clone();
    Some(pred)
}

fn prior(e: &Expr, limit: usize) -> bool {
    match e {
        Expr::Column(ColumnRef::Column(v)) => v.relation.0 < limit,
        Expr::Predicate(p) => !p.any_child(|arg| !prior(arg, limit)),
        Expr::SignedInteger { .. } | Expr::Boolean(_) | Expr::Null => true,
        _ => false,
    }
}

// Cost a sequence of optional products after the leading inequality.
// The empty input of a constant-false join contributes one null row.
fn prefix_rows<C: Statistics>(
    mut node: &LogicalOperator<'_>,
    catalog: &C,
) -> Result<Option<f32>, C::Error> {
    let mut multiplier = 1.;
    while let LogicalOperator::Join {
        left,
        right,
        kind: JoinKind::Left,
        ..
    } = node
    {
        match right.as_ref() {
            LogicalOperator::Scan { table, .. } => {
                let Some(n) = catalog.estimated_rows(table)? else {
                    return Ok(None);
                };
                multiplier *= n.max(1.);
            }
            LogicalOperator::Inline { input, .. } if matches!(input.as_ref(),LogicalOperator::Project{input,..} if matches!(**input, LogicalOperator::OneRow)) =>
                {}
            _ => return Ok(None),
        }
        node = left;
    }
    let LogicalOperator::Scan { table, .. } = node else {
        return Ok(None);
    };
    Ok(catalog
        .estimated_rows(table)?
        .map(|n| (n / 3.).round_ties_even().max(1.) * multiplier))
}
