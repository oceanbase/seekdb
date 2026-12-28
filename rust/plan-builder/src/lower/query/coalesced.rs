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
use super::{Input, PhysicalExprBuilder, PlanCatalog, access};
use physical_expr::InputSlot;
use physical_plan::{IndexSearch, Inner, Operator as Node, PhysicalPlan, ScanAccess};
use query::{ColumnRef, Comparison, Expr, Predicate};

fn parameter(slots: &[Vec<u64>], conditions: &[Predicate]) -> Option<(u64, Vec<InputSlot>)> {
    let [
        Predicate::Compare {
            left,
            right,
            operator,
            ..
        },
    ] = conditions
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
    let [
        Predicate::Compare {
            left: Expr::Column(ColumnRef::Column(v)),
            right: Expr::SignedInteger { .. },
            ..
        },
    ] = filters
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
        access: ScanAccess::Secondary { index, key },
    };
    Ok(true)
}

use optimizer::physical_planner::join::sequence::Inherited;

pub(super) fn apply<C: PlanCatalog>(
    path: &Inherited,
    catalog: &C,
    slots: &[Vec<u64>],
    inner: &mut Input<C::Table, C::Index>,
) -> Result<bool, C::Error> {
    let Inner::Table(table) = &inner.source else {
        return Ok(false);
    };
    match slots {
        [a] => {
            let Some(i) = a.iter().position(|id| *id == path.outer) else {
                return Ok(false);
            };
            let Some(index) = path.member else {
                return Ok(false);
            };
            indexed::<C>(
                inner,
                catalog.bind_index(table, index)?,
                IndexSearch::OuterBitmap(InputSlot(i)),
            )
        }
        [_, _] => {
            if let Some(index) = path.target {
                indexed::<C>(
                    inner,
                    catalog.bind_index(table, index)?,
                    IndexSearch::Point(path.value.clone()),
                )?;
            }
            Ok(false)
        }
        _ => Ok(false),
    }
}
