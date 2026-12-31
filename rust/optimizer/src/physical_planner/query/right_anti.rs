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
use physical_plan::OperatorKind;
use super::{access, Input, PhysicalExprBuilder, PlanCatalog};
use physical_plan::{
    HeapFetch, IndexSearch, Inner, InnerReuse, JoinCondition, JoinMethod, JoinOutput,
    Operator as Node, PhysicalPlan, ScanAccess, SortKey, TupleSearch,
};
use query::{ColumnRef, Comparison, Expr, Predicate};
use physical_expr::InputSlot;
use values::ScalarValue;
use sql_types::RowLayout;

pub(super) struct Path<I> {
    bitmap: I,
    index: I,
    exclusion: InputSlot,
    candidate: InputSlot,
    comparison: Comparison,
    value: i64,
}

pub(super) fn choose<C: PlanCatalog>(
    catalog: &C,
    outer: &Node<C::Table, C::Index>,
    inner: &Input<C::Table, C::Index>,
    slots: &[u64],
    predicates: &[Predicate],
    filters: &[Predicate],
) -> Result<Option<Path<C::Index>>, C::Error> {
    let methods = catalog.join_methods();
    if !methods.merge
        || methods.hash
        || methods.nested_loop
        || !catalog.index_scans_enabled()
        || !catalog.sort_enabled()
    {
        return Ok(None);
    }
    let (Node { kind: OperatorKind::Scan { table, .. }, .. }, Inner::Table(excluded)) = (outer, &inner.source) else {
        return Ok(None);
    };
    let [Predicate::Compare {
        left,
        right,
        operator,
        ..
    }] = predicates
    else {
        return Ok(None);
    };
    if access::key_comparison(*operator) != Some(Comparison::Eq) {
        return Ok(None);
    }
    let (a, b) = match (left, right) {
        (
            Expr::OuterColumn {
                levels: 1,
                value: ColumnRef::Column(a),
            },
            Expr::Column(ColumnRef::Column(b)),
        )
        | (
            Expr::Column(ColumnRef::Column(b)),
            Expr::OuterColumn {
                levels: 1,
                value: ColumnRef::Column(a),
            },
        ) => (a, b),
        _ => return Ok(None),
    };
    let [Predicate::Compare {
        left: Expr::Column(ColumnRef::Column(v)),
        operator,
        right: Expr::SignedInteger { value, .. },
        ..
    }] = filters
    else {
        return Ok(None);
    };
    if [a, b, v]
        .iter()
        .any(|var| var.relation.0 != 0 || !var.column_type.sql_type.is_signed_integer())
    {
        return Ok(None);
    }
    let Some(
        comparison @ (Comparison::Lt
        | Comparison::Le
        | Comparison::Gt
        | Comparison::Ge
        | Comparison::Eq),
    ) = access::key_comparison(*operator)
    else {
        return Ok(None);
    };
    let (Some(a), Some(b), Some(v)) = (a.catalog_id(), b.catalog_id(), v.catalog_id()) else {
        return Ok(None);
    };
    let (Some(x), Some(y)) = (
        slots.iter().position(|id| *id == a.0),
        inner.slots.iter().position(|id| *id == b.0),
    ) else {
        return Ok(None);
    };
    if catalog.bitmap_key(table, v.0, false)?.is_none() {
        return Ok(None);
    }
    let signed = |path: &super::OrderedIndex<C::Index>| !path.fetch_heap && path.positions == [0];
    let Some(index) = catalog
        .covering_index(excluded, &[b.0], &[b.0])?
        .filter(signed)
    else {
        return Ok(None);
    };
    let Some(bitmap) = catalog
        .covering_index(table, &[v.0], &[v.0])?
        .filter(signed)
    else {
        return Ok(None);
    };
    Ok(Some(Path {
        bitmap: bitmap.storage,
        index: index.storage,
        exclusion: InputSlot(y),
        candidate: InputSlot(x),
        comparison,
        value: *value,
    }))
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
        let (Node { kind: OperatorKind::Scan { table, .. }, .. }, Inner::Table(probe)) = (source, exclude) else {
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
        let candidates = Node::draft(OperatorKind::Scan {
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
        });
        let input = Node::draft(OperatorKind::Filter {
            input: Box::new(candidates),
            predicates: physical_expr::ExpressionGroup::predicates(filters
                .drain(..)
                .map(|p| bindings.predicate(&p))
                .collect::<Result<_, _>>()?),
        });
        let root = Node::draft(OperatorKind::Sort {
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
        });
        let outer = Node::draft(OperatorKind::Scan {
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
        });
        Ok(Node::draft(OperatorKind::Join {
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
        }))
    }
}
