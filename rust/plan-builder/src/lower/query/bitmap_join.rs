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

//! Select bitmap paths for independent scans in a loop. Full passes
//! need an index containing every row, including rows with null keys.
use super::{Input, PlanCatalog};
use physical_plan::{
    HeapFetch, IndexSearch, Inner, Operator as Node, PhysicalPlan, PrimaryKeySelection,
    PrimaryScan, ScanAccess, TupleSearch,
};
use query::Comparison;
use sql_types::Oid;
use values::ScalarValue;

fn bitmap<I>(index: I, point: Option<i64>) -> ScanAccess<I> {
    ScanAccess::Secondary {
        index,
        key: IndexSearch::Tuple(TupleSearch {
            heap: point.map(|_| HeapFetch::BitmapPoints),
            bitmap: true,
            comparison: Comparison::Eq,
            bound: point.into_iter().map(ScalarValue::bigint).collect(),
        }),
    }
}

fn install<T, I>(
    inner: &mut Input<T, I>,
    access: ScanAccess<I>,
) -> Result<(), optimizer::Unsupported> {
    let mut columns = Vec::new();
    inner.append_columns(&mut columns)?;
    let target = Inner::Query(Box::new(PhysicalPlan {
        root: Node::OneRow,
        output: sql_types::RowLayout::new(columns),
    }));
    let previous = std::mem::replace(&mut inner.source, target);
    let (Inner::Table(table), Inner::Query(plan)) = (previous, &mut inner.source) else {
        unreachable!()
    };
    plan.root = Node::Scan { table, access };
    Ok(())
}

pub(super) fn full<C: PlanCatalog>(
    choice: Option<Oid>,
    catalog: &C,
    node: &mut Node<C::Table, C::Index>,
) -> Result<(), C::Error> {
    let mut scan = node;
    while let Node::Projection { input, .. }
    | Node::Filter { input, .. }
    | Node::BindOuter { input } = scan
    {
        scan = input;
    }
    if let Node::Scan {
        table,
        access: access @ ScanAccess::Table(PrimaryScan::Serial(PrimaryKeySelection::Full)),
    } = scan
    {
        if let Some(oid) = choice {
            let index = catalog.bind_index(table, oid)?;
            *access = bitmap(index, None);
        }
    }
    Ok(())
}

pub(super) fn full_inner<C: PlanCatalog>(
    choice: Option<Oid>,
    catalog: &C,
    inner: &mut Input<C::Table, C::Index>,
) -> Result<(), C::Error> {
    if let Inner::Table(table) = &inner.source {
        if let Some(oid) = choice {
            let index = catalog.bind_index(table, oid)?;
            install(inner, bitmap(index, None))?;
        }
    }
    Ok(())
}

/// A strict equality on the tested inner column prevents a matching
/// tuple from passing IS NULL. All unmatched tuples have a null RHS.
pub(super) fn exclusion<C: PlanCatalog>(
    catalog: &C,
    inner: &mut Input<C::Table, C::Index>,
    oid: Oid,
    value: i64,
    direct: bool,
) -> Result<bool, C::Error> {
    let Inner::Table(table) = &inner.source else {
        return Ok(false);
    };
    let index = catalog.bind_index(table, oid)?;
    let access = if direct {
        ScanAccess::Secondary {
            index,
            key: IndexSearch::Point(ScalarValue::bigint(value)),
        }
    } else {
        bitmap(index, Some(value))
    };
    install(inner, access)?;
    Ok(true)
}
