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
use physical_plan::OperatorKind;
use super::*;
use physical_plan::{Projection, ProjectionItem};
use physical_expr::PhysicalExpr;
use std::sync::Arc;

mod chain;
pub(in super::super) mod pruned;
pub(in super::super) mod levels;
pub(in super::super) mod empty;
pub(in super::super) mod multi;

struct Input {
    fields: Vec<Option<u64>>,
    layout: Vec<ColumnDesc>,
    filters: Vec<Predicate>,
}

impl Input {
    fn bounds(&self, id: u64) -> std::ops::RangeInclusive<i64> {
        match access::index_search_key(&access::search_keys(&self.filters), id, true) {
            Some(physical_plan::IndexSearch::SignedRange { lower, upper }) => lower..=upper,
            _ => i64::MIN..=i64::MAX,
        }
    }
}

pub(in super::super) struct Request {
    inputs: [Input; 2],
    continuation: Option<chain::Continuation>,
    keys: (InputSlot, InputSlot),
}

fn columns(node: &LogicalPlan<'_>) -> Option<Input> {
    let LogicalPlan::Inline {
        input,
        lateral: false,
        row_presence: false,
        ..
    } = node
    else {
        return None;
    };
    let LogicalPlan::Project {
        input,
        columns,
        final_outputs,
        ..
    } = input.as_ref()
    else {
        return None;
    };
    if !final_outputs.is_empty() {
        return None;
    }
    let (scan, filters) = match input.as_ref() {
        LogicalPlan::Filter { input, predicates }
            if predicates.iter().all(Predicate::is_immutable) =>
        {
            (input.as_ref(), predicates.clone())
        }
        n => (n, vec![]),
    };
    if plain_scan(scan)? != 0 {
        return None;
    }
    let fields = columns
        .iter()
        .map(|item| match &item.expression {
            Expr::Column(ColumnRef::Column(v)) if v.relation.0 == 0 => {
                Some(v.catalog_id().map(|id| id.0))
            }
            Expr::SignedInteger { .. } => Some(None),
            _ => None,
        })
        .collect::<Option<_>>()?;
    let layout = columns
        .iter()
        .map(|item| {
            let ty = item
                .sql_type
                .clone()
                .or_else(|| item.expression.sql_type())?;
            Some(ColumnDesc::new(ty, item.expression.nullable()))
        })
        .collect::<Option<_>>()?;
    Some(Input {
        fields,
        layout,
        filters,
    })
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
            Node { kind: OperatorKind::Filter { input, predicates }, .. } => (input.as_ref(), predicates.as_slice()),
            n => (n, &[][..]),
        };
        let Node { kind: OperatorKind::Projection {
            input,
            expressions: projection,
        }, .. } = node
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
            Node { kind: OperatorKind::Filter { input, predicates }, .. } => (input.as_ref(), predicates.as_slice()),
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
            node = Node::draft(OperatorKind::Filter {
                input: Box::new(node),
                predicates: physical_expr::ExpressionGroup::predicates(self.filters.to_vec()),
            });
        }
        node = Node::draft(OperatorKind::Projection {
            input: Box::new(node),
            expressions: self.projection.clone(),
        });
        if self.above.is_empty() {
            node
        } else {
            Node::draft(OperatorKind::Filter {
                input: Box::new(node),
                predicates: physical_expr::ExpressionGroup::predicates(self.above.to_vec()),
            })
        }
    }
}

impl Request {
    pub(in super::super) fn choose(
        node: &LogicalPlan<'_>,
        spec: &ProjectionSpec<'_>,
    ) -> Option<Self> {
        let LogicalPlan::Join {
            left,
            right,
            kind: JoinKind::Full | JoinKind::Left,
            conditions,
            on_probes,
            lock: None,
        } = node
        else {
            return None;
        };
        if !on_probes.is_empty() || !spec.filter.iter().all(Predicate::is_immutable) {
            return None;
        }
        let [Predicate::Compare {
            left: a,
            right: b,
            operator,
            ..
        }] = conditions.as_slice()
        else {
            return None;
        };
        if access::key_comparison(*operator) != Some(query::Comparison::Eq)
            || !a.sql_type()?.is_signed_integer()
            || a.sql_type() != b.sql_type()
        {
            return None;
        }
        if matches!(
            left.as_ref(),
            LogicalPlan::Join {
                kind: JoinKind::Full,
                ..
            }
        ) && matches!(
            node,
            LogicalPlan::Join {
                kind: JoinKind::Full,
                ..
            }
        ) {
            let mut pair = Self::choose(left, spec)?;
            if pair.continuation.is_some() {
                return None;
            }
            pair.continuation = Some(chain::Continuation::choose(&pair, right, a, b)?);
            return Some(pair);
        }
        let key = |e: &Expr, side: usize| {
            let Expr::Column(ColumnRef::Column(v)) = e else {
                return None;
            };
            let query::ColumnIdentity::Output(index) = v.identity else {
                return None;
            };
            (v.relation.0 == side).then_some(InputSlot(index.0))
        };
        let keys = [(a, b), (b, a)]
            .into_iter()
            .find_map(|(l, r)| Some((key(l, 0)?, key(r, 1)?)))?;
        Some(Self {
            inputs: [columns(left)?, columns(right)?],
            continuation: None,
            keys,
        })
    }

    pub(in super::super) fn apply<C: PlanCatalog>(
        self,
        catalog: &C,
        root: &mut Node<C::Table, C::Index>,
    ) -> Result<(), C::Error> {
        if catalog.join_methods().hash {
            return self.rewrite_join(catalog, root);
        }
        if self.continuation.is_some() {
            return Ok(());
        }
        self.rewrite_join(catalog, root)?;
        // A merge left join preserves the order of its left input only.
        // Use that prefix when a subsequent sort includes nullable columns.
        let Node { kind: OperatorKind::Sort {
            input,
            keys,
            presorted,
            window_order: false,
            ..
        }, .. } = root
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
        let Node { kind: OperatorKind::Projection {
            input,
            expressions: Projection::Expressions { items, .. },
        }, .. } = input.as_ref()
        else {
            return Ok(());
        };
        let Node { kind: OperatorKind::Join {
            outer,
            method: JoinMethod::Merge { keys },
            condition,
            ..
        }, .. } = input.as_ref()
        else {
            return Ok(());
        };
        if matches!(condition.output, JoinOutput::PreserveLeft { .. })
            && condition.left_nulls.is_none()
            && matches!(outer.as_ref(), Node { kind: OperatorKind::Sort { .. }, .. })
        {
            if let ([(l, _)], Some(ProjectionItem::Forward(s))) =
                (keys.as_slice(), items.get(first.slot.0))
            {
                if l == s && catalog.incremental_sort_enabled() {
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
        while let Node { kind: OperatorKind::Projection { input, .. }, .. } | Node { kind: OperatorKind::Sort { input, .. }, .. } = root {
            root = input;
        }
        if let Some(last) = self.continuation.take() {
            return last.apply(self, catalog, root);
        }
        let (node, post) = match &*root {
            Node { kind: OperatorKind::Filter { input, predicates }, .. } => (input.as_ref(), predicates.as_slice()),
            n => (n, &[][..]),
        };
        let Node { kind: OperatorKind::Join {
            outer,
            inner: Inner::Query(inner),
            method,
            condition,
        }, .. } = node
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
        let [l, r] = &self.inputs;
        let (Some(Some(x)), Some(Some(y))) = (l.fields.get(a.0), r.fields.get(b.0)) else {
            return Ok(());
        };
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
        let (lb, rb) = (l.bounds(*x), r.bounds(*y));
        let merge = !catalog.join_methods().hash;
        if merge
            && (lb == rb
                || condition.left_nulls.is_some()
                || !post.is_empty()
                || condition.parent_width != 0)
        {
            return Ok(());
        }
        let scans =
            |bounds| catalog.aligned_partitions([left.table, right.table], [*x, *y], bounds);
        let pairs = scans(lb.clone())?;
        if pairs.is_empty() {
            return Ok(());
        }
        let hash = |outer, inner_node, build_left| {
            let join = Node::draft(OperatorKind::Join {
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
            });
            if post.is_empty() {
                join
            } else {
                Node::draft(OperatorKind::Filter {
                    input: Box::new(join),
                    predicates: physical_expr::ExpressionGroup::predicates(post.to_vec()),
                })
            }
        };
        // Different child selections cannot be zipped for an outer join.
        // Keep both independently pruned inputs, even their disjoint tails.
        if lb != rb {
            let other = scans(rb)?;
            if other.is_empty() {
                return Ok(());
            }
            let n = pairs.iter().map(|[(.., n), _]| *n).sum::<f32>();
            let m = other.iter().map(|[_, (.., m)]| *m).sum::<f32>();
            let left_layout = &l.layout;
            let l = Node::draft(OperatorKind::Append {
                children: pairs
                    .into_iter()
                    .map(|[(t, _), _]| left.branch(t))
                    .collect(),
            });
            let r = Node::draft(OperatorKind::Append {
                children: other
                    .into_iter()
                    .map(|[_, (t, _)]| right.branch(t))
                    .collect(),
            });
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
            let build_left = match left.above.len().cmp(&right.above.len()) {
                std::cmp::Ordering::Equal => n < m,
                ord => ord.is_gt(),
            };
            *root = hash(l, r, build_left);
        } else {
            let children = pairs
                .into_iter()
                .map(|[(lt, n), (rt, m)]| hash(left.branch(lt), right.branch(rt), n < m))
                .collect();
            *root = Node::draft(OperatorKind::Append { children });
        }
        Ok(())
    }
}
