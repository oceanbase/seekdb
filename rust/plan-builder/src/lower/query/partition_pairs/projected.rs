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

//! Partition an outer join of projected scans. Reproduce each input
//! projection below null extension, and the WHERE tests above it.
use super::*;
use physical_expr::PhysicalExpr;
use physical_plan::{Projection, ProjectionItem};
use std::sync::Arc;

mod chain;
pub(in super::super) mod empty;
pub(in super::super) mod levels;
pub(in super::super) mod multi;
pub(in super::super) mod pruned;

use optimizer::physical_planner::partition::projected::{Continuation, Pair};
pub(in super::super) struct Request<'a> {
    path: &'a Pair,
    continuation: Option<&'a Continuation>,
    keys: (InputSlot, InputSlot),
}

struct Scan<'a, T> {
    table: &'a T,
    projection: &'a Projection,
    filters: &'a [Arc<PhysicalExpr>],
    above: &'a [Arc<PhysicalExpr>],
}

impl<'a, T> Scan<'a, T> {
    fn read<I>(node: &'a Node<T, I>, slot: usize) -> Option<Self> {
        let (node, above) = match node {
            Node::Filter { input, predicates } => (input.as_ref(), predicates.as_slice()),
            n => (n, &[][..]),
        };
        let Node::Projection {
            input,
            expressions: projection,
        } = node
        else {
            return None;
        };
        let items = shape::unmemoized_items(projection)?;
        if !matches!(items.get(slot)?, ProjectionItem::Forward(_))
            || items
                .iter()
                .any(|item| matches!(item, ProjectionItem::Compute { .. }))
        {
            return None;
        }
        let (scan, filters) = match input.as_ref() {
            Node::Filter { input, predicates } => (input.as_ref(), predicates.as_slice()),
            n => (n, &[][..]),
        };
        let table = shape::full_scan(scan)?;
        Some(Self {
            table,
            projection,
            filters,
            above,
        })
    }
    fn branch<I>(&self, table: T) -> Node<T, I> {
        let mut node = outer_node(Inner::Table(table));
        if !self.filters.is_empty() {
            node = Node::Filter {
                input: Box::new(node),
                predicates: physical_expr::ExpressionGroup::predicates(self.filters.to_vec()),
            };
        }
        node = Node::Projection {
            input: Box::new(node),
            expressions: self.projection.clone(),
        };
        if self.above.is_empty() {
            node
        } else {
            Node::Filter {
                input: Box::new(node),
                predicates: physical_expr::ExpressionGroup::predicates(self.above.to_vec()),
            }
        }
    }
}

impl<'a> Request<'a> {
    pub(in super::super) fn new(path: &'a Pair) -> Self {
        Self {
            path,
            continuation: path.continuation.as_ref(),
            keys: (InputSlot(path.keys.0), InputSlot(path.keys.1)),
        }
    }
    pub(in super::super) fn apply<C: PlanCatalog>(
        self,
        catalog: &C,
        root: &mut Node<C::Table, C::Index>,
    ) -> Result<(), C::Error> {
        if !self.path.merge {
            return self.rewrite_join(catalog, root);
        }
        if self.continuation.is_some() {
            return Ok(());
        }
        let incremental = self.path.incremental;
        self.rewrite_join(catalog, root)?;
        // A merge left join preserves the order of its left input only.
        // Use that prefix when a subsequent sort includes nullable columns.
        let Node::Sort {
            input,
            keys,
            presorted,
            window_order: false,
            ..
        } = root
        else {
            return Ok(());
        };
        let Some(first) = keys.first() else {
            return Ok(());
        };
        if *presorted != 0
            || keys.len() < 2
            || first.descending
            || first.nulls_first
            || !matches!(first.comparison, sql_types::query::SortComparison::Default)
        {
            return Ok(());
        }
        let Node::Projection {
            input,
            expressions: Projection::Expressions { items, .. },
        } = input.as_ref()
        else {
            return Ok(());
        };
        let Node::Join {
            outer,
            method: JoinMethod::Merge { keys },
            condition,
            ..
        } = input.as_ref()
        else {
            return Ok(());
        };
        if matches!(condition.output, JoinOutput::PreserveLeft { .. })
            && condition.left_nulls.is_none()
            && matches!(outer.as_ref(), Node::Sort { .. })
        {
            if let ([(l, _)], Some(ProjectionItem::Forward(s))) =
                (keys.as_slice(), items.get(first.slot.0))
            {
                if l == s && incremental {
                    *presorted = 1
                }
            }
        }
        Ok(())
    }

    fn rewrite_join<C: PlanCatalog>(
        mut self,
        catalog: &C,
        mut root: &mut Node<C::Table, C::Index>,
    ) -> Result<(), C::Error> {
        while let Node::Projection { input, .. } | Node::Sort { input, .. } = root {
            root = input;
        }
        if let Some(last) = self.continuation.take() {
            return chain::apply(last, self, catalog, root);
        }
        let (node, post) = match &*root {
            Node::Filter { input, predicates } => (input.as_ref(), predicates.as_slice()),
            n => (n, &[][..]),
        };
        let Node::Join {
            outer,
            inner: Inner::Query(inner),
            method,
            condition,
        } = node
        else {
            return Ok(());
        };
        let (a, b) = self.keys;
        match method {
            JoinMethod::Merge { keys } | JoinMethod::HashPairs { keys, .. }
                if keys.as_slice() == [self.keys] => {}
            JoinMethod::NestedLoop { probe: None } if condition.predicates.len() == 1 => {}
            _ => return Ok(()),
        }
        let [l, r] = &self.path.inputs;
        let (Some(left), Some(right)) = (Scan::read(outer, a.0), Scan::read(&inner.root, b.0))
        else {
            return Ok(());
        };
        if !matches!(condition.output,JoinOutput::PreserveLeft{null_width} if null_width==r.fields.len())
            || condition.left_nulls.is_some_and(|n| n != l.fields.len())
            || condition.lateral
            || !condition.on_probes.is_empty()
        {
            return Ok(());
        }
        let merge = self.path.merge;
        if merge
            && (self.path.separate.is_none()
                || condition.left_nulls.is_some()
                || !post.is_empty()
                || condition.parent_width != 0)
        {
            return Ok(());
        }
        let hash = |outer, inner_node, build_left| {
            let join = Node::Join {
                outer: Box::new(outer),
                inner: Inner::Query(Box::new(PhysicalPlan {
                    root: inner_node,
                    output: inner.output.clone(),
                })),
                method: JoinMethod::HashPairs {
                    keys: vec![self.keys],
                    build_left,
                    widths: (l.fields.len(), r.fields.len()),
                },
                condition: JoinCondition {
                    output: condition.output,
                    left_nulls: condition.left_nulls,
                    reuse: InnerReuse::Scan,
                    predicates: condition.predicates.clone(),
                    on_probes: vec![],
                    lateral: false,
                    parent_width: 0,
                },
            };
            if post.is_empty() {
                join
            } else {
                Node::Filter {
                    input: Box::new(join),
                    predicates: physical_expr::ExpressionGroup::predicates(post.to_vec()),
                }
            }
        };
        // Different child selections cannot be zipped for an outer join.
        // Keep both independently pruned inputs, even their disjoint tails.
        if let Some(separate) = &self.path.separate {
            let left_layout = &l.layout;
            let stream = |scan: &Scan<'_, C::Table>, positions: &[usize]| {
                let children = positions
                    .iter()
                    .map(|&position| Ok(scan.branch(catalog.bind_leaf(scan.table, position)?)))
                    .collect::<Result<Vec<_>, C::Error>>()?;
                Ok::<_, C::Error>(Node::Append { children })
            };
            let l = stream(&left, &separate.left)?;
            let r = stream(&right, &separate.right)?;
            if merge {
                let lhs = computed::merge::sort(l, left_layout, a);
                let rhs = computed::merge::sort(r, inner.output.columns(), b);
                *root = computed::merge::join(
                    lhs,
                    rhs,
                    inner.output.columns(),
                    self.keys,
                    condition.output,
                );
                return Ok(());
            }
            *root = hash(l, r, separate.build_left);
        } else if !self.path.leaves.is_empty() {
            let children = self
                .path
                .leaves
                .iter()
                .map(|&(i, build_left)| {
                    Ok(hash(
                        left.branch(catalog.bind_leaf(left.table, i)?),
                        right.branch(catalog.bind_leaf(right.table, i)?),
                        build_left,
                    ))
                })
                .collect::<Result<Vec<_>, C::Error>>()?;
            *root = Node::Append { children };
        }
        Ok(())
    }
}
