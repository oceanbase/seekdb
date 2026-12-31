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

//! A pruned outer join can lose a matching leaf on either side.
//! Join the two surviving streams before grouping and recheck the filter.
use physical_plan::OperatorKind;
use super::*;
use physical_plan::{AggregateExpr as Agg, SortKey};

pub(in super::super::super) fn empty_keys(node: &LogicalPlan<'_>) -> Option<Vec<usize>> {
    let LogicalPlan::Join {
        left,
        right,
        kind: JoinKind::Left,
        lock: None,
        on_probes,
        ..
    } = node
    else {
        return None;
    };
    if !on_probes.is_empty() || plain_scan(right)? != 1 {
        return None;
    }
    let input = columns(left)?;
    if !super::super::super::contradiction(&input.filters) {
        return None;
    }
    let mut fixed = vec![];
    for p in &input.filters {
        if let Some((Expr::Column(ColumnRef::Column(v)), ranges)) = access::integer_intervals(p) {
            if matches!(ranges.as_slice(),[(a,b)] if a==b) {
                if let Some(i) = input
                    .fields
                    .iter()
                    .position(|id| *id == v.catalog_id().map(|id| id.0))
                {
                    fixed.push(i)
                }
            }
        }
    }
    Some(fixed)
}

pub(in super::super::super) fn empty<C: PlanCatalog>(
    catalog: &mut C,
    root: &mut Node<C::Table, C::Index>,
    fixed: &[usize],
) {
    let Node { kind: OperatorKind::Sort { input, .. }, .. } = root else {
        return;
    };
    let Node { kind: OperatorKind::Aggregate {
        keys,
        hashed,
        input: source,
        input_layout,
        expressions,
        sets,
    }, .. } = input.as_mut()
    else {
        return;
    };
    if !sets.is_empty()
        || !*hashed
        || !expressions
            .iter()
            .all(|e| matches!(e, Agg::GroupKey(_) | Agg::Call(_)))
    {
        return;
    }
    let Node { kind: OperatorKind::Projection {
        expressions: Projection::Prefix(_),
        ..
    }, .. } = source.as_ref()
    else {
        return;
    };
    let rest = keys
        .iter()
        .copied()
        .filter(|k| !fixed.contains(&k.slot.0))
        .collect::<Vec<_>>();
    if rest.is_empty() {
        return;
    }
    *keys = rest;
    for e in expressions {
        if let Agg::GroupKey(slot) = e {
            if fixed.contains(&slot.0) {
                *e = Agg::Dependent(*slot)
            }
        }
    }
    *hashed = false;
    catalog.observe_empty_group(input_layout, source);
    **source = Node::draft(OperatorKind::Sort {
        input: Box::new(Node::draft(OperatorKind::Values { rows: vec![] })),
        keys: keys.clone(),
        input_layout: input_layout.clone(),
        presorted: 0,
        window_order: false,
    });
    *root = std::mem::replace(input.as_mut(), Node::draft(OperatorKind::OneRow));
}

impl Request {
    pub(in super::super::super) fn grouped<C: PlanCatalog>(
        &self,
        catalog: &C,
        plan: &mut PhysicalPlan<C::Table, C::Index>,
    ) -> Result<bool, C::Error> {
        if self.continuation.is_some() || !catalog.hash_aggregation_enabled() {
            return Ok(false);
        }
        let Node { kind: OperatorKind::Aggregate {
            hashed: false,
            input,
            keys,
            sets,
            expressions,
            ..
        }, .. } = &mut plan.root
        else {
            return Ok(false);
        };
        if !sets.is_empty()
            || keys.is_empty()
            || !expressions
                .iter()
                .all(|e| matches!(e, Agg::GroupKey(_) | Agg::Call(_)))
        {
            return Ok(false);
        }
        let Node { kind: OperatorKind::Sort {
            input: project,
            keys: order,
            ..
        }, .. } = input.as_mut()
        else {
            return Ok(false);
        };
        if order.len() != keys.len() {
            return Ok(false);
        }
        let mut final_order = Vec::<SortKey>::new();
        for k in order {
            let Some(pos) = expressions
                .iter()
                .position(|e| matches!(e,Agg::GroupKey(s) if *s==k.slot))
            else {
                return Ok(false);
            };
            final_order.push(SortKey {
                slot: InputSlot(pos),
                ..*k
            });
        }
        let Node { kind: OperatorKind::Projection {
            input: filtered, ..
        }, .. } = project.as_mut()
        else {
            return Ok(false);
        };
        let Node { kind: OperatorKind::Filter { input: join, .. }, .. } = filtered.as_mut() else {
            return Ok(false);
        };
        let Node { kind: OperatorKind::Join {
            outer,
            inner: Inner::Query(inner),
            condition,
            method,
        }, .. } = join.as_ref()
        else {
            return Ok(false);
        };
        match method {
            JoinMethod::NestedLoop { probe: None } if condition.predicates.len() == 1 => {}
            JoinMethod::Merge { keys } | JoinMethod::HashPairs { keys, .. }
                if keys.as_slice() == [self.keys] => {}
            _ => return Ok(false),
        }
        if condition.lateral
            || !condition.on_probes.is_empty()
            || !matches!(condition.output, JoinOutput::PreserveLeft { .. })
        {
            return Ok(false);
        }
        let [l, r] = &self.inputs;
        let (x, y) = self.keys;
        let (Some(Some(a)), Some(Some(b))) = (l.fields.get(x.0), r.fields.get(y.0)) else {
            return Ok(false);
        };
        let (Some(left), Some(right)) = (Scan::read(outer, x.0), Scan::read(&inner.root, y.0))
        else {
            return Ok(false);
        };
        if !left.above.is_empty() || !right.above.is_empty() {
            return Ok(false);
        }
        let pairs =
            |interval| catalog.aligned_partitions([left.table, right.table], [*a, *b], interval);
        let (lb, rb) = (l.bounds(*a), r.bounds(*b));
        if lb == rb {
            return Ok(false);
        }
        let lhs = pairs(lb)?;
        let rhs = pairs(rb)?;
        if lhs.is_empty() || rhs.is_empty() {
            return Ok(false);
        }
        let stream = |scan: &Scan<'_, C::Table>, tables: Vec<C::Table>| {
            let children = tables
                .into_iter()
                .map(|t| computed::chain::filtered(t, scan.filters))
                .collect();
            Node::draft(OperatorKind::Projection {
                expressions: scan.projection.clone(),
                input: Box::new(Node::draft(OperatorKind::Append { children })),
            })
        };
        let kind = if condition.left_nulls.is_some() {
            JoinKind::Full
        } else {
            JoinKind::Left
        };
        **join = computed::chain::hash(
            stream(&left, lhs.into_iter().map(|[(t, _), _]| t).collect()),
            stream(&right, rhs.into_iter().map(|[_, (t, _)]| t).collect()),
            r.layout.clone(),
            l.fields.len(),
            self.keys,
            false,
            kind,
        );
        **input = std::mem::replace(project.as_mut(), Node::draft(OperatorKind::OneRow));
        if let Node { kind: OperatorKind::Aggregate { hashed, .. }, .. } = &mut plan.root {
            *hashed = true
        }
        let agg = std::mem::replace(&mut plan.root, Node::draft(OperatorKind::OneRow));
        plan.root = Node::draft(OperatorKind::Sort {
            input: Box::new(agg),
            keys: final_order,
            input_layout: plan.output.clone().into(),
            presorted: 0,
            window_order: false,
        });
        Ok(true)
    }
}
