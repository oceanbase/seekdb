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

//! When no complete partition key is available, both independent
//! appends must participate in one join. Never zip by leaf position.
use super::*;

use optimizer::physical_planner::partition::global::{Global, Local};
fn append<C: PlanCatalog>(
    catalog: &C,
    table: &C::Table,
    positions: &[usize],
) -> Result<Node<C::Table, C::Index>, C::Error> {
    let children = positions
        .iter()
        .map(|&i| Ok(outer_node(Inner::Table(catalog.bind_leaf(table, i)?))))
        .collect::<Result<Vec<_>, C::Error>>()?;
    Ok(Node::Append { children })
}

use physical_plan::{IndexSearch, Projection, ProjectionItem, ScanAccess};

mod star;

pub(in super::super) struct Request<'a> {
    path: &'a Global,
    middle: Vec<ColumnDesc>,
    last: Vec<ColumnDesc>,
}

fn columns<C: PlanCatalog>(catalog: &C, node: &LogicalOperator<'_>) -> Option<Vec<ColumnDesc>> {
    let LogicalOperator::Scan { table, .. } = node else {
        return None;
    };
    catalog.scan_layout(table)
}

impl<'a> Request<'a> {
    pub(in super::super) fn bind<C: PlanCatalog>(
        path: &'a Global,
        catalog: &C,
        node: &LogicalOperator<'_>,
    ) -> Option<Self> {
        let LogicalOperator::Join { left, right, .. } = node else {
            return None;
        };
        let last = columns(catalog, right)?;
        let middle = match path {
            Global::Range { .. } => vec![],
            _ => {
                let LogicalOperator::Join { right, .. } = left.as_ref() else {
                    return None;
                };
                columns(catalog, right)?
            }
        };
        Some(Self { path, middle, last })
    }

    pub(in super::super) fn apply<C: PlanCatalog>(
        self,
        catalog: &C,
        root: &mut Node<C::Table, C::Index>,
        slots: &[Vec<u64>],
        spec: &mut ProjectionSpec<'_>,
    ) -> Result<(), C::Error> {
        let slot = |i: usize, id: u64| slots.get(i)?.iter().position(|v| *v == id).map(InputSlot);
        let Some((prefix, right)) = computed::chain::split(root) else {
            return Ok(());
        };
        match self.path {
            Global::Outer(path) => {
                let Some((input, middle)) = computed::chain::split(prefix) else {
                    return Ok(());
                };
                let mut scan = input;
                while let Node::Filter { input, .. } = scan {
                    scan = input
                }
                let Some(left) = shape::full_scan(scan) else {
                    return Ok(());
                };
                if let Some(plan) = star::build(
                    path,
                    [self.middle, self.last],
                    catalog,
                    [left, middle, right],
                    slots,
                    spec,
                )? {
                    *root = plan;
                }
            }
            Global::Range {
                key,
                op,
                outer,
                probes,
            } => {
                let (Some(left), Some(slot)) = (shape::full_scan(prefix), slot(0, *key)) else {
                    return Ok(());
                };
                let inner = self.last;
                let op = *op;
                let outer = append(catalog, left, outer)?;
                let mut children = vec![];
                for &(position, index) in probes {
                    let table = catalog.bind_leaf(right, position)?;
                    let index = catalog.bind_index(&table, index)?;
                    children.push(Node::Scan {
                        table,
                        access: ScanAccess::Secondary {
                            index,
                            key: IndexSearch::OuterSigned {
                                slot,
                                comparison: op,
                            },
                        },
                    });
                }
                if children.is_empty() {
                    return Ok(());
                }
                *root = Node::Join {
                    outer: Box::new(outer),
                    inner: Inner::Query(Box::new(PhysicalPlan {
                        root: Node::Append { children },
                        output: RowLayout::new(inner.clone()),
                    })),
                    method: JoinMethod::NestedLoop { probe: None },
                    condition: JoinCondition {
                        output: JoinOutput::PreserveLeft {
                            null_width: inner.len(),
                        },
                        left_nulls: None,
                        reuse: InnerReuse::Scan,
                        on_probes: vec![],
                        predicates: Default::default(),
                        lateral: true,
                        parent_width: 0,
                    },
                };
            }
            Global::Star {
                ids,
                other,
                local,
                build_left,
            } => {
                let [a, b, c] = *ids;
                let (middle, last) = (self.middle, self.last);
                let [l, m, r] = slots else { return Ok(()) };
                let (x, y, z) = (l.len(), m.len(), r.len());
                if y != middle.len() || z != last.len() {
                    return Ok(());
                }
                let (Some(i), Some(j), Some(k)) = (slot(0, a), slot(1, b), slot(2, c)) else {
                    return Ok(());
                };
                let Some((first, second)) = sources(prefix, x, y) else {
                    return Ok(());
                };
                let other = append(catalog, second, other)?;
                let local = match local {
                    Local::Appends {
                        left,
                        right: positions,
                        build_left,
                    } => computed::chain::hash(
                        append(catalog, first, left)?,
                        append(catalog, right, positions)?,
                        last,
                        x,
                        (i, k),
                        *build_left,
                        JoinKind::Inner,
                    ),
                    Local::Aligned(leaves) => {
                        let mut children = Vec::with_capacity(leaves.len());
                        for &(position, build) in leaves {
                            children.push(computed::chain::hash(
                                outer_node(Inner::Table(catalog.bind_leaf(first, position)?)),
                                outer_node(Inner::Table(catalog.bind_leaf(right, position)?)),
                                last.clone(),
                                x,
                                (i, k),
                                build,
                                JoinKind::Inner,
                            ));
                        }
                        Node::Append { children }
                    }
                };
                let join = computed::chain::hash(
                    local,
                    other,
                    middle,
                    x + z,
                    (i, j),
                    *build_left,
                    JoinKind::Inner,
                );
                let items = (0..x)
                    .chain(x + z..x + z + y)
                    .chain(x..x + z)
                    .map(|s| ProjectionItem::Forward(InputSlot(s)))
                    .collect();
                *root = Node::Projection {
                    input: Box::new(join),
                    expressions: Projection::from_items(items, 0),
                };
                spec.filter.clear();
            }
        }
        Ok(())
    }
}

// An earlier join-order decision may have swapped the two scans. Accept
// only the exact permutation that puts all original columns back.
fn sources<T, I>(mut node: &Node<T, I>, x: usize, y: usize) -> Option<(&T, &T)> {
    while let Node::Filter { input, .. } = node {
        node = input
    }
    let (node, swap) = match shape::projection(node) {
        Some((input, items))
            if items.len() == x + y
                && items
                    .iter()
                    .zip((y..y + x).chain(0..y))
                    .all(|(v, i)| matches!(v,ProjectionItem::Forward(s) if s.0==i)) =>
        {
            (input, true)
        }
        _ => (node, false),
    };
    let (l, r) = computed::chain::split(node)?;
    let l = shape::full_scan(l)?;
    Some(if swap { (r, l) } else { (l, r) })
}
