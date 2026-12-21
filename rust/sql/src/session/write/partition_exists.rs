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
use super::Access;
use crate::rows::BindingId;
use executor::plan::{
    Inner, InnerReuse, JoinCondition, JoinMethod, JoinOutput, PhysicalNode, PhysicalPlan,
    PrimaryKeySelection, PrimaryScan, ProbeKind, Projection, ProjectionItem, ScanAccess,
};
use query::{ColumnRef, Expr, Predicate, Query, RangeTableEntry};
use scalar::PhysicalExprKind as Kind;
use sql_types::RowLayout;

type Node = PhysicalNode<BindingId, catalog::Oid>;

pub(in crate::session) struct Names {
    pub target: Vec<u8>,
    pub inputs: Vec<Vec<u8>>,
}

pub(super) struct Request {
    width: usize,
    slot: usize,
    column: Expr,
    names: Names,
}

fn scan(node: &Node) -> Option<BindingId> {
    match node {
        Node::Scan {
            table,
            access: ScanAccess::Table(PrimaryScan::Serial(PrimaryKeySelection::Full)),
        } if !table.is_virtual() => Some(*table),
        _ => None,
    }
}

fn read(table: BindingId) -> Node {
    Node::Scan {
        table,
        access: ScanAccess::Table(PrimaryScan::Serial(PrimaryKeySelection::Full)),
    }
}

fn zero_columns(input: Node) -> PhysicalPlan<BindingId, catalog::Oid> {
    PhysicalPlan {
        root: Node::Projection {
            input: Box::new(input),
            expressions: Projection::Prefix(0),
        },
        output: RowLayout::new(vec![]),
    }
}

fn nested(outer: Node, inner: PhysicalPlan<BindingId, catalog::Oid>, lateral: bool) -> Node {
    Node::Join {
        outer: Box::new(outer),
        inner: Inner::Query(Box::new(inner)),
        method: JoinMethod::NestedLoop { probe: None },
        condition: JoinCondition {
            lateral,
            parent_width: 0,
            left_nulls: None,
            on_probes: vec![],
            predicates: vec![],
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
    }
}

// EXISTS does not consume the child targets. Drop only simple forwards,
// never effects, filters or an operator that can change cardinality.
fn independent(node: &Node) -> Option<Node> {
    if let Some(table) = scan(node) {
        return Some(read(table));
    }
    let Node::Join {
        outer,
        inner: Inner::Query(inner),
        method: JoinMethod::NestedLoop { probe: None },
        condition: c,
    } = node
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
        Node::Limit {
            input,
            count,
            offset,
        } => (input.as_ref(), Some((*count, *offset))),
        n => (n, None),
    };
    let Node::Projection {
        input,
        expressions:
            Projection::Expressions {
                items,
                memo_slots: 0,
            },
    } = input
    else {
        return None;
    };
    if items
        .iter()
        .any(|v| !matches!(v, ProjectionItem::Forward(_) | ProjectionItem::Constant(_)))
    {
        return None;
    }
    let Node::BindOuter { input } = input.as_ref() else {
        return None;
    };
    let mut child = zero_columns(Node::BindOuter {
        input: Box::new(read(scan(input)?)),
    });
    if let Some((count, offset)) = limit {
        child.root = Node::Limit {
            input: Box::new(child.root),
            count,
            offset,
        };
    }
    Some(nested(read(scan(outer)?), child, true))
}

impl Request {
    pub(super) fn choose(q: &Query<'_>, slots: Option<&[u64]>) -> Option<Self> {
        let [entry @ RangeTableEntry::Table(_)] = q.relations.as_slice() else {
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
        let mut inputs = vec![];
        for input in &probe.relations {
            inputs.push(input.visible_name().to_vec());
            if let RangeTableEntry::Derived { query, .. } = input {
                let [source] = query.relations.as_slice() else {
                    return None;
                };
                inputs.push(source.visible_name().to_vec());
            }
        }
        Some(Self {
            width: slots.len(),
            slot: slots.iter().position(|i| *i == id)?,
            column: Expr::Column(ColumnRef::Column(v.clone())),
            names: Names {
                target: entry.visible_name().to_vec(),
                inputs,
            },
        })
    }

    fn parts(
        &self,
        node: &Node,
    ) -> Option<(BindingId, Node, std::sync::Arc<scalar::PhysicalExpr>)> {
        let Node::Filter { input, predicates } = node else {
            return None;
        };
        let [flag] = predicates.as_slice() else {
            return None;
        };
        if flag.input_slot()?.0 != self.width {
            return None;
        }
        let Node::ScalarApply { outer, probes } = input.as_ref() else {
            return None;
        };
        let [probe] = probes.as_slice() else {
            return None;
        };
        if !matches!(probe.kind, ProbeKind::Exists) {
            return None;
        }
        let Node::Projection {
            input,
            expressions: Projection::Expressions { items, .. },
        } = &probe.input
        else {
            return None;
        };
        if !items.iter().all(|item| {
            matches!(
                item,
                ProjectionItem::Constant(_) | ProjectionItem::Forward(_)
            )
        }) {
            return None;
        }
        let Node::Filter { input, predicates } = input.as_ref() else {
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
        let Node::BindOuter { input } = input.as_ref() else {
            return None;
        };
        Some((scan(outer)?, independent(input)?, test.clone()))
    }

    pub(super) fn apply(
        self,
        access: &Access<'_>,
        node: &mut Node,
    ) -> error::Result<Option<Box<Names>>> {
        let Node::Projection {
            input,
            expressions: Projection::Expressions { items, .. },
        } = node
        else {
            return Ok(None);
        };
        if !items
            .iter()
            .all(|item| matches!(item,ProjectionItem::Forward(i) if i.0<self.width))
        {
            return Ok(None);
        }
        let Some((target, probe, test)) = self.parts(input) else {
            return Ok(None);
        };
        let scans = access.null_scans(&target, &self.column)?;
        if scans.is_empty() {
            return Ok(None);
        }
        let children = scans
            .into_iter()
            .map(|t| Node::Filter {
                input: Box::new(read(t)),
                predicates: vec![test.clone()],
            })
            .collect();
        **input = nested(Node::Append { children }, zero_columns(probe), false);
        Ok(Some(Box::new(self.names)))
    }
}
