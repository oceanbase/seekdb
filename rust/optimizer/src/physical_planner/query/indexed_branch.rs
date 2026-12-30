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

//! Keep the row layout of an indexed pair when a later join reads
//! non-key attributes of the driver. Only the probe can be index-only.
use physical_plan::OperatorKind;
use super::{access, LogicalPlan, PlanCatalog, ProjectionSpec};
use physical_plan::{
    HeapFetch, IndexSearch, Inner, InnerReuse, JoinMethod, Operator as Node, PhysicalPlan,
    ScanAccess, TupleSearch,
};
use query::{ColumnRef, Expr, JoinKind, Predicate, RelationIndex};
use sql_types::{ColumnDesc, RowLayout};

pub(super) struct Path {
    keys: [u64; 3],
    pub(super) columns: Vec<ColumnDesc>,
}

pub(super) fn request(node: &LogicalPlan<'_>, spec: &ProjectionSpec<'_>) -> Option<Path> {
    let [Predicate::NullTest { row_width: None,
        operand: Expr::Column(ColumnRef::Column(key)),
        negated: true,
    }] = spec.filter.as_slice()
    else {
        return None;
    };
    if key.relation.0 != 2
        || !key.column_type.sql_type.is_signed_integer()
        || !spec.group_keys.is_empty()
        || !spec.group_sets.is_empty()
        || !spec.having.is_empty()
        || !spec.order.is_empty()
        || spec.distinct
    {
        return None;
    }
    let LogicalPlan::Join {
        kind: JoinKind::Inner,
        left,
        right,
        lock: None,
        conditions,
        on_probes,
    } = node
    else {
        return None;
    };
    let [test] = conditions.as_slice() else {
        return None;
    };
    if super::shape::logical_scan(right).is_none()
        || !on_probes.is_empty()
        || access::join_equality(test, RelationIndex(2))?.0.relation.0 != 0
    {
        return None;
    }
    let LogicalPlan::Join {
        kind: JoinKind::Inner,
        left,
        right,
        lock: None,
        conditions,
        on_probes,
    } = &**left
    else {
        return None;
    };
    let [test] = conditions.as_slice() else {
        return None;
    };
    let (a, b) = access::join_equality(test, RelationIndex(1))?;
    if super::shape::logical_scan(left).is_none()
        || super::shape::logical_scan(right).is_none()
        || !on_probes.is_empty()
        || !a.column_type.sql_type.is_signed_integer()
    {
        return None;
    }
    // A covered probe can provide just its key. Keep the existing plan
    // when the parent needs any other attribute of that relation.
    if !spec.projection.iter().all(|t| match &t.expression {
        Expr::Column(ColumnRef::Column(v)) => {
            v.relation.0 != 1 || v.catalog_id().is_some_and(|id| id.0 == b)
        }
        Expr::SignedInteger { .. } | Expr::Literal(_) => true,
        _ => false,
    }) {
        return None;
    }
    Some(Path {
        keys: [a.catalog_id()?.0, b, key.catalog_id()?.0],
        columns: vec![],
    })
}

impl Path {
    pub(super) fn apply<C: PlanCatalog>(
        mut self,
        catalog: &C,
        root: &mut Node<C::Table, C::Index>,
        slots: &[Vec<u64>],
        filter: &mut Vec<Predicate>,
    ) -> Result<(), C::Error> {
        let [a, b, c] = slots else { return Ok(()) };
        if self.columns.len() != a.len() + b.len() + c.len() || filter.len() != 1 {
            return Ok(());
        }
        let Node { kind: OperatorKind::Join {
            outer,
            inner,
            method: JoinMethod::NestedLoop { probe: None },
            condition,
        }, .. } = root
        else {
            return Ok(());
        };
        let Inner::Table(tail) = inner else {
            return Ok(());
        };
        let Node { kind: OperatorKind::IndexNestedLoopJoin(pair), .. } = &mut **outer else {
            return Ok(());
        };
        let Some(table) = super::shape::full_scan(&*pair.outer) else {
            return Ok(());
        };
        let [x, y, z] = self.keys;
        let (Some(i), Some(j), Some(k)) = (
            a.iter().position(|id| *id == x),
            b.iter().position(|id| *id == y),
            c.iter().position(|id| *id == z),
        ) else {
            return Ok(());
        };
        if pair.outer_slot.0 != i
            || pair.suffix.is_some()
            || condition.predicates.len() != 1
            || condition.lateral
        {
            return Ok(());
        }
        let (Some(driver), Some(lookup), Some(range)) = (
            catalog.positive_key_index(table, i)?,
            catalog.positive_key_index(&pair.inner.table, j)?,
            catalog.positive_key_index(tail, k)?,
        ) else {
            return Ok(());
        };
        let Node { kind: OperatorKind::IndexNestedLoopJoin(mut pair), .. } = std::mem::replace(&mut **outer, Node::draft(OperatorKind::OneRow))
        else {
            unreachable!()
        };
        let Node { kind: OperatorKind::Scan { access, .. }, .. } = &mut *pair.outer else {
            unreachable!()
        };
        *access = ScanAccess::Secondary {
            index: driver,
            key: IndexSearch::Tuple(TupleSearch {
                heap: Some(HeapFetch::Ordered),
                comparison: sql_types::postgres::Comparison::Eq,
                bound: vec![],
                bitmap: false,
            }),
        };
        let input = |table, index, key, columns| {
            Inner::Query(Box::new(PhysicalPlan {
                root: Node::draft(OperatorKind::Scan {
                    table,
                    access: ScanAccess::Secondary { index, key },
                }),
                output: RowLayout::new(columns),
            }))
        };
        let last = self.columns.split_off(a.len() + b.len());
        let probe = input(
            pair.inner.table,
            lookup,
            IndexSearch::Outer {
                slot: pair.outer_slot,
                position: 0,
                covered: true,
            },
            self.columns.split_off(a.len()),
        );
        pair.condition.predicates = Default::default();
        pair.condition.lateral = true;
        pair.condition.reuse = InnerReuse::Scan;
        let Inner::Table(table) = std::mem::replace(inner, probe) else {
            unreachable!()
        };
        // Signed range endpoints exclude the separate NULL marker.
        let scan = input(
            table,
            range,
            IndexSearch::SignedRange {
                lower: i64::MIN,
                upper: i64::MAX,
            },
            last,
        );
        **outer = Node::draft(OperatorKind::Join {
            outer: pair.outer,
            inner: std::mem::replace(inner, scan),
            method: JoinMethod::NestedLoop { probe: None },
            condition: pair.condition,
        });
        condition.reuse = InnerReuse::Materialize;
        filter.clear();
        Ok(())
    }
}
