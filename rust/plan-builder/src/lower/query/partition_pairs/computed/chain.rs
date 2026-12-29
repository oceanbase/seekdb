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

//! Attach an expression-partitioned third table to a column-key join.
//! For (A LEFT B) RIGHT C the preserved input is C. Join it to A
//! first and only look up B with a surviving A key.
use super::*;
use physical_plan::{IndexNestedLoopJoin, IndexProbe};

pub(in super::super::super) mod group;

pub(in super::super::super) struct Request {
    path: std::sync::Arc<optimizer::physical_planner::partition::computed::Chain>,
    pub(in super::super::super) columns: Vec<ColumnDesc>,
}

fn table<T, I>(mut node: &Node<T, I>) -> Option<&T> {
    while let Node::Filter { input, .. } = node {
        node = input
    }
    shape::full_scan(node)
}

pub(in super::super) fn split<T, I>(mut node: &Node<T, I>) -> Option<(&Node<T, I>, &T)> {
    while let Node::Filter { input, .. } = node {
        node = input
    }
    let Node::Join {
        outer,
        inner: Inner::Table(t),
        condition,
        ..
    } = node
    else {
        return None;
    };
    if condition.lateral || condition.parent_width != 0 || !condition.on_probes.is_empty() {
        return None;
    }
    Some((outer, t))
}

pub(in super::super) fn filtered<T, I>(table: T, tests: &[Arc<PhysicalExpr>]) -> Node<T, I> {
    let n = outer_node(Inner::Table(table));
    if tests.is_empty() {
        n
    } else {
        Node::Filter {
            input: Box::new(n),
            predicates: physical_expr::ExpressionGroup::predicates(tests.to_vec()),
        }
    }
}

fn condition<T, I>(output: JoinOutput, left_nulls: Option<usize>) -> JoinCondition<T, I> {
    JoinCondition {
        output,
        left_nulls,
        lateral: false,
        parent_width: 0,
        on_probes: vec![],
        predicates: Default::default(),
        reuse: InnerReuse::Scan,
    }
}

pub(in super::super) fn hash<T, I>(
    left: Node<T, I>,
    right: Node<T, I>,
    columns: Vec<ColumnDesc>,
    width: usize,
    keys: (InputSlot, InputSlot),
    build_left: bool,
    kind: JoinKind,
) -> Node<T, I> {
    keyed_hash(left, right, columns, width, vec![keys], build_left, kind)
}

pub(in super::super) fn keyed_hash<T, I>(
    left: Node<T, I>,
    right: Node<T, I>,
    columns: Vec<ColumnDesc>,
    width: usize,
    keys: Vec<(InputSlot, InputSlot)>,
    build_left: bool,
    kind: JoinKind,
) -> Node<T, I> {
    let n = columns.len();
    let output = if matches!(kind, JoinKind::Left | JoinKind::Full) {
        JoinOutput::PreserveLeft { null_width: n }
    } else {
        JoinOutput::Matches
    };
    Node::Join {
        outer: Box::new(left),
        inner: Inner::Query(Box::new(PhysicalPlan {
            root: right,
            output: RowLayout::new(columns),
        })),
        condition: condition(
            output,
            matches!(kind, JoinKind::Right | JoinKind::Full).then_some(width),
        ),
        method: JoinMethod::HashPairs {
            keys,
            widths: (width, n),
            build_left,
        },
    }
}

impl Request {
    pub(in super::super::super) fn new(
        path: std::sync::Arc<optimizer::physical_planner::partition::computed::Chain>,
    ) -> Self {
        Self {
            path,
            columns: vec![],
        }
    }
    pub(in super::super::super) fn apply<C: PlanCatalog>(
        self,
        catalog: &C,
        root: &mut Node<C::Table, C::Index>,
        slots: &[Vec<u64>],
        spec: &mut ProjectionSpec<'_>,
    ) -> Result<(), C::Error> {
        let [l, r, t] = slots else { return Ok(()) };
        let (x, y, z) = (l.len(), r.len(), t.len());
        if self.columns.len() != x + y + z {
            return Ok(());
        }
        let Some((pair, third)) = split(root) else {
            return Ok(());
        };
        let Some((first, second)) = split(pair) else {
            return Ok(());
        };
        let Some(first) = table(first) else {
            return Ok(());
        };
        let [a, b] = self.path.ids;
        let (Some(i), Some(j)) = (
            l.iter().position(|c| *c == a),
            r.iter().position(|c| *c == b),
        ) else {
            return Ok(());
        };
        let (i, j) = (InputSlot(i), InputSlot(j));
        let right_key = &self.path.keys[1];
        let right = self.path.kind == JoinKind::Right;
        let mut spaces = vec![&[][..]; 3];
        let selected = if right { 2 } else { 0 };
        spaces[selected] = &slots[selected];
        let mut bindings = PhysicalExprBuilder::join(spaces);
        let tests = self
            .path
            .filters
            .iter()
            .map(|p| bindings.predicate(p))
            .collect::<Result<Vec<_>, _>>()?;
        let check = PhysicalExprBuilder::join(vec![l, r, t]).predicate(&self.path.link)?;
        let computed = PhysicalExprBuilder::join(vec![t]).expression(right_key)?;
        let mut computed_layout = self.columns[x + y..].to_vec();
        computed_layout.push(ColumnDesc::new(computed.result_type().clone(), true));
        let mut children = Vec::new();
        for leaf in &self.path.leaves {
            let left = catalog.bind_leaf(first, leaf.pair)?;
            let middle = catalog.bind_leaf(second, leaf.pair)?;
            let last = catalog.bind_leaf(third, leaf.last)?;
            if self.path.merge {
                children.push(merge::preserved(
                    [left, middle, last],
                    [
                        &self.columns[..x],
                        &self.columns[x..x + y],
                        &computed_layout,
                    ],
                    [i, j, InputSlot(z)],
                    &computed,
                    &tests,
                ));
                continue;
            }
            if right {
                let index =
                    catalog.bind_index(&middle, leaf.index.ok_or(optimizer::Unsupported)?)?;
                let local = hash(
                    filtered(left, &[]),
                    keyed(last, z, &computed, &tests),
                    computed_layout.clone(),
                    x,
                    (i, InputSlot(z)),
                    leaf.build_prefix,
                    JoinKind::Right,
                );
                let join = Node::IndexNestedLoopJoin(IndexNestedLoopJoin {
                    outer: Box::new(local),
                    inner: IndexProbe {
                        table: middle,
                        index,
                    },
                    outer_slot: i,
                    suffix: None,
                    condition: condition(JoinOutput::PreserveLeft { null_width: y }, None),
                });
                let start = x + z + 1;
                let items = (0..x)
                    .chain(start..start + y)
                    .chain(x..x + z)
                    .map(|k| Item::Forward(InputSlot(k)))
                    .collect();
                children.push(Node::Projection {
                    input: Box::new(join),
                    expressions: Projection::from_items(items, 0),
                });
                continue;
            }
            let prefix = hash(
                filtered(left, &tests),
                filtered(middle, &[]),
                self.columns[x..x + y].to_vec(),
                x,
                (i, j),
                leaf.build_left,
                self.path.kind,
            );
            if let Some(index) = leaf.index {
                let index = catalog.bind_index(&last, index)?;
                let mut on = condition(JoinOutput::Matches, None);
                on.predicates.push_predicate(check.clone());
                children.push(Node::IndexNestedLoopJoin(IndexNestedLoopJoin {
                    outer: Box::new(prefix),
                    inner: IndexProbe { table: last, index },
                    outer_slot: InputSlot(x + j.0),
                    suffix: None,
                    condition: on,
                }));
                continue;
            }
            let hash = hash(
                prefix,
                keyed(last, z, &computed, &[]),
                computed_layout.clone(),
                x + y,
                (i, InputSlot(z)),
                leaf.build_prefix,
                self.path.kind,
            );
            children.push(Node::Projection {
                input: Box::new(hash),
                expressions: Projection::Prefix(x + y + z),
            });
        }
        *root = Node::Append { children };
        spec.filter.clear();
        if self.path.kind == JoinKind::Inner && !spec.distinct && spec.group_keys.is_empty() {
            super::super::dedup_keys(spec, &[self.path.ids]);
        }
        Ok(())
    }
}
