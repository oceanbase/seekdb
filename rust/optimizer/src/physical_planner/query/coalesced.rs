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

//! Parameterize equality scans with the surviving side of a FULL USING
//! column. Keep the original qualification for recheck after the fetch.
use physical_plan::OperatorKind;
use super::{access, Input, PhysicalExprBuilder, PlanCatalog};
use physical_plan::{
    IndexSearch, Inner, Operator as Node, PhysicalPlan, Projection, ProjectionItem, ScanAccess,
};
use query::{ColumnRef, Comparison, Expr, Predicate};
use physical_expr::InputSlot;

pub(super) fn computed<T, I>(n: &Node<T, I>) -> bool {
    matches!(n,Node { kind: OperatorKind::Projection{input,expressions:Projection::Expressions{items,..}}, .. } if matches!(**input,Node { kind: OperatorKind::Scan{..}, .. }) && items.iter().any(|i|matches!(i,ProjectionItem::Compute{..})))
}

fn parameter(slots: &[Vec<u64>], conditions: &[Predicate]) -> Option<(u64, Vec<InputSlot>)> {
    let [Predicate::Compare {
        left,
        right,
        operator,
        ..
    }] = conditions
    else {
        return None;
    };
    if access::key_comparison(*operator) != Some(Comparison::Eq) {
        return None;
    }
    let (var, args) = match (left, right) {
        (Expr::Column(ColumnRef::Column(v)), Expr::Coalesce { operands, .. })
        | (Expr::Coalesce { operands, .. }, Expr::Column(ColumnRef::Column(v))) => (v, operands),
        _ => return None,
    };
    if var.relation.0 != slots.len() || !var.column_type.sql_type.is_signed_integer() {
        return None;
    }
    let mut bindings = PhysicalExprBuilder::correlated(&[], slots);
    let mut inputs = Vec::new();
    for arg in args.iter() {
        if !matches!(arg,Expr::Column(ColumnRef::Column(v)) if v.relation.0<slots.len() && v.column_type.sql_type.is_signed_integer())
        {
            return None;
        }
        inputs.push(bindings.expression(arg).ok()?.input_slot()?);
    }
    Some((var.catalog_id()?.0, inputs))
}

pub(super) fn probe<C: PlanCatalog>(
    catalog: &C,
    slots: &[Vec<u64>],
    inner: &mut Input<C::Table, C::Index>,
    conditions: &[Predicate],
) -> Result<bool, C::Error> {
    let Inner::Table(table) = &inner.source else {
        return Ok(false);
    };
    let Some((id, inputs)) = parameter(slots, conditions) else {
        return Ok(false);
    };
    let Some(path) = catalog
        .covering_index(table, &[id], &[id])?
        .filter(|p| p.positions == [0])
    else {
        return Ok(false);
    };
    indexed::<C>(inner, path.storage, IndexSearch::OuterCoalesce(inputs))
}

// If the preserved key is fixed by a restriction on its own input, the
// nullable side can open the same point scan independently of the caller.
pub(super) fn constant(filters: &[Predicate], on: &[Predicate]) -> Option<IndexSearch> {
    let [p] = on else { return None };
    let (key, _) = access::join_equality(p, query::RelationIndex(1))?;
    let [Predicate::Compare {
        left: Expr::Column(ColumnRef::Column(v)),
        right: Expr::SignedInteger { .. },
        ..
    }] = filters
    else {
        return None;
    };
    if key.relation != v.relation
        || !v.column_type.sql_type.is_signed_integer()
        || key.catalog_id()? != v.catalog_id()?
    {
        return None;
    }
    access::index_search_key(&access::search_keys(filters), v.catalog_id()?.0, false)
}

pub(super) fn indexed<C: PlanCatalog>(
    inner: &mut Input<C::Table, C::Index>,
    index: C::Index,
    key: IndexSearch,
) -> Result<bool, C::Error> {
    let mut columns = Vec::new();
    inner.append_columns(&mut columns)?;
    let plan = PhysicalPlan {
        root: Node::draft(OperatorKind::OneRow),
        output: sql_types::RowLayout::new(columns),
    };
    let Inner::Table(table) = std::mem::replace(&mut inner.source, Inner::Query(Box::new(plan)))
    else {
        unreachable!()
    };
    let Inner::Query(plan) = &mut inner.source else {
        unreachable!()
    };
    plan.root = Node::draft(OperatorKind::Scan {
        table,
        access: ScanAccess::Secondary { index, key },
    });
    Ok(true)
}

// A restriction on the completed left input can also supply a constant
// for a later equality scan. It cannot be pushed below the first LEFT
// JOIN: there COALESCE still needs to see the null-extended row.
pub(super) struct Inherited {
    outer: u64,
    member: u64,
    target: u64,
    value: values::ScalarValue,
}

pub(super) fn inherited(
    node: &crate::LogicalPlan<'_>,
    filters: &[Predicate],
) -> Option<Inherited> {
    use crate::LogicalPlan::Join;
    let Join {
        kind: query::JoinKind::Left,
        left,
        right,
        conditions,
        on_probes,
        lock: None,
    } = node
    else {
        return None;
    };
    let Join {
        kind: query::JoinKind::Left,
        left: a,
        right: b,
        conditions: first,
        on_probes: lower,
        lock: None,
    } = left.as_ref()
    else {
        return None;
    };
    if !on_probes.is_empty()
        || !lower.is_empty()
        || ![a, b, right].into_iter().all(|n| super::shape::logical_scan(n).is_some())
    {
        return None;
    }
    let [join] = first.as_slice() else {
        return None;
    };
    let (outer, member) = access::join_equality(join, query::RelationIndex(1))?;
    if outer.relation.0 != 0 || !outer.column_type.sql_type.is_signed_integer() {
        return None;
    }
    let [Predicate::Compare {
        left,
        right,
        operator,
        ..
    }] = conditions.as_slice()
    else {
        return None;
    };
    let (col, key) = if matches!(left, Expr::Column(_)) {
        (left, right)
    } else {
        (right, left)
    };
    let Expr::Column(ColumnRef::Column(c)) = col else {
        return None;
    };
    let Expr::Coalesce { operands, .. } = key else {
        return None;
    };
    if c.relation.0 != 2
        || !col.sql_type()?.is_signed_integer()
        || col.sql_type()? != key.sql_type()?
        || access::key_comparison(*operator) != Some(Comparison::Eq)
        || !operands
            .iter()
            .all(|e| matches!(e,Expr::Column(ColumnRef::Column(v)) if v.relation.0<2))
    {
        return None;
    }
    let [x, y] = filters else { return None };
    let (driver, eq) = if access::prefix_filter(x, 1) {
        (x, y)
    } else {
        (y, x)
    };
    if !matches!(driver,Predicate::Compare{left:Expr::Column(ColumnRef::Column(v)),right:Expr::SignedInteger{..},..} if v.relation.0==0 && v.column_type.sql_type.is_signed_integer())
    {
        return None;
    }
    let Predicate::Compare {
        left: e,
        right: Expr::SignedInteger { .. },
        operator,
        ..
    } = eq
    else {
        return None;
    };
    if key != e || access::key_comparison(*operator) != Some(Comparison::Eq) {
        return None;
    }
    let mut restriction = eq.clone();
    if let Predicate::Compare { left, .. } = &mut restriction {
        *left = col.clone();
    }
    let target = c.catalog_id()?.0;
    let IndexSearch::Point(value) =
        access::index_search_key(&access::search_keys(&[restriction]), target, false)?
    else {
        return None;
    };
    Some(Inherited {
        outer: outer.catalog_id()?.0,
        member,
        target,
        value,
    })
}

impl Inherited {
    pub(super) fn apply<C: PlanCatalog>(
        &self,
        catalog: &C,
        slots: &[Vec<u64>],
        inner: &mut Input<C::Table, C::Index>,
    ) -> Result<bool, C::Error> {
        let Inner::Table(table) = &inner.source else {
            return Ok(false);
        };
        match slots {
            [a] => {
                let Some(i) = a.iter().position(|id| *id == self.outer) else {
                    return Ok(false);
                };
                let Some(index) = catalog.bitmap_key(table, self.member, false)? else {
                    return Ok(false);
                };
                indexed::<C>(inner, index, IndexSearch::OuterBitmap(InputSlot(i)))
            }
            [_, _] => {
                if let Some(path) = catalog
                    .covering_index(table, &[self.target], &[self.target])?
                    .filter(|p| p.positions == [0])
                {
                    indexed::<C>(inner, path.storage, IndexSearch::Point(self.value.clone()))?;
                }
                Ok(false)
            }
            _ => Ok(false),
        }
    }
}
