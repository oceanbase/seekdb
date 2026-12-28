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
use query::{ColumnRef, Expr, Predicate};

pub(super) fn probe<C: PlanCatalog>(
    index: sql_types::Oid,
    catalog: &C,
    slots: &[Vec<u64>],
    inner: &mut Input<C::Table, C::Index>,
    conditions: &[Predicate],
) -> Result<bool, C::Error> {
    let Inner::Table(table) = &inner.source else {
        return Ok(false);
    };
    let [Predicate::Compare { left, right, .. }] = conditions else {
        return Err(optimizer::Unsupported.into());
    };
    let args = match (left, right) {
        (Expr::Coalesce { operands, .. }, _) | (_, Expr::Coalesce { operands, .. }) => operands,
        _ => return Err(optimizer::Unsupported.into()),
    };
    let mut bindings = PhysicalExprBuilder::correlated(&[], slots);
    let mut inputs = Vec::with_capacity(args.len());
    for arg in args.iter() {
        inputs.push(
            bindings
                .expression(arg)?
                .input_slot()
                .ok_or(optimizer::Unsupported)?,
        );
    }
    let index = catalog.bind_index(table, index)?;
    indexed::<C>(inner, index, IndexSearch::OuterCoalesce(inputs))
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
