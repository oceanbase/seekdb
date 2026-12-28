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

//! Drive a product membership test from distinct pairs. Only the lookup
//! side loses duplicates. Both product inputs must retain every match.
use super::{
    Input, LogicalOperator, ParallelScan, PlanCatalog, ProjectionSpec, Unsupported, access,
};
use physical_expr::InputSlot;
use physical_plan::{
    AggregateExpr, IndexSearch, Inner, InnerReuse, JoinCondition, JoinMethod, JoinOutput,
    Operator as Node, PhysicalPlan, Projection, ProjectionItem, ScanAccess, SortKey, SubqueryTest,
    TupleSearch,
};
use query::{ColumnRef, Expr};
use sql_types::{ColumnDesc, RowLayout};
use std::sync::Arc;

pub(super) mod existence;
pub(super) mod paired;

enum Strategy<T, I> {
    Partitioned(Vec<super::JoinPartition<T, I>>),
    Ordered {
        pairs: I,
        left: I,
        right: I,
    },
    Parallel {
        pairs: ParallelScan,
        left: ParallelScan,
        right: I,
    },
    Computed {
        left: I,
        inputs: [(InputSlot, ColumnDesc); 2],
    },
}

pub(super) struct BoundPairs<T, I> {
    ordered: usize,
    strategy: Strategy<T, I>,
    keys: [InputSlot; 4],
    memoize: bool,
    pair_columns: [ColumnDesc; 2],
    cache_column: u64,
}

pub(super) fn bind<C: PlanCatalog>(
    catalog: &C,
    chosen: optimizer::physical_planner::membership::UniquePairs,
    outer: &Node<C::Table, C::Index>,
    slots: &[Vec<u64>],
    inner: &Input<C::Table, C::Index>,
    test: &SubqueryTest,
) -> Result<BoundPairs<C::Table, C::Index>, C::Error> {
    use optimizer::physical_planner::membership::PairMethod;
    let Node::Join {
        outer,
        inner: Inner::Table(right),
        ..
    } = outer
    else {
        return Err(Unsupported.into());
    };
    let Node::Scan { table: left, .. } = outer.as_ref() else {
        return Err(Unsupported.into());
    };
    let SubqueryTest::Quantified {
        pair: Some([(x, a), (y, b)]),
        ..
    } = test
    else {
        return Err(Unsupported.into());
    };
    let [left_ids, right_ids] = slots else {
        return Err(Unsupported.into());
    };
    let y = InputSlot(y.0.checked_sub(left_ids.len()).ok_or(Unsupported)?);
    if left_ids.get(x.0) != Some(&chosen.keys[0]) || right_ids.get(y.0) != Some(&chosen.keys[1]) {
        return Err(super::super::InvalidPlan::UnboundColumn.into());
    }
    for (identity, slot) in chosen.inner.into_iter().zip([a, b]) {
        let valid = match identity {
            query::ColumnIdentity::Catalog(id) => inner.slots.get(slot.0) == Some(&id.0),
            query::ColumnIdentity::Output(index) => slot.0 == index.0,
            _ => false,
        };
        if !valid {
            return Err(super::super::InvalidPlan::UnboundColumn.into());
        }
    }
    let strategy = match chosen.method {
        PairMethod::Partitioned(groups) => {
            let Inner::Table(source) = &inner.source else {
                return Err(Unsupported.into());
            };
            let mut partitions = Vec::with_capacity(groups.len());
            for group in groups {
                let bind = |parent| -> Result<_, C::Error> {
                    let leaf = catalog.bind_leaf(parent, group.position)?;
                    let index = catalog.bind_index(&leaf, group.index)?;
                    Ok((leaf, index))
                };
                let (keys, key_index) = bind(source)?;
                let (left, left_index) = bind(left)?;
                let (right, right_index) = bind(right)?;
                partitions.push(super::JoinPartition {
                    keys,
                    left,
                    right,
                    key_index,
                    left_index,
                    right_index,
                    rows: group.rows,
                });
            }
            Strategy::Partitioned(partitions)
        }
        PairMethod::Ordered {
            pairs,
            left: x,
            right: y,
        } => {
            let Inner::Table(source) = &inner.source else {
                return Err(Unsupported.into());
            };
            Strategy::Ordered {
                pairs: catalog.bind_index(source, pairs)?,
                left: catalog.bind_index(left, x)?,
                right: catalog.bind_index(right, y)?,
            }
        }
        PairMethod::Parallel {
            pairs,
            left,
            right: index,
        } => Strategy::Parallel {
            pairs,
            left,
            right: catalog.bind_index(right, index)?,
        },
        PairMethod::Computed {
            left: index,
            inputs,
        } => {
            let Inner::Query(plan) = &inner.source else {
                return Err(Unsupported.into());
            };
            let Node::Projection {
                expressions: Projection::Expressions { items, .. },
                ..
            } = &plan.root
            else {
                return Err(Unsupported.into());
            };
            let field = |slot: InputSlot, argument: usize| {
                let ProjectionItem::Compute { expr, .. } = items.get(slot.0)? else {
                    return None;
                };
                let physical_expr::PhysicalExprKind::Call { arguments, .. } = expr.kind() else {
                    return None;
                };
                let field = arguments.get(argument)?;
                Some((
                    field.input_slot()?,
                    ColumnDesc::new(field.result_type().clone(), true),
                ))
            };
            Strategy::Computed {
                left: catalog.bind_index(left, index)?,
                inputs: [
                    field(*a, inputs[0]).ok_or(super::super::InvalidPlan::UnboundColumn)?,
                    field(*b, inputs[1]).ok_or(super::super::InvalidPlan::UnboundColumn)?,
                ],
            }
        }
    };
    let mut columns = Vec::new();
    inner.append_columns(&mut columns)?;
    Ok(BoundPairs {
        strategy,
        ordered: chosen.ordered,
        memoize: chosen.memoize,
        keys: [*x, y, *a, *b],
        pair_columns: [columns[a.0].clone(), columns[b.0].clone()],
        cache_column: inner.slots[b.0],
    })
}

fn key(slot: InputSlot) -> SortKey {
    SortKey {
        slot,
        descending: false,
        nulls_first: false,
        comparison: Default::default(),
    }
}
fn project<T, I>(input: Node<T, I>, slots: impl IntoIterator<Item = usize>) -> Node<T, I> {
    Node::Projection {
        input: Box::new(input),
        expressions: Projection::from_items(
            slots
                .into_iter()
                .map(|i| ProjectionItem::Forward(InputSlot(i)))
                .collect(),
            0,
        ),
    }
}
fn condition<T, I>(reuse: InnerReuse, lateral: bool) -> JoinCondition<T, I> {
    JoinCondition {
        reuse,
        lateral,
        on_probes: vec![],
        parent_width: 0,
        predicates: Default::default(),
        output: JoinOutput::Matches,
        left_nulls: None,
    }
}
fn query<T, I>(root: Node<T, I>, columns: Vec<ColumnDesc>) -> Inner<T, I> {
    Inner::Query(Box::new(PhysicalPlan {
        root,
        output: RowLayout::new(columns),
    }))
}
fn index<T, I>(table: T, index: I) -> Node<T, I> {
    Node::Scan {
        table,
        access: ScanAccess::Secondary {
            index,
            key: IndexSearch::Tuple(TupleSearch {
                heap: None,
                bound: vec![],
                comparison: sql_types::postgres::Comparison::Eq,
                bitmap: false,
            }),
        },
    }
}
fn grouped<T, I>(input: Node<T, I>, columns: &[ColumnDesc]) -> Node<T, I> {
    Node::Aggregate {
        input: Box::new(input),
        input_layout: Arc::new(RowLayout::new(columns.to_vec())),
        hashed: true,
        sets: vec![],
        keys: vec![key(InputSlot(0)), key(InputSlot(1))],
        expressions: vec![
            AggregateExpr::GroupKey(InputSlot(0)),
            AggregateExpr::GroupKey(InputSlot(1)),
        ],
    }
}
fn sort<T, I>(input: Node<T, I>, columns: &[ColumnDesc], keys: Vec<SortKey>) -> Node<T, I> {
    Node::Sort {
        input: Box::new(input),
        input_layout: Arc::new(RowLayout::new(columns.to_vec())),
        keys,
        presorted: 0,
        window_order: false,
    }
}
fn parallel<T, I>(
    input: Node<T, I>,
    scan: ParallelScan,
    columns: &[ColumnDesc],
    keys: Vec<SortKey>,
) -> Node<T, I> {
    let sorted = sort(input, columns, keys.clone());
    Node::Gather {
        mode: physical_plan::GatherMode::Ranges,
        input: Box::new(sorted),
        keys,
        // The leader merges sorted worker streams. Workers cover both unbounded tails.
        leader_end: None,
        splits: scan.splits,
    }
}

impl<T, I> BoundPairs<T, I> {
    pub(super) fn apply(
        self,
        outer: Node<T, I>,
        inner: Inner<T, I>,
        slots: &[Vec<u64>],
        mut columns: Vec<ColumnDesc>,
        spec: &mut ProjectionSpec<'_>,
    ) -> Result<Node<T, I>, Unsupported> {
        let Node::Join {
            outer,
            inner: Inner::Table(r),
            ..
        } = outer
        else {
            return Err(Unsupported);
        };
        let Node::Scan { table: l, access } = *outer else {
            return Err(Unsupported);
        };
        let [x, y, a, b] = self.keys;
        let nl = slots[0].len();
        let right_columns = columns.split_off(nl);
        let nr = right_columns.len();
        let pair_columns = self.pair_columns;
        let keys = vec![key(InputSlot(0)), key(InputSlot(1))];
        spec.input_order.extend(0..self.ordered);
        let (pairs, left, right, bitmap) = match self.strategy {
            Strategy::Partitioned(leaves) => {
                return partitioned(
                    leaves,
                    [x, y, a],
                    columns,
                    right_columns,
                    pair_columns[0].clone(),
                );
            }
            Strategy::Ordered { pairs, left, right } => {
                let Inner::Table(table) = inner else {
                    return Err(Unsupported);
                };
                (
                    project(index(table, pairs), [a.0, b.0]),
                    index(l, left),
                    right,
                    false,
                )
            }
            Strategy::Parallel { pairs, left, right } => {
                let input = project(super::outer_node(inner), [a.0, b.0]);
                let pairs = parallel(
                    grouped(input, &pair_columns),
                    pairs,
                    &pair_columns,
                    keys.clone(),
                );
                let left = parallel(
                    project(Node::Scan { table: l, access }, 0..nl),
                    left,
                    &columns,
                    vec![key(x)],
                );
                (pairs, left, right, true)
            }
            Strategy::Computed { left, inputs } => {
                let mut input = super::outer_node(inner);
                let Node::Projection {
                    expressions: Projection::Expressions { items, .. },
                    ..
                } = &mut input
                else {
                    return Err(Unsupported);
                };
                items.extend(
                    inputs
                        .iter()
                        .map(|(slot, _)| ProjectionItem::Forward(*slot)),
                );
                let mut layout = pair_columns.to_vec();
                layout.extend(inputs.into_iter().map(|(_, ty)| ty));
                let pairs = Node::Aggregate {
                    input: Box::new(input),
                    hashed: true,
                    input_layout: Arc::new(RowLayout::new(layout.clone())),
                    keys: vec![key(a), key(b)],
                    sets: vec![],
                    expressions: vec![
                        AggregateExpr::GroupKey(a),
                        AggregateExpr::GroupKey(b),
                        AggregateExpr::Dependent(InputSlot(2)),
                        AggregateExpr::Dependent(InputSlot(3)),
                    ],
                };
                let hash = Node::Join {
                    outer: Box::new(super::outer_node(Inner::Table(r))),
                    inner: query(pairs, layout.clone()),
                    method: JoinMethod::HashPairs {
                        keys: vec![(y, InputSlot(1))],
                        build_left: false,
                        widths: (nr, 4),
                    },
                    condition: condition(InnerReuse::Scan, false),
                };
                let mut output = right_columns;
                output.extend([layout[2].clone(), pair_columns[0].clone()]);
                let sorted = sort(
                    project(hash, (0..nr).chain([nr + 2, nr])),
                    &output,
                    vec![key(InputSlot(nr + 1))],
                );
                let join = Node::Join {
                    outer: Box::new(index(l, left)),
                    inner: query(sorted, output),
                    method: JoinMethod::Merge {
                        keys: vec![(x, InputSlot(nr + 1))],
                    },
                    condition: condition(InnerReuse::Scan, false),
                };
                return Ok(project(join, 0..nl + nr));
            }
        };
        let distinct = Node::Distinct {
            input: Box::new(pairs),
            keys,
            input_layout: Arc::new(RowLayout::new(pair_columns.to_vec())),
        };
        let merged = Node::Join {
            outer: Box::new(distinct),
            inner: query(left, columns),
            method: JoinMethod::Merge {
                keys: vec![(InputSlot(0), x)],
            },
            condition: condition(
                if bitmap {
                    InnerReuse::Materialize
                } else {
                    InnerReuse::Scan
                },
                false,
            ),
        };
        let slot = InputSlot(1);
        let bound = if bitmap {
            IndexSearch::OuterBitmap(slot)
        } else {
            IndexSearch::Outer {
                slot,
                position: 0,
                covered: true,
            }
        };
        let probe = Node::Scan {
            table: r,
            access: ScanAccess::Secondary {
                index: right,
                key: bound,
            },
        };
        let reuse = if self.memoize {
            InnerReuse::Memoize {
                slot,
                column: self.cache_column,
            }
        } else {
            InnerReuse::Scan
        };
        let join = Node::Join {
            outer: Box::new(merged),
            inner: query(probe, right_columns),
            condition: condition(reuse, true),
            method: JoinMethod::NestedLoop { probe: None },
        };
        Ok(project(join, 2..2 + nl + nr))
    }
}

/// If both members refer to the same range key, uniqueness can be
/// established independently in each non-overlapping leaf. Keep the
/// lookup key before the left row until after the final merge.
fn partitioned<T, I>(
    leaves: Vec<super::JoinPartition<T, I>>,
    [x, y, a]: [InputSlot; 3],
    left: Vec<ColumnDesc>,
    right: Vec<ColumnDesc>,
    column: ColumnDesc,
) -> Result<Node<T, I>, Unsupported> {
    use physical_plan::{HeapFetch, IndexNestedLoopJoin, IndexProbe};
    let width = left.len() + right.len();
    let layout = Arc::new(RowLayout::new([vec![column.clone()], left].concat()));
    let key_layout = Arc::new(RowLayout::new(vec![column]));
    let mut joins = vec![];
    let mut scans = vec![];
    for leaf in leaves {
        // Compare a cold index read with a sequential scan plus a
        // comparison sort, using the estimated size of this leaf.
        let rows = f64::from(leaf.rows).max(1.);
        let pages = (rows * (24. + 4. * layout.len() as f64) / 8192.).ceil();
        let ordered = 4. * (1. + (rows * 16. / 8192.).ceil()) + 0.015 * rows;
        let sorted = pages + rows * (0.01 + 0.005 * rows.log2());
        let keys = vec![key(InputSlot(0))];
        let input = if ordered <= sorted {
            let scan = Node::Scan {
                table: leaf.keys,
                access: ScanAccess::Secondary {
                    index: leaf.key_index,
                    key: IndexSearch::Tuple(TupleSearch {
                        bound: vec![],
                        heap: Some(HeapFetch::Member {
                            position: 0,
                            covered: true,
                        }),
                        bitmap: false,
                        comparison: sql_types::postgres::Comparison::Eq,
                    }),
                },
            };
            project(scan, [a.0])
        } else {
            sort(
                project(super::outer_node(Inner::Table(leaf.keys)), [a.0]),
                key_layout.columns(),
                keys.clone(),
            )
        };
        let unique = Node::Distinct {
            input: Box::new(input),
            keys,
            input_layout: key_layout.clone(),
        };
        joins.push(Node::IndexNestedLoopJoin(IndexNestedLoopJoin {
            outer: Box::new(unique),
            inner: IndexProbe {
                table: leaf.left,
                index: leaf.left_index,
            },
            outer_slot: InputSlot(0),
            suffix: None,
            condition: condition(InnerReuse::Scan, false),
        }));
        scans.push(Node::Scan {
            table: leaf.right,
            access: ScanAccess::Secondary {
                index: leaf.right_index,
                key: IndexSearch::Tuple(TupleSearch {
                    bound: vec![],
                    heap: Some(HeapFetch::Ordered),
                    bitmap: false,
                    comparison: sql_types::postgres::Comparison::Eq,
                }),
            },
        });
    }
    // Balance merge streams to avoid linear nesting with many leaves.
    let merge_key = InputSlot(1 + x.0);
    while joins.len() > 1 {
        let mut runs = joins.into_iter();
        joins = vec![];
        while let Some(first) = runs.next() {
            joins.push(match runs.next() {
                Some(second) => Node::MergeAppend {
                    children: Box::new([first, second]),
                    input_layout: layout.clone(),
                    keys: vec![key(merge_key)],
                },
                None => first,
            })
        }
    }
    let root = Node::Join {
        outer: Box::new(joins.pop().ok_or(Unsupported)?),
        inner: query(Node::Append { children: scans }, right),
        method: JoinMethod::Merge {
            keys: vec![(merge_key, y)],
        },
        condition: condition(InnerReuse::Materialize, false),
    };
    Ok(project(root, 1..=width))
}
