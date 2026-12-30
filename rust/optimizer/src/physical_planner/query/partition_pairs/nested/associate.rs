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

//! A = B and B = C allow the selective C scan to build a hash for A.
//! Keep B's lookup and evaluate the derived expressions with both B and C.
use physical_plan::OperatorKind;
use super::*;

pub(super) struct Path<'a, T, I> {
    pub target: &'a T,
    pub key: InputSlot,
    pub projected: InputSlot,
    pub items: &'a [Item],
    pub widths: (usize, usize),
    pub left: &'a [u64],
    pub condition: &'a JoinCondition<T, I>,
    pub check: &'a Test,
    pub eq: &'a Test,
}

struct Branch<'a, T> {
    base: &'a T,
    driver: &'a T,
    keys: (InputSlot, InputSlot),
    layout: &'a RowLayout,
    filters: &'a [Test],
}

fn branch<T, I>(child: &Node<T, I>, sizes: (usize, usize)) -> Option<Branch<'_, T>> {
    let Node { kind: OperatorKind::Join {
        outer,
        inner: Inner::Query(inner),
        method: JoinMethod::HashPairs { keys, widths, .. },
        condition,
    }, .. } = child
    else {
        return None;
    };
    let [keys] = keys.as_slice() else { return None };
    if *widths != sizes
        || condition.output != JoinOutput::Matches
        || condition.left_nulls.is_some()
        || condition.lateral
        || condition.parent_width != 0
        || !condition.predicates.is_empty()
        || !condition.on_probes.is_empty()
    {
        return None;
    }
    let Node { kind: OperatorKind::Filter { input, predicates }, .. } = &inner.root else {
        return None;
    };
    Some(Branch {
        base: shape::full_scan(outer)?,
        driver: shape::full_scan(input)?,
        keys: *keys,
        layout: &inner.output,
        filters: predicates,
    })
}

impl<T, I> Path<'_, T, I> {
    fn projection(&self) -> Option<Projection> {
        let (x, y) = self.widths;
        let w = self.left.len();
        let swap = |s: usize| {
            if s < x {
                Some(w + y + s)
            } else if s < x + y {
                Some(w + s - x)
            } else {
                None
            }
        };
        let mut items = (0..w)
            .map(|i| Item::Forward(InputSlot(i)))
            .collect::<Vec<_>>();
        for item in self.items {
            items.push(match item {
                Item::Forward(k) => Item::Forward(InputSlot(swap(k.0)?)),
                Item::Constant(c, column) => Item::Constant(c.clone(), column.clone()),
                Item::Compute { expr, result_type } => Item::Compute {
                    expr: remap(expr, &swap)?,
                    result_type: result_type.clone(),
                },
            });
        }
        Some(Projection::from_items(items, 0))
    }

    pub(super) fn build<C: PlanCatalog<Table = T, Index = I>>(
        &self,
        catalog: &C,
        children: &[Node<T, I>],
    ) -> Result<Option<Node<T, I>>, C::Error> {
        let Some(branches) = children
            .iter()
            .map(|n| branch(n, self.widths))
            .collect::<Option<Vec<_>>>()
        else {
            return Ok(None);
        };
        let Some(first) = branches.first() else {
            return Ok(None);
        };
        let (a, b) = first.keys;
        if branches.iter().any(|v| v.keys != first.keys)
            || !matches!(self.items.get(self.projected.0),Some(Item::Forward(slot)) if *slot==a)
        {
            return Ok(None);
        }
        let Some(base) =
            catalog.complete_parent(&branches.iter().map(|p| p.base).collect::<Vec<_>>())?
        else {
            return Ok(None);
        };
        let Some(driver) =
            catalog.complete_parent(&branches.iter().map(|p| p.driver).collect::<Vec<_>>())?
        else {
            return Ok(None);
        };
        let (Some(x), Some(y)) = (
            catalog.stored_column(&base, a.0)?,
            catalog.stored_column(&driver, b.0)?,
        ) else {
            return Ok(None);
        };
        let id = self.left[self.key.0];
        let source =
            catalog.aligned_partitions([self.target, &driver], [id, y], i64::MIN..=i64::MAX)?;
        let probes =
            catalog.aligned_partitions([self.target, &base], [id, x], i64::MIN..=i64::MAX)?;
        if source.len() != branches.len() || probes.len() != branches.len() {
            return Ok(None);
        }
        let w = self.left.len();
        let moved = w + self.widths.1 + a.0;
        let Some(guard) = remap(self.check, &|_| Some(moved)) else {
            return Ok(None);
        };
        let Some(link) = remap(&self.condition.predicates[0], &|s| {
            Some(if s < w { moved } else { w + b.0 })
        }) else {
            return Ok(None);
        };
        let Some(expressions) = self.projection() else {
            return Ok(None);
        };
        let mut parts = Vec::new();
        for (([(target, _), (driver, _)], [_, (base, _)]), branch) in
            source.into_iter().zip(probes).zip(branches)
        {
            let Some(point) = catalog.leaf_covering_index(&base, &[x])? else {
                return Ok(None);
            };
            if point.positions != [0] {
                return Ok(None);
            }
            let filtered = Node::draft(OperatorKind::Filter {
                input: Box::new(outer_node(Inner::Table(driver))),
                predicates: physical_expr::ExpressionGroup::predicates(branch.filters.to_vec()),
            });
            let hash = Node::draft(OperatorKind::Join {
                outer: Box::new(outer_node(Inner::Table(target))),
                inner: Inner::Query(Box::new(PhysicalPlan {
                    root: filtered,
                    output: branch.layout.clone(),
                })),
                method: JoinMethod::HashPairs {
                    keys: vec![(self.key, b)],
                    widths: (w, self.widths.1),
                    build_left: false,
                },
                condition: matches_only(vec![], false),
            });
            let lookup = Node::draft(OperatorKind::IndexNestedLoopJoin(IndexNestedLoopJoin {
                outer: Box::new(hash),
                inner: IndexProbe {
                    table: base,
                    index: point.storage,
                },
                outer_slot: self.key,
                suffix: None,
                condition: matches_only(vec![link.clone(), guard.clone()], false),
            }));
            let projected = Node::draft(OperatorKind::Projection {
                input: Box::new(lookup),
                expressions: expressions.clone(),
            });
            parts.push(Node::draft(OperatorKind::Filter {
                input: Box::new(projected),
                predicates: physical_expr::ExpressionGroup::predicates(vec![self.condition.predicates[0].clone(), self.eq.clone()]),
            }));
        }
        Ok(Some(Node::draft(OperatorKind::Append { children: parts })))
    }
}
