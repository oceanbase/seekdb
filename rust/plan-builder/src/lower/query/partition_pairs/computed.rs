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

//! Match each equality operand to its own partition expression. Temporary
//! key columns are internal to the hash join, including for SELECT *.
use super::*;
use physical_expr::PhysicalExpr;
use physical_plan::{Projection, ProjectionItem as Item};
use std::sync::Arc;

pub(in super::super) mod chain;
pub(super) mod merge;
pub(super) mod semi;

pub(in super::super) struct Request {
    path: std::sync::Arc<optimizer::physical_planner::partition::computed::Pair>,
    pub(in super::super) columns: Vec<ColumnDesc>,
}

fn keyed<T, I>(
    table: T,
    width: usize,
    expr: &Arc<PhysicalExpr>,
    filters: &[Arc<PhysicalExpr>],
) -> Node<T, I> {
    let mut node = outer_node(Inner::Table(table));
    if !filters.is_empty() {
        node = Node::Filter {
            input: Box::new(node),
            predicates: physical_expr::ExpressionGroup::predicates(filters.to_vec()),
        };
    }
    with_key(node, width, expr)
}

fn with_key<T, I>(node: Node<T, I>, width: usize, expr: &Arc<PhysicalExpr>) -> Node<T, I> {
    let mut items = (0..width)
        .map(|i| Item::Forward(InputSlot(i)))
        .collect::<Vec<_>>();
    items.push(Item::Compute {
        expr: expr.clone(),
        result_type: expr.result_type().clone(),
    });
    Node::Projection {
        input: Box::new(node),
        expressions: Projection::from_items(items, 0),
    }
}

impl Request {
    pub(in super::super) fn new(
        path: std::sync::Arc<optimizer::physical_planner::partition::computed::Pair>,
    ) -> Self {
        Self {
            path,
            columns: vec![],
        }
    }
    pub(in super::super) fn apply<C: PlanCatalog>(
        self,
        catalog: &C,
        root: &mut Node<C::Table, C::Index>,
        slots: &[Vec<u64>],
        spec: &mut ProjectionSpec<'_>,
    ) -> Result<(), C::Error> {
        let [l, r] = slots else { return Ok(()) };
        let (x, y) = (l.len(), r.len());
        if self.columns.len() != x + y {
            return Ok(());
        }
        let Node::Join {
            outer,
            inner: Inner::Table(right),
            condition,
            ..
        } = &*root
        else {
            return Ok(());
        };
        if condition.lateral
            || condition.output != JoinOutput::Matches
            || condition.left_nulls.is_some()
            || !condition.on_probes.is_empty()
        {
            return Ok(());
        }
        let mut scan = outer.as_ref();
        while let Node::Filter { input, .. } = scan {
            scan = input
        }
        let Some(left) = shape::full_scan(scan) else {
            return Ok(());
        };
        let [a, b] = &self.path.keys;
        let left_key = PhysicalExprBuilder::join(vec![l]).expression(a)?;
        let right_key = PhysicalExprBuilder::join(vec![r]).expression(b)?;
        let mut columns = self.columns[x..].to_vec();
        columns.push(ColumnDesc::new(right_key.result_type().clone(), true));
        let layout = RowLayout::new(columns);
        let mut filters = [vec![], vec![]];
        for (i, tests) in self.path.filters.iter().enumerate() {
            let mut spaces = vec![&[][..]; 2];
            spaces[i] = &slots[i];
            let mut bindings = PhysicalExprBuilder::join(spaces);
            for test in tests {
                filters[i].push(bindings.predicate(test)?)
            }
        }
        let visible = (0..x)
            .chain(x + 1..x + 1 + y)
            .map(|i| Item::Forward(InputSlot(i)))
            .collect::<Vec<_>>();
        if let Some(appends) = &self.path.appends {
            let bind = |table, indices: &[usize]| {
                let children = indices
                    .iter()
                    .map(|&i| Ok(outer_node(Inner::Table(catalog.bind_leaf(table, i)?))))
                    .collect::<Result<Vec<_>, C::Error>>()?;
                Ok::<_, C::Error>(Node::Append { children })
            };
            let l = bind(left, &appends.inputs[0])?;
            let r = bind(right, &appends.inputs[1])?;
            let build_left = appends.build_left;
            let join = chain::keyed_hash(
                with_key(l, x, &left_key),
                with_key(r, y, &right_key),
                layout.columns().to_vec(),
                x + 1,
                vec![(InputSlot(x), InputSlot(y))],
                build_left,
                JoinKind::Inner,
            );
            *root = Node::Projection {
                input: Box::new(join),
                expressions: Projection::from_items(visible, 0),
            };
            spec.filter.clear();
            return Ok(());
        }
        let mut children = vec![];
        for leaf in &self.path.leaves {
            let left = catalog.bind_leaf(left, leaf.position)?;
            let right = catalog.bind_leaf(right, leaf.position)?;
            let outer = Box::new(keyed(left, x, &left_key, &filters[0]));
            let join = if let Some(index) = leaf.probe {
                let index = catalog.bind_index(&right, index)?;
                let Some(expr) =
                    super::super::lateral_join::remap(&right_key, &|i| Some(x + 1 + i))
                else {
                    return Ok(());
                };
                let mut items = (0..x + 1 + y)
                    .map(|i| Item::Forward(InputSlot(i)))
                    .collect::<Vec<_>>();
                items.push(Item::Compute {
                    result_type: expr.result_type().clone(),
                    expr,
                });
                let lookup = Node::IndexNestedLoopJoin(physical_plan::IndexNestedLoopJoin {
                    outer,
                    inner: physical_plan::IndexProbe {
                        table: right,
                        index,
                    },
                    outer_slot: InputSlot(x),
                    suffix: None,
                    condition: JoinCondition {
                        reuse: InnerReuse::Scan,
                        on_probes: vec![],
                        lateral: false,
                        parent_width: 0,
                        predicates: Default::default(),
                        output: JoinOutput::Matches,
                        left_nulls: None,
                    },
                });
                Node::Projection {
                    input: Box::new(lookup),
                    expressions: Projection::from_items(items, 0),
                }
            } else {
                Node::Join {
                    outer,
                    inner: Inner::Query(Box::new(PhysicalPlan {
                        root: keyed(right, y, &right_key, &filters[1]),
                        output: layout.clone(),
                    })),
                    method: JoinMethod::HashPairs {
                        keys: vec![(InputSlot(x), InputSlot(y))],
                        build_left: leaf.build_left,
                        widths: (x + 1, y + 1),
                    },
                    condition: JoinCondition {
                        reuse: InnerReuse::Scan,
                        on_probes: vec![],
                        lateral: false,
                        parent_width: 0,
                        predicates: Default::default(),
                        output: JoinOutput::Matches,
                        left_nulls: None,
                    },
                }
            };
            children.push(Node::Projection {
                input: Box::new(join),
                expressions: Projection::from_items(visible.clone(), 0),
            });
        }
        spec.filter.clear();
        *root = Node::Append { children };
        Ok(())
    }
}
