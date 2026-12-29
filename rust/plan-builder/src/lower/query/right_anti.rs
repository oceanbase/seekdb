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

//! Plan a merge right anti join for a filtered set of candidates against
//! an indexed integer equality. The exclusion side needs only its key.
use super::{Input, PhysicalExprBuilder, PlanCatalog};
use physical_expr::InputSlot;
use physical_plan::{
    HeapFetch, IndexSearch, Inner, InnerReuse, JoinCondition, JoinMethod, JoinOutput,
    Operator as Node, PhysicalPlan, ScanAccess, SortKey, TupleSearch,
};
use query::{Comparison, Predicate};
use sql_types::RowLayout;
use values::ScalarValue;

pub(super) struct Path<I> {
    bitmap: I,
    index: I,
    exclusion: InputSlot,
    candidate: InputSlot,
    comparison: Comparison,
    value: i64,
}

pub(super) fn bind<C: PlanCatalog>(
    catalog: &C,
    plan: optimizer::physical_planner::subquery::anti::RightAnti,
    outer: &Node<C::Table, C::Index>,
    inner: &Input<C::Table, C::Index>,
    slots: &[u64],
) -> Result<Path<C::Index>, C::Error> {
    let (Node::Scan { table, .. }, Inner::Table(excluded)) = (outer, &inner.source) else {
        return Err(optimizer::Unsupported.into());
    };
    let slot = |layout: &[u64], column: u64| {
        layout
            .iter()
            .position(|id| *id == column)
            .map(InputSlot)
            .ok_or(crate::lower::InvalidPlan::UnboundColumn)
    };
    Ok(Path {
        bitmap: catalog.bind_index(table, plan.bitmap)?,
        index: catalog.bind_index(excluded, plan.index)?,
        exclusion: slot(&inner.slots, plan.exclusion)?,
        candidate: slot(slots, plan.candidate)?,
        comparison: plan.comparison,
        value: plan.value,
    })
}

impl<I> Path<I> {
    pub(super) fn build<T>(
        self,
        source: Node<T, I>,
        exclude: Inner<T, I>,
        columns: &[catalog_types::Column],
        slots: &[u64],
        bindings: &mut PhysicalExprBuilder<'_>,
        filters: &mut Vec<Predicate>,
    ) -> Result<Node<T, I>, super::PlanBuildError> {
        let (Node::Scan { table, .. }, Inner::Table(probe)) = (source, exclude) else {
            return Err(super::PlanBuildError::Unsupported);
        };
        let layout = RowLayout::new(
            slots
                .iter()
                .map(|id| {
                    columns
                        .iter()
                        .find(|c| c.id == *id)
                        .map(|c| c.column_type.clone())
                        .ok_or(super::PlanBuildError::Unsupported)
                })
                .collect::<Result<_, _>>()?,
        );
        let candidates = Node::Scan {
            table,
            access: ScanAccess::Secondary {
                index: self.bitmap,
                key: IndexSearch::Tuple(TupleSearch {
                    heap: Some(HeapFetch::Condition(0)),
                    comparison: self.comparison,
                    bound: vec![ScalarValue::bigint(self.value)],
                    bitmap: true,
                }),
            },
        };
        let input = Node::Filter {
            input: Box::new(candidates),
            predicates: physical_expr::ExpressionGroup::predicates(
                filters
                    .drain(..)
                    .map(|p| bindings.predicate(&p))
                    .collect::<Result<_, _>>()?,
            ),
        };
        let root = Node::Sort {
            input: Box::new(input),
            input_layout: layout.clone().into(),
            keys: vec![SortKey {
                slot: self.candidate,
                descending: false,
                nulls_first: false,
                comparison: Default::default(),
            }],
            presorted: 0,
            window_order: true,
        };
        let outer = Node::Scan {
            table: probe,
            access: ScanAccess::Secondary {
                index: self.index,
                key: IndexSearch::Tuple(TupleSearch {
                    heap: None,
                    comparison: Comparison::Eq,
                    bound: Vec::new(),
                    bitmap: false,
                }),
            },
        };
        Ok(Node::Join {
            outer: Box::new(outer),
            inner: Inner::Query(Box::new(PhysicalPlan {
                root,
                output: layout,
            })),
            method: JoinMethod::MergeRightAnti {
                exclusion: self.exclusion,
                candidate: self.candidate,
            },
            condition: JoinCondition {
                reuse: InnerReuse::Scan,
                on_probes: Vec::new(),
                lateral: false,
                parent_width: 0,
                predicates: Default::default(),
                output: JoinOutput::Anti,
                left_nulls: None,
            },
        })
    }
}
