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
use physical_plan::OperatorKind;
use super::{access, Input, LogicalPlan, ParallelScan, PlanCatalog, ProjectionSpec, Unsupported};
use physical_plan::{
    AggregateExpr, IndexSearch, Inner, InnerReuse, JoinCondition, JoinMethod, JoinOutput,
    Operator as Node, PhysicalPlan, Projection, ProjectionItem, ScanAccess, SortKey,
    SubqueryTest, TupleSearch,
};
use query::{ColumnRef, Expr};
use physical_expr::InputSlot;
use sql_types::{ColumnDesc, RowLayout};
use std::sync::Arc;

pub(super) mod existence;
pub(super) mod paired;

pub(super) fn candidate<C: PlanCatalog>(
    catalog: &C,
    outer: &LogicalPlan<'_>,
    inner: &LogicalPlan<'_>,
    test: &crate::SubqueryTest,
    spec: &ProjectionSpec<'_>,
) -> Result<bool, C::Error> {
    let LogicalPlan::Join {
        left,
        right,
        kind: query::JoinKind::Inner,
        conditions,
        on_probes,
        lock: None,
    } = outer
    else {
        return Ok(false);
    };
    let (
        LogicalPlan::Scan {
            table: l,
            lock: None,
            ..
        },
        LogicalPlan::Scan {
            table: r,
            lock: None,
            ..
        },
    ) = (&**left, &**right)
    else {
        return Ok(false);
    };
    let crate::SubqueryTest::Quantified {
        any: true,
        left: Expr::Row(fields),
        operator,
        ..
    } = test
    else {
        return Ok(false);
    };
    if !catalog.join_methods().merge || !spec.filter.is_empty() || spec.distinct || !spec.group_keys.is_empty() ||
       !conditions.is_empty() || !on_probes.is_empty() || fields.len()!=2 ||
       access::key_comparison(*operator)!=Some(query::Comparison::Eq) ||
       !fields.iter().enumerate().all(|(i,e)|matches!(e,Expr::Column(ColumnRef::Column(v)) if v.relation.0==i && v.column_type.sql_type.is_signed_integer())) ||
       !spec.projection.iter().all(|item|matches!(item.expression,Expr::Column(ColumnRef::Column(_)))){return Ok(false)}
    let source = match inner {
        LogicalPlan::Scan {
            table, lock: None, ..
        } if catalog.join_methods().nested_loop => table,
        LogicalPlan::Inline {
            input,
            lateral: false,
            ..
        } if catalog.join_methods().hash
            && catalog.hash_aggregation_enabled()
            && catalog.index_scans_enabled() =>
        {
            let LogicalPlan::Project { input, columns, .. } = &**input else {
                return Ok(false);
            };
            let LogicalPlan::Scan {
                table, lock: None, ..
            } = &**input
            else {
                return Ok(false);
            };
            if columns.len() != 2
                || columns.iter().any(|c| {
                    !c.expression.is_immutable() || c.expression.contains_set_returning_call()
                })
            {
                return Ok(false);
            }
            table
        }
        _ => return Ok(false),
    };
    if matches!(test,crate::SubqueryTest::Quantified{right:Expr::Row(fields),..}
        if matches!(fields.as_slice(),[a,b] if a==b && matches!(a,Expr::Column(_))))
    {
        // A repeated inner key may have disjoint per-leaf statistics
        // even when no parent row count has been collected.
        return Ok(true);
    }
    let (Some(a), Some(b), Some(pairs)) = (
        catalog.estimated_rows(l)?,
        catalog.estimated_rows(r)?,
        catalog.estimated_rows(source)?,
    ) else {
        return Ok(false);
    };
    // Even with no duplicate pairs, building the key relation and
    // reading both sides should cost less than enumerating the product.
    Ok(a + b + pairs < a * b)
}

enum Strategy<T, I> {
    Partitioned {
        leaves: Vec<super::JoinPartition<T, I>>,
        random_page_cost: f64,
    },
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

pub(super) struct Path<T, I> {
    strategy: Strategy<T, I>,
    keys: [InputSlot; 4],
    memoize: bool,
    pair_columns: [ColumnDesc; 2],
    cache_column: u64,
}

pub(super) fn choose<C: PlanCatalog>(
    catalog: &C,
    outer: &Node<C::Table, C::Index>,
    slots: &[Vec<u64>],
    inner: &Input<C::Table, C::Index>,
    test: &SubqueryTest,
    spec: &ProjectionSpec<'_>,
) -> Result<Option<Path<C::Table, C::Index>>, C::Error> {
    let Node { kind: OperatorKind::Join {
        outer,
        inner: Inner::Table(r),
        condition,
        ..
    }, .. } = outer
    else {
        return Ok(None);
    };
    let Node { kind: OperatorKind::Scan {
        table: l,
        access: ScanAccess::Table(_),
    }, .. } = &**outer
    else {
        return Ok(None);
    };
    let SubqueryTest::Quantified {
        any: true,
        pair: Some([(x, a), (y, b)]),
        ..
    } = test
    else {
        return Ok(None);
    };
    let [ls, rs] = slots else { return Ok(None) };
    if !condition.predicates.is_empty()
        || condition.output != JoinOutput::Matches
        || condition.lateral
        || x.0 >= ls.len()
        || y.0 < ls.len()
    {
        return Ok(None);
    }
    let y = InputSlot(y.0 - ls.len());
    if a == b {
        let Inner::Table(source) = &inner.source else {
            return Ok(None);
        };
        let leaves =
            catalog.join_partitions([source, l, r], [inner.slots[a.0], ls[x.0], rs[y.0]])?;
        if leaves.len() < 2 {
            return Ok(None);
        }
        let mut columns = Vec::new();
        inner.append_columns(&mut columns)?;
        return Ok(Some(Path {
            strategy: Strategy::Partitioned {
                leaves,
                random_page_cost: catalog.random_page_cost(),
            },
            keys: [*x, y, *a, *b],
            memoize: false,
            pair_columns: [columns[a.0].clone(), columns[b.0].clone()],
            cache_column: inner.slots[b.0],
        }));
    }
    let mut required = [vec![ls[x.0]], vec![rs[y.0]]];
    for target in &spec.projection {
        let Expr::Column(ColumnRef::Column(v)) = &target.expression else {
            return Ok(None);
        };
        let Some(id) = v.catalog_id() else {
            return Ok(None);
        };
        let ids = &mut required[v.relation.0];
        if !ids.contains(&id.0) {
            ids.push(id.0)
        }
    }
    let Some(left) = catalog
        .distinct_index(l, &[ls[x.0]], &required[0])?
        .filter(|i| !i.fetch_heap && i.positions == [0])
    else {
        return Ok(None);
    };
    let strategy = match &inner.source {
        Inner::Table(t) => {
            let keys = [inner.slots[a.0], inner.slots[b.0]];
            let Some(right) = catalog
                .distinct_index(r, &[rs[y.0]], &required[1])?
                .filter(|i| !i.fetch_heap && i.positions == [0])
            else {
                return Ok(None);
            };
            if catalog.index_scans_enabled() {
                let Some(pairs) = catalog
                    .distinct_index(t, &keys, &keys)?
                    .filter(|i| !i.fetch_heap && i.positions == [0, 1])
                else {
                    return Ok(None);
                };
                Strategy::Ordered {
                    pairs: pairs.storage,
                    left: left.storage,
                    right: right.storage,
                }
            } else {
                if !catalog.hash_aggregation_enabled() || catalog.bitmap_key(r, rs[y.0], false)?.is_none()
                {
                    return Ok(None);
                }
                let (Some(pairs), Some(left)) = (
                    catalog.parallel_scan(t, false, false, 1)?,
                    catalog.parallel_scan(l, false, false, 1)?,
                ) else {
                    return Ok(None);
                };
                Strategy::Parallel {
                    pairs,
                    left,
                    right: right.storage,
                }
            }
        }
        Inner::Query(p) if p.output.len() == 2 && matches!(&p.root, Node { kind: OperatorKind::Projection { .. }, .. }) => {
            let Node { kind: OperatorKind::Projection {
                expressions: Projection::Expressions { items, .. },
                ..
            }, .. } = &p.root
            else {
                return Ok(None);
            };
            // Carry one representative input for each scalar key. The
            // expressions, not these representatives, define uniqueness.
            let source = |slot: InputSlot| {
                let ProjectionItem::Compute { expr, .. } = items.get(slot.0)? else {
                    return None;
                };
                let physical_expr::PhysicalExprKind::Call { arguments, .. } = expr.kind() else {
                    return None;
                };
                let mut fields = arguments.iter().filter(|expr| expr.input_slot().is_some());
                let field = fields.next()?;
                if fields.next().is_some() {
                    return None;
                }
                Some((
                    field.input_slot()?,
                    ColumnDesc::new(field.result_type().clone(), true),
                ))
            };
            let (Some(first), Some(second)) = (source(*a), source(*b)) else {
                return Ok(None);
            };
            Strategy::Computed {
                left: left.storage,
                inputs: [first, second],
            }
        }
        _ => return Ok(None),
    };
    let mut source_columns = Vec::new();
    inner.append_columns(&mut source_columns)?;
    Ok(Some(Path {
        pair_columns: [source_columns[a.0].clone(), source_columns[b.0].clone()],
        cache_column: inner.slots[b.0],
        strategy,
        keys: [*x, y, *a, *b],
        memoize: catalog.memoize_enabled(),
    }))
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
    Node::draft(OperatorKind::Projection {
        input: Box::new(input),
        expressions: Projection::from_items(
            slots
                .into_iter()
                .map(|i| ProjectionItem::Forward(InputSlot(i)))
                .collect(),
            0,
        ),
    })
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
    Node::draft(OperatorKind::Scan {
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
    })
}
fn grouped<T, I>(input: Node<T, I>, columns: &[ColumnDesc]) -> Node<T, I> {
    Node::draft(OperatorKind::Aggregate {
        input: Box::new(input),
        input_layout: Arc::new(RowLayout::new(columns.to_vec())),
        hashed: true,
        sets: vec![],
        keys: vec![key(InputSlot(0)), key(InputSlot(1))],
        expressions: vec![
            AggregateExpr::GroupKey(InputSlot(0)),
            AggregateExpr::GroupKey(InputSlot(1)),
        ],
    })
}
fn sort<T, I>(input: Node<T, I>, columns: &[ColumnDesc], keys: Vec<SortKey>) -> Node<T, I> {
    Node::draft(OperatorKind::Sort {
        input: Box::new(input),
        input_layout: Arc::new(RowLayout::new(columns.to_vec())),
        keys,
        presorted: 0,
        window_order: false,
    })
}
fn parallel<T, I>(
    input: Node<T, I>,
    scan: ParallelScan,
    columns: &[ColumnDesc],
    keys: Vec<SortKey>,
) -> Node<T, I> {
    let sorted = sort(input, columns, keys.clone());
    Node::draft(OperatorKind::Gather {
        mode: physical_plan::GatherMode::Ranges,
        input: Box::new(sorted),
        keys,
        // The leader merges sorted worker streams. Workers cover both unbounded tails.
        leader_end: None,
        splits: scan.splits,
    })
}

impl<T, I> Path<T, I> {
    pub(super) fn apply(
        self,
        outer: Node<T, I>,
        inner: Inner<T, I>,
        slots: &[Vec<u64>],
        mut columns: Vec<ColumnDesc>,
        spec: &mut ProjectionSpec<'_>,
        test: &crate::SubqueryTest,
    ) -> Result<Node<T, I>, Unsupported> {
        let Node { kind: OperatorKind::Join {
            outer,
            inner: Inner::Table(r),
            ..
        }, .. } = outer
        else {
            return Err(Unsupported);
        };
        let Node { kind: OperatorKind::Scan { table: l, access }, .. } = *outer else {
            return Err(Unsupported);
        };
        let [x, y, a, b] = self.keys;
        let nl = slots[0].len();
        let right_columns = columns.split_off(nl);
        let nr = right_columns.len();
        let pair_columns = self.pair_columns;
        let keys = vec![key(InputSlot(0)), key(InputSlot(1))];
        let prefix = if matches!(self.strategy, Strategy::Computed { .. }) {
            1
        } else {
            2
        };
        let crate::SubqueryTest::Quantified {
            left: Expr::Row(fields),
            ..
        } = test
        else {
            return Err(Unsupported);
        };
        for (i, (order, field)) in spec.order.iter().zip(fields).take(prefix).enumerate() {
            let expr = match &order.expression {
                Expr::OutputRef { index, .. } => {
                    &spec.projection.get(index.0).ok_or(Unsupported)?.expression
                }
                expr => expr,
            };
            if expr != field || order.descending || order.nulls_first {
                break;
            }
            spec.input_order.push(i);
        }
        let (pairs, left, right, bitmap) = match self.strategy {
            Strategy::Partitioned { leaves, random_page_cost } => {
                return partitioned(
                    leaves,
                    random_page_cost,
                    [x, y, a],
                    columns,
                    right_columns,
                    pair_columns[0].clone(),
                )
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
                    project(Node::draft(OperatorKind::Scan { table: l, access }), 0..nl),
                    left,
                    &columns,
                    vec![key(x)],
                );
                (pairs, left, right, true)
            }
            Strategy::Computed { left, inputs } => {
                let mut input = super::outer_node(inner);
                let Node { kind: OperatorKind::Projection {
                    expressions: Projection::Expressions { items, .. },
                    ..
                }, .. } = &mut input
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
                let pairs = Node::draft(OperatorKind::Aggregate {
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
                });
                let hash = Node::draft(OperatorKind::Join {
                    outer: Box::new(super::outer_node(Inner::Table(r))),
                    inner: query(pairs, layout.clone()),
                    method: JoinMethod::HashPairs {
                        keys: vec![(y, InputSlot(1))],
                        build_left: false,
                        widths: (nr, 4),
                    },
                    condition: condition(InnerReuse::Scan, false),
                });
                let mut output = right_columns;
                output.extend([layout[2].clone(), pair_columns[0].clone()]);
                let sorted = sort(
                    project(hash, (0..nr).chain([nr + 2, nr])),
                    &output,
                    vec![key(InputSlot(nr + 1))],
                );
                let join = Node::draft(OperatorKind::Join {
                    outer: Box::new(index(l, left)),
                    inner: query(sorted, output),
                    method: JoinMethod::Merge {
                        keys: vec![(x, InputSlot(nr + 1))],
                    },
                    condition: condition(InnerReuse::Scan, false),
                });
                return Ok(project(join, 0..nl + nr));
            }
        };
        let distinct = Node::draft(OperatorKind::Distinct {
            input: Box::new(pairs),
            keys,
            input_layout: Arc::new(RowLayout::new(pair_columns.to_vec())),
        });
        let merged = Node::draft(OperatorKind::Join {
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
        });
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
        let probe = Node::draft(OperatorKind::Scan {
            table: r,
            access: ScanAccess::Secondary {
                index: right,
                key: bound,
            },
        });
        let reuse = if self.memoize {
            InnerReuse::Memoize {
                slot,
                column: self.cache_column,
            }
        } else {
            InnerReuse::Scan
        };
        let join = Node::draft(OperatorKind::Join {
            outer: Box::new(merged),
            inner: query(probe, right_columns),
            condition: condition(reuse, true),
            method: JoinMethod::NestedLoop { probe: None },
        });
        Ok(project(join, 2..2 + nl + nr))
    }
}

/// If both members refer to the same range key, uniqueness can be
/// established independently in each non-overlapping leaf. Keep the
/// lookup key before the left row until after the final merge.
fn partitioned<T, I>(
    leaves: Vec<super::JoinPartition<T, I>>,
    random_page_cost: f64,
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
        let ordered = random_page_cost * (1. + (rows * 16. / 8192.).ceil()) + 0.015 * rows;
        let sorted = pages + rows * (0.01 + 0.005 * rows.log2());
        let keys = vec![key(InputSlot(0))];
        let input = if ordered <= sorted {
            let scan = Node::draft(OperatorKind::Scan {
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
            });
            project(scan, [a.0])
        } else {
            sort(
                project(super::outer_node(Inner::Table(leaf.keys)), [a.0]),
                key_layout.columns(),
                keys.clone(),
            )
        };
        let unique = Node::draft(OperatorKind::Distinct {
            input: Box::new(input),
            keys,
            input_layout: key_layout.clone(),
        });
        joins.push(Node::draft(OperatorKind::IndexNestedLoopJoin(IndexNestedLoopJoin {
            outer: Box::new(unique),
            inner: IndexProbe {
                table: leaf.left,
                index: leaf.left_index,
            },
            outer_slot: InputSlot(0),
            suffix: None,
            condition: condition(InnerReuse::Scan, false),
        })));
        scans.push(Node::draft(OperatorKind::Scan {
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
        }));
    }
    // Balance merge streams to avoid linear nesting with many leaves.
    let merge_key = InputSlot(1 + x.0);
    while joins.len() > 1 {
        let mut runs = joins.into_iter();
        joins = vec![];
        while let Some(first) = runs.next() {
            joins.push(match runs.next() {
                Some(second) => Node::draft(OperatorKind::MergeAppend {
                    children: Box::new([first, second]),
                    input_layout: layout.clone(),
                    keys: vec![key(merge_key)],
                }),
                None => first,
            })
        }
    }
    let root = Node::draft(OperatorKind::Join {
        outer: Box::new(joins.pop().ok_or(Unsupported)?),
        inner: query(Node::draft(OperatorKind::Append { children: scans }), right),
        method: JoinMethod::Merge {
            keys: vec![(merge_key, y)],
        },
        condition: condition(InnerReuse::Materialize, false),
    });
    Ok(project(root, 1..=width))
}
