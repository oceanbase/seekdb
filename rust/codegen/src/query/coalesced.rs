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
use super::{access, Input, Lowering, PlanCatalog};
use executor::plan::{
    IndexSearch, Inner, PhysicalNode as Node, PhysicalPlan, Projection, ProjectionItem, ScanAccess,
};
use query::{ColumnRef, Comparison, Expr, Predicate};
use scalar::InputSlot;

pub(super) fn computed<T, I>(n: &Node<T, I>) -> bool {
    matches!(n,Node::Projection{input,expressions:Projection::Expressions{items,..}} if matches!(**input,Node::Scan{..}) && items.iter().any(|i|matches!(i,ProjectionItem::Compute{..})))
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
    let mut lower = Lowering::correlated(&[], slots);
    let mut inputs = Vec::new();
    for arg in args.iter() {
        if !matches!(arg,Expr::Column(ColumnRef::Column(v)) if v.relation.0<slots.len() && v.column_type.sql_type.is_signed_integer())
        {
            return None;
        }
        inputs.push(lower.expression(arg).ok()?.input_slot()?);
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
    let mut columns = Vec::new();
    inner.append_columns(&mut columns)?;
    let plan = PhysicalPlan {
        root: Node::OneRow,
        output: sql_types::RowLayout::new(columns),
    };
    let Inner::Table(table) = std::mem::replace(&mut inner.source, Inner::Query(Box::new(plan)))
    else {
        unreachable!()
    };
    let Inner::Query(plan) = &mut inner.source else {
        unreachable!()
    };
    plan.root = Node::Scan {
        table,
        access: ScanAccess::Secondary {
            index: path.storage,
            key: IndexSearch::OuterCoalesce(inputs),
        },
    };
    Ok(true)
}
