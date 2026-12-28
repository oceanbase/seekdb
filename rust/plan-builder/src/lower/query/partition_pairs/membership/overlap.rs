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

//! For EXISTS, only the candidate side can require unmatched rows. A
//! multi-column join can use any subset of its equalities for routing,
//! but hashes and checks the whole key.
use super::*;
pub(super) fn build<C: PlanCatalog>(
    catalog: &C,
    tables: [&C::Table; 2],
    slots: &[u64],
    inner: &Input<C::Table, C::Index>,
    routes: Vec<[u64; 2]>,
    groups: optimizer::physical_planner::partition::LeafGroups,
    anti: bool,
    filters: &[Predicate],
) -> Result<Option<Node<C::Table, C::Index>>, C::Error> {
    let mut bound = Vec::with_capacity(groups.len());
    for [a, b] in groups {
        let bind = |parent, leaves: Vec<(usize, f32)>| {
            leaves
                .into_iter()
                .map(|(position, _)| catalog.bind_leaf(parent, position))
                .collect::<Result<Vec<_>, C::Error>>()
        };
        bound.push([bind(tables[0], a)?, bind(tables[1], b)?]);
    }
    let Some(keys) = routes
        .iter()
        .map(|[l, r]| {
            Some((
                InputSlot(slots.iter().position(|x| x == l)?),
                InputSlot(inner.slots.iter().position(|x| x == r)?),
            ))
        })
        .collect::<Option<Vec<_>>>()
    else {
        return Ok(None);
    };
    let mut columns = vec![];
    inner.append_columns(&mut columns)?;
    let output = RowLayout::new(columns);
    let mut bindings = PhysicalExprBuilder::join(vec![slots]);
    let predicates = filters
        .iter()
        .map(|p| bindings.predicate(p))
        .collect::<Result<Vec<_>, _>>()?;
    let branch = |leaves: Vec<C::Table>, conditions: &[Arc<PhysicalExpr>]| {
        let mut children = leaves
            .into_iter()
            .map(|t| filtered(t, conditions))
            .collect::<Vec<_>>();
        if children.len() == 1 {
            children.pop().unwrap()
        } else {
            Node::Append { children }
        }
    };
    let mut children: Vec<_> = bound
        .into_iter()
        .map(|[a, b]| Node::Join {
            outer: Box::new(branch(a, &predicates)),
            inner: Inner::Query(Box::new(PhysicalPlan {
                root: branch(b, &[]),
                output: output.clone(),
            })),
            method: JoinMethod::HashPairs {
                build_left: true,
                keys: keys.clone(),
                widths: (slots.len(), inner.slots.len()),
            },
            condition: JoinCondition {
                output: if anti {
                    JoinOutput::Anti
                } else {
                    JoinOutput::Semi
                },
                left_nulls: None,
                on_probes: vec![],
                reuse: InnerReuse::Scan,
                lateral: false,
                parent_width: 0,
                predicates: Default::default(),
            },
        })
        .collect();
    Ok(if children.len() == 1 {
        children.pop()
    } else {
        Some(Node::Append { children })
    })
}
