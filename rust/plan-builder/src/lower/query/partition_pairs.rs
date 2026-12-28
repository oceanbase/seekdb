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

//! Use a separate join for each aligned pair of range partitions.
use super::{
    LogicalOperator, PhysicalExprBuilder, PlanCatalog, ProjectionSpec, access, outer_node, product,
    shape,
};
use physical_expr::InputSlot;
use physical_plan::{
    Inner, InnerReuse, JoinCondition, JoinMethod, JoinOutput, Operator as Node, PhysicalPlan,
};
use query::{ColumnRef, Expr, JoinKind, Predicate, RelationIndex};
use sql_types::{ColumnDesc, RowLayout};

pub(super) mod computed;
pub(super) mod external;
pub(super) mod fractional;
pub(super) mod full_chain;
pub(super) mod global;
pub(super) mod grouped;
pub(super) mod membership;
pub(super) mod nested;
pub(super) mod ordered_key;
pub(super) mod probe;
pub(super) mod projected;
pub(super) mod record;

fn whole_row(e: &Expr) -> bool {
    matches!(
        e,
        Expr::Call {
            function: query::Function::WholeRow(..),
            ..
        }
    ) || e.any_child(whole_row)
}

use optimizer::physical_planner::join::fractional::plain_scan;
use optimizer::physical_planner::partition::Aligned;
pub(super) struct Path {
    path: std::sync::Arc<Aligned>,
    pub(super) columns: Vec<ColumnDesc>,
}
impl Path {
    pub(super) fn new(path: std::sync::Arc<Aligned>) -> Self {
        Self {
            path,
            columns: vec![],
        }
    }

    fn filtered_rows<C: PlanCatalog>(
        catalog: &C,
        table: &C::Table,
        tests: &[Predicate],
        mut rows: f32,
    ) -> Result<f32, C::Error> {
        for p in tests {
            let divisor = match p {
                Predicate::Compare {
                    operator,
                    left,
                    right,
                    ..
                } if operator.operation() == Some(query::Comparison::Eq) => {
                    let id = match (left, right) {
                        (Expr::Column(ColumnRef::Column(v)), Expr::SignedInteger { .. })
                        | (Expr::SignedInteger { .. }, Expr::Column(ColumnRef::Column(v))) => {
                            v.catalog_id()
                        }
                        _ => None,
                    };
                    match id {
                        Some(id) => catalog.leaf_key(table, id.0)?.0.unwrap_or(200.),
                        None => 200.,
                    }
                }
                _ => 3.,
            };
            rows = (rows / divisor.max(1.)).max(1.);
        }
        Ok(rows)
    }

    pub(super) fn apply<C: PlanCatalog>(
        self,
        catalog: &C,
        root: &mut Node<C::Table, C::Index>,
        slots: &[Vec<u64>],
        spec: &mut ProjectionSpec<'_>,
    ) -> Result<(), C::Error> {
        let [l, r, tails @ ..] = slots else {
            return Ok(());
        };
        if tails.len() != self.path.chain.len()
            || self.columns.len() != slots.iter().map(Vec::len).sum::<usize>()
        {
            return Ok(());
        }
        // Walk the physical spine without changing it. If even one edge
        // cannot be paired, the original complete join remains executable.
        let mut prefix = &*root;
        let mut extensions = Vec::new();
        for _ in &self.path.chain {
            let Node::Join {
                outer,
                inner: Inner::Table(table),
                condition,
                ..
            } = prefix
            else {
                return Ok(());
            };
            if !matches!(condition.output, JoinOutput::PreserveLeft { .. })
                || condition.lateral
                || condition.left_nulls.is_some()
                || !condition.on_probes.is_empty()
            {
                return Ok(());
            }
            extensions.push(table);
            prefix = outer;
        }
        let Node::Join {
            outer,
            inner: Inner::Table(right),
            condition,
            ..
        } = prefix
        else {
            return Ok(());
        };
        if condition.lateral
            || !condition.on_probes.is_empty()
            || matches!(condition.output, JoinOutput::Semi | JoinOutput::Anti)
        {
            return Ok(());
        }
        let mut scan = outer.as_ref();
        while let Node::Filter { input, .. } = scan {
            scan = input
        }
        let Node::Scan { table: left, .. } = scan else {
            return Ok(());
        };
        let [a, b] = self.path.equalities[0];
        let (Some(x), Some(y)) = (
            l.iter().position(|id| *id == a),
            r.iter().position(|id| *id == b),
        ) else {
            return Ok(());
        };
        let mut predicates = [vec![], vec![]];
        for (i, tests) in self.path.local.iter().enumerate() {
            let mut spaces = vec![&[][..]; 2];
            spaces[i] = &slots[i];
            let mut bindings = PhysicalExprBuilder::join(spaces);
            for p in tests {
                predicates[i].push(bindings.predicate(p)?)
            }
        }
        let scan = |i: usize, table| {
            let node = outer_node(Inner::Table(table));
            if predicates[i].is_empty() {
                node
            } else {
                Node::Filter {
                    input: Box::new(node),
                    predicates: physical_expr::ExpressionGroup::predicates(predicates[i].clone()),
                }
            }
        };
        let hash = |outer, inner, build_left| Node::Join {
            outer: Box::new(outer),
            inner: Inner::Query(Box::new(PhysicalPlan {
                root: inner,
                output: RowLayout::new(self.columns[l.len()..l.len() + r.len()].to_vec()),
            })),
            method: JoinMethod::HashPairs {
                keys: vec![(InputSlot(x), InputSlot(y))],
                build_left,
                widths: (l.len(), r.len()),
            },
            condition: JoinCondition {
                reuse: InnerReuse::Scan,
                on_probes: vec![],
                lateral: false,
                parent_width: 0,
                predicates: Default::default(),
                output: condition.output,
                left_nulls: condition.left_nulls,
            },
        };
        let mut left_children = Vec::new();
        let mut right_children = Vec::new();
        let mut children = Vec::new();
        for leaf in &self.path.leaves {
            let left = catalog.bind_leaf(left, leaf.position)?;
            let right = catalog.bind_leaf(right, leaf.position)?;
            if let Some(index) = leaf.probe {
                let reverse = self.path.kind == JoinKind::Right;
                let (outer, table, slot, width) = if reverse {
                    (scan(1, right), left, y, l.len())
                } else {
                    (scan(0, left), right, x, r.len())
                };
                let index = catalog.bind_index(&table, index)?;
                children.push(probe(
                    outer,
                    table,
                    index,
                    slot,
                    width,
                    reverse.then_some(r.len()),
                ));
            } else if self.path.parent.is_some() {
                left_children.push(scan(0, left));
                right_children.push(scan(1, right));
            } else {
                children.push(hash(scan(0, left), scan(1, right), leaf.build_left));
            }
        }
        if let Some(build_left) = self.path.parent {
            children.push(hash(
                Node::Append {
                    children: left_children,
                },
                Node::Append {
                    children: right_children,
                },
                build_left,
            ));
        }
        // Each added relation must partition on the strict equality
        // with a previous input. Keep the actual source slot: replacing
        // a nullable key by an earlier preserved key would invent matches.
        let mut width = l.len() + r.len();
        for ((link, table), right_slots) in self
            .path
            .chain
            .iter()
            .zip(extensions.into_iter().rev())
            .zip(tails)
        {
            let pairs = link
                .positions
                .iter()
                .map(|position| catalog.bind_leaf(table, *position))
                .collect::<Result<Vec<_>, _>>()?;
            let (Some(a), Some(b)) = (
                slots[link.source].iter().position(|k| *k == link.keys[0]),
                right_slots.iter().position(|k| *k == link.keys[1]),
            ) else {
                return Ok(());
            };
            let probe = slots[..link.source].iter().map(Vec::len).sum::<usize>() + a;
            let n = right_slots.len();
            children = children
                .into_iter()
                .zip(pairs)
                .map(|(outer, inner)| Node::Join {
                    outer: Box::new(outer),
                    inner: Inner::Query(Box::new(PhysicalPlan {
                        root: outer_node(Inner::Table(inner)),
                        output: RowLayout::new(self.columns[width..width + n].to_vec()),
                    })),
                    method: JoinMethod::HashPairs {
                        keys: vec![(InputSlot(probe), InputSlot(b))],
                        build_left: false,
                        widths: (width, n),
                    },
                    condition: JoinCondition {
                        reuse: InnerReuse::Scan,
                        on_probes: vec![],
                        lateral: false,
                        parent_width: 0,
                        predicates: Default::default(),
                        output: JoinOutput::PreserveLeft { null_width: n },
                        left_nulls: None,
                    },
                })
                .collect();
            width += n;
        }
        *root = if children.len() == 1 {
            children.remove(0)
        } else {
            Node::Append { children }
        };
        spec.filter.clear();
        if self.path.kind == JoinKind::Inner && !spec.distinct && spec.group_keys.is_empty() {
            dedup_keys(spec, &self.path.equalities);
        }
        Ok(())
    }
}

fn dedup_keys(spec: &mut ProjectionSpec<'_>, equalities: &[[u64; 2]]) {
    dedup_join_order(spec, equalities, 1);
}

fn dedup_join_order(spec: &mut ProjectionSpec<'_>, equalities: &[[u64; 2]], right: usize) {
    // Equalities hold for matched input rows. A grouping set can
    // replace just one of the equal keys with NULL before ORDER BY.
    if spec.distinct || !spec.group_sets.is_empty() {
        return;
    }
    for &[lhs, rhs] in equalities {
        let mut seen = false;
        spec.order.retain(|term| {
            let expr = match &term.expression {
                Expr::OutputRef { index, .. } => {
                    spec.projection.get(index.0).map(|t| &t.expression)
                }
                e => Some(e),
            };
            if let Some(Expr::Column(ColumnRef::Column(v))) = expr {
                if v.catalog_id().is_some_and(|id| {
                    (v.relation.0 == 0 && id.0 == lhs) || (v.relation.0 == right && id.0 == rhs)
                }) {
                    return !std::mem::replace(&mut seen, true);
                }
            }
            true
        });
    }
}

fn probe<T, I>(
    outer: Node<T, I>,
    table: T,
    index: I,
    key: usize,
    width: usize,
    reverse: Option<usize>,
) -> Node<T, I> {
    use physical_plan::{IndexNestedLoopJoin, IndexProbe, Projection, ProjectionItem};
    let join = Node::IndexNestedLoopJoin(IndexNestedLoopJoin {
        inner: IndexProbe { table, index },
        outer: Box::new(outer),
        outer_slot: InputSlot(key),
        suffix: None,
        condition: JoinCondition {
            reuse: InnerReuse::Scan,
            on_probes: vec![],
            lateral: false,
            parent_width: 0,
            predicates: Default::default(),
            output: JoinOutput::PreserveLeft { null_width: width },
            left_nulls: None,
        },
    });
    let Some(offset) = reverse else { return join };
    let items = (offset..offset + width)
        .chain(0..offset)
        .map(|i| ProjectionItem::Forward(InputSlot(i)))
        .collect();
    Node::Projection {
        input: Box::new(join),
        expressions: Projection::from_items(items, 0),
    }
}

/// Balance presorted partition streams so execution stack usage grows logarithmically.
pub(super) fn merge<T, I>(
    mut children: Vec<Node<T, I>>,
    sort: physical_plan::SortKey,
    layout: &std::sync::Arc<RowLayout>,
) -> Node<T, I> {
    while children.len() > 1 {
        let mut iter = children.into_iter();
        children = vec![];
        while let Some(a) = iter.next() {
            children.push(match iter.next() {
                None => a,
                Some(b) => Node::MergeAppend {
                    children: Box::new([a, b]),
                    keys: vec![sort],
                    input_layout: layout.clone(),
                },
            })
        }
    }
    children.pop().unwrap()
}
