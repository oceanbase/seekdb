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

//! Separate an outer-only NULL restriction from an EXISTS source.
//! Only the surviving target leaves need row locators. An inner lateral
//! reference is still local to the probe, not a dependency on the target.
use physical_plan::OperatorKind;
use physical_plan::{
    Inner, InnerReuse, JoinCondition, JoinMethod, JoinOutput, Operator, PhysicalPlan,
    PrimaryKeySelection, PrimaryScan, ProbeKind, Projection, ProjectionItem, ScanAccess,
};
use query::{ColumnRef, Expr, Predicate, Query, RangeTableEntry};
use physical_expr::PhysicalExprKind as Kind;
use sql_types::RowLayout;

type Node<T> = Operator<T, sql_types::Oid>;

pub struct Request {
    width: usize,
    slot: usize,
    column: Expr,
}

fn scan<T: Copy>(node: &Node<T>, stored: fn(&T) -> bool) -> Option<T> {
    match node {
        Node { kind: OperatorKind::Scan {
            table,
            access: ScanAccess::Table(PrimaryScan::Serial(PrimaryKeySelection::Full)),
        }, .. } if stored(table) => Some(*table),
        _ => None,
    }
}

fn read<T>(table: T) -> Node<T> {
    Node::draft(OperatorKind::Scan {
        table,
        access: ScanAccess::Table(PrimaryScan::Serial(PrimaryKeySelection::Full)),
    })
}

fn zero_columns<T>(input: Node<T>) -> PhysicalPlan<T, sql_types::Oid> {
    PhysicalPlan {
        root: Node::draft(OperatorKind::Projection {
            input: Box::new(input),
            expressions: Projection::Prefix(0),
        }),
        output: RowLayout::new(vec![]),
    }
}

fn nested<T>(outer: Node<T>, inner: PhysicalPlan<T, sql_types::Oid>, lateral: bool) -> Node<T> {
    Node::draft(OperatorKind::Join {
        outer: Box::new(outer),
        inner: Inner::Query(Box::new(inner)),
        method: JoinMethod::NestedLoop { probe: None },
        condition: JoinCondition {
            lateral,
            parent_width: 0,
            left_nulls: None,
            on_probes: vec![],
            predicates: Default::default(),
            reuse: if lateral {
                InnerReuse::Scan
            } else {
                InnerReuse::Materialize
            },
            output: if lateral {
                JoinOutput::Matches
            } else {
                JoinOutput::Semi
            },
        },
    })
}

// EXISTS does not consume the child targets. Drop only simple forwards,
// never effects, filters or an operator that can change cardinality.
fn independent<T: Copy>(node: &Node<T>, stored: fn(&T) -> bool) -> Option<Node<T>> {
    if let Some(table) = scan(node, stored) {
        return Some(read(table));
    }
    let Node { kind: OperatorKind::Join {
        outer,
        inner: Inner::Query(inner),
        method: JoinMethod::NestedLoop { probe: None },
        condition: c,
    }, .. } = node
    else {
        return None;
    };
    if !c.lateral
        || c.output != JoinOutput::Matches
        || c.left_nulls.is_some()
        || !c.predicates.is_empty()
        || !c.on_probes.is_empty()
    {
        return None;
    }
    let (input, limit) = match &inner.root {
        Node { kind: OperatorKind::Limit {
            input,
            count,
            offset,
        }, .. } => (input.as_ref(), Some((*count, *offset))),
        n => (n, None),
    };
    let Node { kind: OperatorKind::Projection {
        input,
        expressions:
            Projection::Expressions {
                items,
                memo_slots: 0,
                ..
            },
    }, .. } = input
    else {
        return None;
    };
    if items
        .iter()
        .any(|v| !matches!(v, ProjectionItem::Forward(_) | ProjectionItem::Constant(..)))
    {
        return None;
    }
    let Node { kind: OperatorKind::BindOuter { input }, .. } = input.as_ref() else {
        return None;
    };
    let mut child = zero_columns(Node::draft(OperatorKind::BindOuter {
        input: Box::new(read(scan(input, stored)?)),
    }));
    if let Some((count, offset)) = limit {
        child.root = Node::draft(OperatorKind::Limit {
            input: Box::new(child.root),
            count,
            offset,
        });
    }
    Some(nested(read(scan(outer, stored)?), child, true))
}

impl Request {
    pub fn choose(q: &Query<'_>, slots: Option<&[u64]>) -> Option<Self> {
        let [RangeTableEntry::Table(_)] = q.relations.as_slice() else {
            return None;
        };
        let [Predicate::Exists {
            query: Expr::Subquery { index: 0, .. },
            negated: false,
        }] = q.filter.as_slice()
        else {
            return None;
        };
        let [probe] = q.subqueries.as_slice() else {
            return None;
        };
        let [Predicate::NullTest {
            row_width: None,
            operand:
                Expr::OuterColumn {
                    levels: 1,
                    value: ColumnRef::Column(v),
                },
            negated: false,
        }] = probe.filter.as_slice()
        else {
            return None;
        };
        if v.relation.0 != 0 {
            return None;
        }
        let slots = slots?;
        let id = v.catalog_id()?.0;
        for input in &probe.relations {
            if let RangeTableEntry::Derived { query, .. } = input {
                if query.relations.len() != 1 {
                    return None;
                }
            }
        }
        Some(Self {
            width: slots.len(),
            slot: slots.iter().position(|i| *i == id)?,
            column: Expr::Column(ColumnRef::Column(v.clone())),
        })
    }

    fn parts<T: Copy>(
        &self,
        node: &Node<T>,
        stored: fn(&T) -> bool,
    ) -> Option<(T, Node<T>, std::sync::Arc<physical_expr::PhysicalExpr>)> {
        let Node { kind: OperatorKind::Filter { input, predicates }, .. } = node else {
            return None;
        };
        let [flag] = predicates.as_slice() else {
            return None;
        };
        if flag.input_slot()?.0 != self.width {
            return None;
        }
        let Node { kind: OperatorKind::ScalarApply { outer, probes }, .. } = input.as_ref() else {
            return None;
        };
        let [probe] = probes.as_slice() else {
            return None;
        };
        if !matches!(probe.kind, ProbeKind::Exists(_)) {
            return None;
        }
        let Node { kind: OperatorKind::Projection {
            input,
            expressions: Projection::Expressions { items, .. },
        }, .. } = &probe.input
        else {
            return None;
        };
        if !items.iter().all(|item| {
            matches!(
                item,
                ProjectionItem::Constant(..) | ProjectionItem::Forward(_)
            )
        }) {
            return None;
        }
        let Node { kind: OperatorKind::Filter { input, predicates }, .. } = input.as_ref() else {
            return None;
        };
        let [test] = predicates.as_slice() else {
            return None;
        };
        let Kind::IsNull(arg) = test.kind() else {
            return None;
        };
        if arg.input_slot()?.0 != self.slot {
            return None;
        }
        let Node { kind: OperatorKind::BindOuter { input }, .. } = input.as_ref() else {
            return None;
        };
        Some((
            scan(outer, stored)?,
            independent(input, stored)?,
            test.clone(),
        ))
    }

    pub fn apply<T: Copy, E>(
        self,
        plan: &mut crate::OptimizedPlan<'_, T, sql_types::Oid>,
        stored: fn(&T) -> bool,
        null_scans: impl FnOnce(T, &Expr) -> Result<Vec<T>, E>,
    ) -> Result<(), E> {
        let node = &mut plan.root;
        let Node { kind: OperatorKind::Projection {
            input,
            expressions: Projection::Expressions { items, .. },
        }, .. } = node
        else {
            return Ok(());
        };
        if !items
            .iter()
            .all(|item| matches!(item,ProjectionItem::Forward(i) if i.0<self.width))
        {
            return Ok(());
        }
        let Some((target, probe, test)) = self.parts(input, stored) else {
            return Ok(());
        };
        let scans = null_scans(target, &self.column)?;
        if scans.is_empty() {
            return Ok(());
        }
        let children = scans
            .into_iter()
            .map(|t| Node::draft(OperatorKind::Filter {
                input: Box::new(read(t)),
                predicates: physical_expr::ExpressionGroup::predicates(vec![test.clone()]),
            }))
            .collect();
        **input = nested(Node::draft(OperatorKind::Append { children }), zero_columns(probe), false);
        Ok(())
    }
}
