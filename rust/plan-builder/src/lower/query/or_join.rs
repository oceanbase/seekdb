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

use super::{
    ColumnOrigin, LogicalOperator, PhysicalExprBuilder, PlanCatalog, ProjectionSpec, Unsupported,
    access, input,
};
use optimizer::physical_planner::join::projection::Disjunction;
use physical_expr::InputSlot;
use physical_plan::{
    HeapFetch, Inner, InnerReuse, JoinCondition, JoinMethod, JoinOutput, Operator as Node,
    PhysicalPlan, PrimaryKeySelection, PrimaryScan, Projection, ProjectionItem, ScanAccess,
    TupleSearch,
};
use query::{
    ColumnRef, Comparison, Expr, JoinKind, LogicalOperator as Op, Predicate, RelationIndex,
};
use sql_types::{RowLayout, SqlType};
use std::collections::BTreeMap;

pub(super) fn build<C: PlanCatalog>(
    plan: Disjunction,
    node: LogicalOperator<'_>,
    spec: &mut ProjectionSpec<'_>,
    catalog: &mut C,
    parameters: &mut BTreeMap<usize, SqlType>,
) -> Result<(Node<C::Table, C::Index>, Vec<Vec<u64>>, Vec<ColumnOrigin>), C::Error> {
    let LogicalOperator::Join { left, right, .. } = node else {
        return Err(Unsupported.into());
    };
    let mut slots = Vec::new();
    let mut origins = Vec::new();
    let mut inputs = Vec::new();
    for ((leaf, terms), indexes) in [*left, *right]
        .into_iter()
        .zip(plan.restrictions)
        .zip(plan.scans)
    {
        let scan = input(leaf, &[], &[], &[], catalog, parameters)?;
        let mut columns = Vec::new();
        scan.append_columns(&mut columns)?;
        let Inner::Table(table) = scan.source else {
            return Err(Unsupported.into());
        };
        let path = if indexes.is_empty() {
            ScanAccess::Table(PrimaryScan::Serial(PrimaryKeySelection::Full))
        } else {
            let mut paths = Vec::with_capacity(indexes.len());
            for key in indexes {
                let index = catalog.bind_index(&table, key.index)?;
                paths.push((
                    index,
                    TupleSearch {
                        heap: (key.comparison == Comparison::Eq).then_some(HeapFetch::BitmapPoints),
                        comparison: key.comparison,
                        bound: key.bound,
                        bitmap: true,
                    },
                ));
            }
            ScanAccess::BitmapOr(paths)
        };
        let mut root = Node::Scan {
            table,
            access: path,
        };
        if !terms.is_empty() {
            let mut local = Predicate::Logical {
                operator: Op::Or,
                operands: terms,
            };
            local.substitute_columns(&mut |mut v, _| {
                v.relation = RelationIndex(0);
                Some(Expr::Column(ColumnRef::Column(v)))
            });
            let pred = PhysicalExprBuilder::new(&scan.slots).predicate(&local)?;
            root = Node::Filter {
                input: Box::new(root),
                predicates: physical_expr::ExpressionGroup::predicates(vec![pred]),
            };
        }
        inputs.push(PhysicalPlan {
            root,
            output: RowLayout::new(columns),
        });
        slots.push(scan.slots);
        origins.push(scan.origin);
    }
    let mut p = plan.condition;
    if plan.reverse {
        inputs.reverse();
        p.substitute_columns(&mut |mut v, _| {
            v.relation = RelationIndex(1 - v.relation.0);
            Some(Expr::Column(ColumnRef::Column(v)))
        });
    }
    let i = usize::from(plan.reverse);
    let test = PhysicalExprBuilder::join(vec![&slots[i], &slots[1 - i]]).predicate(&p)?;
    let inner = inputs.pop().ok_or(Unsupported)?;
    let outer = inputs.pop().ok_or(Unsupported)?;
    let mut root = Node::Join {
        outer: Box::new(outer.root),
        inner: Inner::Query(Box::new(inner)),
        method: JoinMethod::NestedLoop { probe: None },
        condition: JoinCondition {
            reuse: InnerReuse::Materialize,
            on_probes: vec![],
            predicates: physical_expr::ExpressionGroup::predicates(vec![test]),
            output: JoinOutput::Matches,
            left_nulls: None,
            lateral: false,
            parent_width: 0,
        },
    };
    if plan.reverse {
        let n = slots[1].len();
        let items = (n..n + slots[0].len())
            .chain(0..n)
            .map(|i| ProjectionItem::Forward(InputSlot(i)))
            .collect();
        root = Node::Projection {
            input: Box::new(root),
            expressions: Projection::from_items(items, 0),
        };
    }
    spec.filter.clear();
    Ok((root, slots, origins))
}
pub(super) fn alternatives<C: PlanCatalog>(
    catalog: &C,
    inner: &mut super::Input<C::Table, C::Index>,
    slots: &[u64],
    kind: JoinKind,
    on: &mut Vec<Predicate>,
    filters: &mut Vec<Predicate>,
) -> Result<bool, C::Error> {
    let Inner::Table(table) = &inner.source else {
        return Ok(false);
    };
    let predicate = match (kind, on.as_slice(), filters.as_slice()) {
        (JoinKind::Inner, [], [p]) | (JoinKind::Inner | JoinKind::Left, [p], []) => p,
        _ => return Ok(false),
    };
    let Some((vars, key)) = access::join_keys(predicate, RelationIndex(1)) else {
        return Ok(false);
    };
    let Some(inputs) = vars
        .iter()
        .map(|v| {
            if v.relation.0 != 0 || !v.column_type.sql_type.is_signed_integer() {
                return None;
            }
            let id = v.catalog_id()?.0;
            slots.iter().position(|&k| k == id).map(InputSlot)
        })
        .collect::<Option<Vec<_>>>()
        .filter(|v| v.len() > 1)
    else {
        return Ok(false);
    };
    let Some(path) = catalog
        .strict_point_index(table, key)?
        .filter(|p| !p.fetch_heap && p.positions == [0])
    else {
        return Ok(false);
    };
    let search = physical_plan::IndexSearch::OuterAny(inputs);
    if !super::coalesced::indexed::<C>(inner, path.storage, search)? {
        return Ok(false);
    }
    // All disjuncts are strict equalities on the same leading key.
    // An unmatched preserved row is emitted by the loop after the last range.
    on.clear();
    filters.clear();
    Ok(true)
}
