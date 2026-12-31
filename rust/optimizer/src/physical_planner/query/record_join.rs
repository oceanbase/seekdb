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

//! Use a lossless composite index for equality when no heap values are needed.
use physical_plan::OperatorKind;
use super::{access, Input, PlanCatalog, ProjectionSpec, Unsupported};
use physical_plan::{
    HeapFetch, IndexSearch, Inner, JoinMethod, Operator as Node, PhysicalPlan, ScanAccess,
    TupleSearch,
};
use query::{ColumnRef, Comparison, Expr, Predicate};
use physical_expr::InputSlot;

#[derive(Clone, Copy)]
pub(super) struct Request([u64; 2]);

pub(super) fn request(spec: &ProjectionSpec<'_>) -> Option<Request> {
    let [Predicate::Compare {
        left: Expr::Column(ColumnRef::Column(a)),
        right: Expr::Column(ColumnRef::Column(b)),
        operator,
        ..
    }] = spec.filter.as_slice()
    else {
        return None;
    };
    if !a.column_type.sql_type.is_composite()
        || a.column_type.sql_type != b.column_type.sql_type
        || access::key_comparison(*operator) != Some(Comparison::Eq)
        || !spec.order.is_empty()
        || !spec.group_keys.is_empty()
        || !spec.having.is_empty()
        || !spec.group_sets.is_empty()
        || spec.distinct
    {
        return None;
    }
    let (left, right) = match (a.relation.0, b.relation.0) {
        (0, 1) => (a, b),
        (1, 0) => (b, a),
        _ => return None,
    };
    let ids = [left.catalog_id()?.0, right.catalog_id()?.0];
    for p in &spec.projection {
        let Expr::Column(ColumnRef::Column(x)) = &p.expression else {
            return None;
        };
        if x.catalog_id()?.0 != *ids.get(x.relation.0)? {
            return None;
        }
    }
    Some(Request(ids))
}

fn full() -> IndexSearch {
    IndexSearch::Tuple(TupleSearch {
        bound: vec![],
        comparison: Comparison::Eq,
        bitmap: false,
        heap: Some(HeapFetch::Member {
            position: 0,
            covered: true,
        }),
    })
}

impl Request {
    pub(super) fn bind<C: PlanCatalog>(
        self,
        catalog: &C,
        root: &mut Node<C::Table, C::Index>,
        slots: &[u64],
        inner: &mut Input<C::Table, C::Index>,
    ) -> Result<Option<(JoinMethod, bool)>, C::Error> {
        let Node { kind: OperatorKind::Scan {
            table: outer,
            access,
        }, .. } = root
        else {
            return Ok(None);
        };
        let Inner::Table(table) = &inner.source else {
            return Ok(None);
        };
        let left = InputSlot(
            slots
                .iter()
                .position(|n| *n == self.0[0])
                .ok_or(Unsupported)?,
        );
        let right = InputSlot(
            inner
                .slots
                .iter()
                .position(|n| *n == self.0[1])
                .ok_or(Unsupported)?,
        );
        let Some((index, fields)) = catalog.record_equality_index(table, right.0)? else {
            return Ok(None);
        };
        let methods = catalog.join_methods();
        let (method, key, lateral) = if methods.merge {
            let Some((lhs, _)) = catalog.record_equality_index(outer, left.0)? else {
                return Ok(None);
            };
            *access = ScanAccess::Secondary {
                index: lhs,
                key: full(),
            };
            (
                JoinMethod::RecordMerge {
                    left,
                    right,
                    fields,
                },
                full(),
                false,
            )
        } else if methods.nested_loop {
            (
                JoinMethod::NestedLoop { probe: None },
                IndexSearch::Outer {
                    slot: left,
                    position: 0,
                    covered: true,
                },
                true,
            )
        } else {
            return Ok(None);
        };
        let mut columns = vec![];
        inner.append_columns(&mut columns)?;
        let plan = Box::new(PhysicalPlan {
            root: Node::draft(OperatorKind::OneRow),
            output: sql_types::RowLayout::new(columns),
        });
        let Inner::Table(table) = std::mem::replace(&mut inner.source, Inner::Query(plan)) else {
            unreachable!()
        };
        let Inner::Query(plan) = &mut inner.source else {
            unreachable!()
        };
        plan.root = Node::draft(OperatorKind::Scan {
            table,
            access: ScanAccess::Secondary { index, key },
        });
        Ok(Some((method, lateral)))
    }
}
