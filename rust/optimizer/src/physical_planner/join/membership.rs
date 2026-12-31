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

//! Positive membership against a single materialized key. Plan both sides
//! before opening either scan. Only a declared order survives the CTE fence.
use physical_plan::OperatorKind;
use super::super::shape;
use physical_plan::{
    AggregateExpr, IndexSearch, Inner, InnerReuse, JoinCondition, JoinMethod, JoinOutput,
    Operator, PhysicalPlan, PrimaryKeySelection, PrimaryScan, Projection, ProjectionItem,
    ScanAccess, SortKey, SubqueryTest, TupleSearch,
};
use physical_expr::InputSlot;
use sql_types::{ColumnDesc, Oid, RowLayout};
use std::mem;
type Node<T> = Operator<T, Oid>;

pub struct Path {
    pub index: Oid,
    pub rows: f32,
}

pub enum Producer<'a, T> {
    Read(&'a mut Node<T>),
    Insert,
}

/// Access to the two independently authorized binding sets.
pub trait Catalog<T> {
    fn common(&self, table: &T) -> bool;
    fn covering(&self, producer: bool, table: &T, slot: InputSlot) -> Option<Path>;
    fn layout(&self, table: &T) -> Option<RowLayout>;
}

pub struct Methods {
    pub hash: bool,
    pub merge: bool,
    pub probe: bool,
}

impl Path {
    fn full_scan(&self) -> ScanAccess<Oid> {
        ScanAccess::Secondary {
            index: self.index,
            key: IndexSearch::Tuple(TupleSearch {
                heap: None,
                comparison: sql_types::postgres::Comparison::Eq,
                bound: Vec::new(),
                bitmap: false,
            }),
        }
    }
}

fn projection<T>(node: &Node<T>) -> Option<(&Node<T>, InputSlot, bool)> {
    let (node, ordered) = match node {
        Node { kind: OperatorKind::Sort { input, keys, .. }, .. } if matches!(keys.as_slice(),[key] if !key.descending && !key.nulls_first && key.slot.0==0) => {
            (input.as_ref(), true)
        }
        _ => (node, false),
    };
    let Node { kind: OperatorKind::Projection {
        input,
        expressions: Projection::Expressions { items, .. },
    }, .. } = node
    else {
        return None;
    };
    let [ProjectionItem::Forward(slot)] = items.as_slice() else {
        return None;
    };
    Some((input, *slot, ordered))
}

fn filter<T>(root: &mut Node<T>) -> Option<&mut Node<T>> {
    let Node { kind: OperatorKind::Aggregate {
        keys, input, sets, ..
    }, .. } = root
    else {
        return None;
    };
    if !keys.is_empty() || !sets.is_empty() {
        return None;
    }
    let Node { kind: OperatorKind::Projection {
        input,
        expressions: Projection::Prefix(0),
    }, .. } = input.as_mut()
    else {
        return None;
    };
    Some(input)
}

enum Strategy {
    Hash,
    Merge,
    Probe(RowLayout),
}

pub fn plan<T: Copy>(
    catalog: &impl Catalog<T>,
    methods: Methods,
    column: &ColumnDesc,
    producer: Producer<'_, T>,
    main: &mut crate::OptimizedPlan<'_, T, Oid>,
) -> Option<()> {
    let node = filter(&mut main.root)?;
    let Node { kind: OperatorKind::SubqueryFilter {
        outer,
        inner: Inner::Table(table),
        predicates,
        test:
            SubqueryTest::Quantified {
                comparison,
                any: true,
                membership: Some((left, right)),
                ..
            },
        ..
    }, .. } = node
    else {
        return None;
    };
    if !predicates.is_empty() || right.0 != 0 || !catalog.common(table) {
        return None;
    }
    let base = shape::full_scan(outer)?;
    let path = catalog.covering(false, base, *left)?;
    let strategy = match producer {
        Producer::Read(root) => {
            let (scan, slot, ordered) = projection(root)?;
            let input = catalog.covering(true, shape::full_scan(scan)?, slot)?;
            // Compare a traversal per materialized key to scanning
            // the preserved side. Duplicates can only reduce probes.
            let probes = input.rows.max(1.0) * (path.rows.max(2.0).log2() + 1.0);
            let strategy = if probes < path.rows && methods.probe {
                Strategy::Probe(catalog.layout(base)?)
            } else if ordered && methods.merge {
                Strategy::Merge
            } else if methods.hash {
                Strategy::Hash
            } else {
                return None;
            };
            if ordered {
                let Node { kind: OperatorKind::Sort { input, .. }, .. } = mem::replace(root, Node::draft(OperatorKind::OneRow)) else {
                    unreachable!()
                };
                *root = *input;
            }
            let Node { kind: OperatorKind::Projection { input: child, .. }, .. } = root else {
                unreachable!()
            };
            let Node { kind: OperatorKind::Scan { access, .. }, .. } = child.as_mut() else {
                unreachable!()
            };
            *access = input.full_scan();
            strategy
        }
        Producer::Insert if methods.probe && path.rows > 1.0 => {
            Strategy::Probe(catalog.layout(base)?)
        }
        _ => return None,
    };
    let mut condition = JoinCondition {
        reuse: InnerReuse::Scan,
        on_probes: Vec::new(),
        lateral: false,
        parent_width: 0,
        predicates: physical_expr::ExpressionGroup::predicates(vec![comparison.clone()]),
        output: JoinOutput::Semi,
        left_nulls: None,
    };
    *node = match strategy {
        Strategy::Probe(layout) => {
            // Reverse the join after eliminating repeated search keys.
            // Index hits preserve all duplicates from the original outer.
            condition.output = JoinOutput::Matches;
            condition.predicates = Default::default();
            let distinct = Node::draft(OperatorKind::Aggregate {
                hashed: true,
                input: Box::new(Node::draft(OperatorKind::Scan {
                    table: *table,
                    access: ScanAccess::Table(PrimaryScan::Serial(PrimaryKeySelection::Full)),
                })),
                input_layout: sql_types::RowLayout::new(vec![column.clone()]).into(),
                keys: vec![SortKey {
                    slot: *right,
                    descending: false,
                    nulls_first: false,
                    comparison: Default::default(),
                }],
                sets: Vec::new(),
                expressions: vec![AggregateExpr::GroupKey(*right)],
            });
            condition.lateral = true;
            let probe = Node::draft(OperatorKind::Scan {
                table: *base,
                access: ScanAccess::Secondary {
                    index: path.index,
                    key: IndexSearch::Outer {
                        slot: *right,
                        position: 0,
                        covered: true,
                    },
                },
            });
            Node::draft(OperatorKind::Join {
                condition,
                outer: Box::new(distinct),
                inner: Inner::Query(Box::new(PhysicalPlan {
                    root: probe,
                    output: layout,
                })),
                method: JoinMethod::NestedLoop { probe: None },
            })
        }
        _ => {
            let method = match strategy {
                Strategy::Hash => JoinMethod::Hash {
                    outer: vec![*left],
                    inner: *right,
                },
                _ => JoinMethod::Merge {
                    keys: vec![(*left, *right)],
                },
            };
            Node::draft(OperatorKind::Join {
                outer: Box::new(Node::draft(OperatorKind::Scan {
                    table: *base,
                    access: path.full_scan(),
                })),
                inner: Inner::Table(*table),
                method,
                condition,
            })
        }
    };
    Some(())
}
