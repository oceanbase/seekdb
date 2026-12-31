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
use physical_plan::OperatorKind;
use super::{access, Input, PlanCatalog};
use physical_plan::{
    HeapFetch, IndexSearch, Inner, Operator as Node, PhysicalPlan, PrimaryKeySelection,
    PrimaryScan, ScanAccess, TupleSearch,
};
use query::{ColumnRef, Comparison, Expr, Predicate, RelationIndex};
use values::ScalarValue;

// Prove each arm with its own predicates and the enclosing conjunction.
// The original filter remains above the deduplicated bitmap. In particular,
// a condition common to both arms may be guaranteed on just one side.
pub(super) fn disjunction<C: PlanCatalog>(
    catalog: &mut C,
    table: &C::Table,
    filter: &[Predicate],
) -> Result<Option<Vec<(C::Index, TupleSearch)>>, C::Error> {
    use query::LogicalOperator::{And, Or};
    let Some((slot, arms)) = filter.iter().enumerate().find_map(|(slot, test)| match test {
        Predicate::Logical { operator: Or, operands } if operands.len() > 1 => Some((slot, operands)),
        _ => None,
    }) else { return Ok(None) };
    let mut paths = Vec::with_capacity(arms.len());
    for arm in arms {
        let Expr::Predicate(test) = arm else { return Ok(None) };
        let mut branch = Vec::new();
        if let Predicate::Logical { operator: And, operands } = test.as_ref() {
            for expr in operands {
                let Expr::Predicate(term) = expr else { return Ok(None) };
                branch.push(*term.clone());
            }
        } else {
            branch.push(*test.clone());
        }
        branch.extend(filter.iter().enumerate().filter(|(i, _)| *i != slot).map(|(_, t)| t.clone()));
        let Some((index, mut key)) = catalog.tuple_index(table, &mut branch, None, &[], false)?
            else { return Ok(None) };
        // Array membership also produces point bitmaps. Only combine
        // scalar probes; every branch must recheck the original OR slot.
        let point = match key.heap {
            Some(HeapFetch::BitmapPoints) => true,
            Some(HeapFetch::BitmapRecheck { predicate, points: true }) =>
                matches!(branch.get(predicate), Some(Predicate::Compare { .. })),
            _ => false,
        };
        if !key.bitmap || !point { return Ok(None); }
        key.heap = Some(HeapFetch::BitmapRecheck { predicate: slot, points: true });
        paths.push((index, key));
    }
    Ok(Some(paths))
}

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
) -> Result<(), crate::Unsupported> {
    let mut columns = Vec::new();
    inner.append_columns(&mut columns)?;
    let target = Inner::Query(Box::new(PhysicalPlan {
        root: Node::draft(OperatorKind::OneRow),
        output: sql_types::RowLayout::new(columns),
    }));
    let previous = std::mem::replace(&mut inner.source, target);
    let (Inner::Table(table), Inner::Query(plan)) = (previous, &mut inner.source) else {
        unreachable!()
    };
    plan.root = Node::draft(OperatorKind::Scan { table, access });
    Ok(())
}

pub(super) fn full<C: PlanCatalog>(
    catalog: &C,
    node: &mut Node<C::Table, C::Index>,
) -> Result<(), C::Error> {
    let mut scan = node;
    while let Node { kind: OperatorKind::Projection { input, .. }, .. }
    | Node { kind: OperatorKind::Filter { input, .. }, .. }
    | Node { kind: OperatorKind::BindOuter { input }, .. } = scan
    {
        scan = input;
    }
    if let Node { kind: OperatorKind::Scan {
        table,
        access: access @ ScanAccess::Table(PrimaryScan::Serial(PrimaryKeySelection::Full)),
    }, .. } = scan
    {
        if let Some(index) = catalog.full_bitmap_index(table)? {
            *access = bitmap(index, None);
        }
    }
    Ok(())
}

pub(super) fn full_inner<C: PlanCatalog>(
    catalog: &C,
    inner: &mut Input<C::Table, C::Index>,
) -> Result<(), C::Error> {
    if let Inner::Table(table) = &inner.source {
        if let Some(index) = catalog.full_bitmap_index(table)? {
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
    relation: RelationIndex,
    on: &[Predicate],
    filters: &[Predicate],
    rows: Option<f32>,
) -> Result<bool, C::Error> {
    let (
        Inner::Table(table),
        [Predicate::NullTest { row_width: None,
            operand: Expr::Column(ColumnRef::Column(v)),
            negated: false,
        }],
        [Predicate::Compare {
            left,
            right,
            operator,
            ..
        }],
    ) = (&inner.source, filters, on)
    else {
        return Ok(false);
    };
    if v.relation != relation
        || access::key_comparison(*operator) != Some(Comparison::Eq)
        || !v.column_type.sql_type.is_signed_integer()
    {
        return Ok(false);
    }
    let (Expr::Column(ColumnRef::Column(field)), Expr::SignedInteger { value, .. }) =
        (if matches!(left, Expr::Column(_)) {
            (left, right)
        } else {
            (right, left)
        })
    else {
        return Ok(false);
    };
    let Some(id) = v.catalog_id() else {
        return Ok(false);
    };
    if field.relation != relation || field.catalog_id() != Some(id) {
        return Ok(false);
    }
    // With a handful of possible hits, a direct lookup avoids the
    // bitmap startup cost. Both paths retain the original equality.
    if catalog.index_scans_enabled() && rows.is_some_and(|n| n <= 4.) {
        if let Some(index) = catalog.bitmap_key(table, id.0, true)? {
            let key = IndexSearch::Point(ScalarValue::bigint(*value));
            install(inner, ScanAccess::Secondary { index, key })?;
            return Ok(true);
        }
    }
    let Some(index) = catalog.bitmap_key(table, id.0, false)? else {
        return Ok(false);
    };
    install(inner, bitmap(index, Some(*value)))?;
    Ok(true)
}
