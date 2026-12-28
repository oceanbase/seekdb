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
use super::*;
use physical_plan::{AggregateExpr as Agg, SortKey};

pub(in super::super::super) fn empty<T, I>(root: &mut Node<T, I>, fixed: &[usize]) {
    let Node::Sort { input, .. } = root else {
        return;
    };
    let Node::Aggregate {
        keys,
        hashed,
        input: source,
        input_layout,
        expressions,
        sets,
    } = input.as_mut()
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
    let Node::Projection {
        expressions: Projection::Prefix(_),
        ..
    } = source.as_ref()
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
    **source = Node::Sort {
        input: Box::new(Node::Values { rows: vec![] }),
        keys: keys.clone(),
        input_layout: input_layout.clone(),
        presorted: 0,
        window_order: false,
    };
    *root = std::mem::replace(input.as_mut(), Node::OneRow);
}

impl Request<'_> {
    pub(in super::super::super) fn grouped<C: PlanCatalog>(
        &self,
        catalog: &C,
        plan: &mut PhysicalPlan<C::Table, C::Index>,
    ) -> Result<bool, C::Error> {
        if self.continuation.is_some() || !self.path.group {
            return Ok(false);
        }
        let Node::Aggregate {
            hashed: false,
            input,
            keys,
            sets,
            expressions,
            ..
        } = &mut plan.root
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
        let Node::Sort {
            input: project,
            keys: order,
            ..
        } = input.as_mut()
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
        let Node::Projection {
            input: filtered, ..
        } = project.as_mut()
        else {
            return Ok(false);
        };
        let Node::Filter { input: join, .. } = filtered.as_mut() else {
            return Ok(false);
        };
        let Node::Join {
            outer,
            inner: Inner::Query(inner),
            condition,
            method,
        } = join.as_ref()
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
        let [l, r] = &self.path.inputs;
        let (x, y) = self.keys;
        let (Some(left), Some(right)) = (Scan::read(outer, x.0), Scan::read(&inner.root, y.0))
        else {
            return Ok(false);
        };
        if !left.above.is_empty() || !right.above.is_empty() {
            return Ok(false);
        }
        let Some(separate) = &self.path.separate else {
            return Ok(false);
        };
        let bind = |table, leaves: &[usize]| {
            leaves
                .iter()
                .map(|&i| catalog.bind_leaf(table, i))
                .collect::<Result<Vec<_>, C::Error>>()
        };
        let stream = |scan: &Scan<'_, C::Table>, tables: Vec<C::Table>| {
            let children = tables
                .into_iter()
                .map(|t| computed::chain::filtered(t, scan.filters))
                .collect();
            Node::Projection {
                expressions: scan.projection.clone(),
                input: Box::new(Node::Append { children }),
            }
        };
        let kind = if condition.left_nulls.is_some() {
            JoinKind::Full
        } else {
            JoinKind::Left
        };
        **join = computed::chain::hash(
            stream(&left, bind(left.table, &separate.left)?),
            stream(&right, bind(right.table, &separate.right)?),
            r.layout.clone(),
            l.fields.len(),
            self.keys,
            false,
            kind,
        );
        **input = std::mem::replace(project.as_mut(), Node::OneRow);
        if let Node::Aggregate { hashed, .. } = &mut plan.root {
            *hashed = true
        }
        let agg = std::mem::replace(&mut plan.root, Node::OneRow);
        plan.root = Node::Sort {
            input: Box::new(agg),
            keys: final_order,
            input_layout: plan.output.clone().into(),
            presorted: 0,
            window_order: false,
        };
        Ok(true)
    }
}
