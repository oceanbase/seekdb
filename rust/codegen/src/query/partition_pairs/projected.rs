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

//! Partition a full join of projected scans. Reproduce each input
//! projection below null extension, and the WHERE tests above it.
use super::*;
use executor::plan::{PrimaryKeySelection, PrimaryScan, Projection, ProjectionItem, ScanAccess};
use scalar::PhysicalExpr;
use std::sync::Arc;

pub(in super::super) struct Request([Vec<Option<u64>>; 2]);

fn columns(node: &LogicalPlan<'_>) -> Option<Vec<Option<u64>>> {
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
    } = input.as_ref()
    else {
        return None;
    };
    if !final_outputs.is_empty() {
        return None;
    }
    let scan = match input.as_ref() {
        LogicalPlan::Filter { input, predicates }
            if predicates.iter().all(Predicate::is_immutable) =>
        {
            input.as_ref()
        }
        n => n,
    };
    if plain_scan(scan)? != 0 {
        return None;
    }
    columns
        .iter()
        .map(|item| match &item.expression {
            Expr::Column(ColumnRef::Column(v)) if v.relation.0 == 0 => {
                Some(v.catalog_id().map(|id| id.0))
            }
            Expr::SignedInteger { .. } => Some(None),
            _ => None,
        })
        .collect()
}

struct Scan<'a, T> {
    table: &'a T,
    projection: &'a Projection,
    filters: &'a [Arc<PhysicalExpr>],
}

impl<'a, T> Scan<'a, T> {
    fn read<I>(node: &'a Node<T, I>, slot: usize) -> Option<Self> {
        let Node::Projection {
            input,
            expressions: projection,
        } = node
        else {
            return None;
        };
        let Projection::Expressions {
            items,
            memo_slots: 0,
        } = projection
        else {
            return None;
        };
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
        let Node::Scan {
            table,
            access: ScanAccess::Table(PrimaryScan::Serial(PrimaryKeySelection::Full)),
        } = scan
        else {
            return None;
        };
        Some(Self {
            table,
            projection,
            filters,
        })
    }
    fn branch<I>(&self, table: T) -> Node<T, I> {
        let mut node = outer_node(Inner::Table(table));
        if !self.filters.is_empty() {
            node = Node::Filter {
                input: Box::new(node),
                predicates: self.filters.to_vec(),
            };
        }
        Node::Projection {
            input: Box::new(node),
            expressions: self.projection.clone(),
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
            kind: JoinKind::Full,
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
        Some(Self([columns(left)?, columns(right)?]))
    }

    pub(in super::super) fn apply<C: PlanCatalog>(
        self,
        catalog: &C,
        mut root: &mut Node<C::Table, C::Index>,
    ) -> Result<(), C::Error> {
        while let Node::Projection { input, .. } | Node::Sort { input, .. } = root {
            root = input;
        }
        let (node, post) = match &*root {
            Node::Filter { input, predicates } => (input.as_ref(), predicates.as_slice()),
            n => (n, &[][..]),
        };
        let Node::Join {
            outer,
            inner: Inner::Query(inner),
            method: JoinMethod::Merge { keys } | JoinMethod::HashPairs { keys, .. },
            condition,
        } = node
        else {
            return Ok(());
        };
        let [(a, b)] = keys.as_slice() else {
            return Ok(());
        };
        let [l, r] = &self.0;
        let (Some(Some(x)), Some(Some(y))) = (l.get(a.0), r.get(b.0)) else {
            return Ok(());
        };
        let (Some(left), Some(right)) = (Scan::read(outer, a.0), Scan::read(&inner.root, b.0))
        else {
            return Ok(());
        };
        if !matches!(condition.output,JoinOutput::PreserveLeft{null_width} if null_width==r.len())
            || condition.left_nulls != Some(l.len())
            || condition.lateral
            || !condition.on_probes.is_empty()
        {
            return Ok(());
        }
        let pairs =
            catalog.aligned_partitions([left.table, right.table], [*x, *y], i64::MIN..=i64::MAX)?;
        if pairs.is_empty() {
            return Ok(());
        }
        let children = pairs
            .into_iter()
            .map(|[(lt, n), (rt, m)]| {
                let join = Node::Join {
                    outer: Box::new(left.branch(lt)),
                    inner: Inner::Query(Box::new(PhysicalPlan {
                        root: right.branch(rt),
                        output: inner.output.clone(),
                    })),
                    method: JoinMethod::HashPairs {
                        keys: keys.clone(),
                        build_left: n < m,
                        widths: (l.len(), r.len()),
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
                        predicates: post.to_vec(),
                    }
                }
            })
            .collect();
        *root = Node::Append { children };
        Ok(())
    }
}
