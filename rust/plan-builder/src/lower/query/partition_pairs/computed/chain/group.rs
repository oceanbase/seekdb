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

//! Grouping above a chain of partition-local inner joins. Equivalent
//! binary text keys can share one group key and still be projected twice.
use super::*;
use physical_plan::AggregateExpr;

pub(in super::super::super::super) struct Request {
    path: std::sync::Arc<optimizer::physical_planner::partition::computed::Grouped>,
    pub(in super::super::super::super) columns: Vec<ColumnDesc>,
}
impl Request {
    pub(in super::super::super::super) fn new(
        path: std::sync::Arc<optimizer::physical_planner::partition::computed::Grouped>,
    ) -> Self {
        Self {
            path,
            columns: vec![],
        }
    }
    pub(in super::super::super::super) fn apply<C: PlanCatalog>(
        self,
        catalog: &C,
        root: &mut Node<C::Table, C::Index>,
        slots: &[Vec<u64>],
    ) -> Result<(), C::Error> {
        let [a, b, c] = slots else { return Ok(()) };
        let (x, y, z) = (a.len(), b.len(), c.len());
        if self.columns.len() != x + y + z {
            return Ok(());
        }
        let Node::Aggregate {
            keys,
            sets,
            expressions,
            input,
            hashed: false,
            ..
        } = root
        else {
            return Ok(());
        };
        if !sets.is_empty()
            || expressions
                .iter()
                .any(|e| matches!(e, AggregateExpr::Grouping(_)))
        {
            return Ok(());
        }
        let Node::Sort {
            input,
            keys: order,
            presorted: 0,
            ..
        } = input.as_mut()
        else {
            return Ok(());
        };
        let Node::Projection {
            input,
            expressions: Projection::Expressions { items, .. },
        } = input.as_mut()
        else {
            return Ok(());
        };
        let Some((prefix, t)) = split(input) else {
            return Ok(());
        };
        let Some((base, m)) = split(prefix) else {
            return Ok(());
        };
        let Some(l) = table(base) else { return Ok(()) };
        let [left, middle, right] = &self.path.keys;
        let leaves = self
            .path
            .leaves
            .iter()
            .map(|&(i, j, build_left)| {
                Ok((
                    catalog.bind_leaf(l, i)?,
                    catalog.bind_leaf(m, i)?,
                    catalog.bind_leaf(t, j)?,
                    build_left,
                ))
            })
            .collect::<Result<Vec<_>, C::Error>>()?;
        let slot = |s: &[u64], v| s.iter().position(|n| *n == v).map(InputSlot);
        let Some(tests) = self
            .path
            .equalities
            .iter()
            .map(|[l, r]| Some((slot(a, *l)?, slot(b, *r)?)))
            .collect::<Option<Vec<_>>>()
        else {
            return Ok(());
        };
        let (Some(i), Some(j)) = (
            PhysicalExprBuilder::join(vec![a])
                .expression(left)?
                .input_slot(),
            PhysicalExprBuilder::join(vec![b])
                .expression(middle)?
                .input_slot(),
        ) else {
            return Ok(());
        };
        let expr = PhysicalExprBuilder::join(vec![c]).expression(right)?;
        let mut fields = self.columns[x + y..].to_vec();
        fields.push(ColumnDesc::new(expr.result_type().clone(), true));
        let children = leaves
            .into_iter()
            .map(|(l, m, t, build_left)| {
                let prefix = Node::Join {
                    outer: Box::new(filtered(l, &[])),
                    inner: Inner::Query(Box::new(PhysicalPlan {
                        root: filtered(m, &[]),
                        output: RowLayout::new(self.columns[x..x + y].to_vec()),
                    })),
                    condition: condition(JoinOutput::Matches, None),
                    method: JoinMethod::HashPairs {
                        keys: tests.clone(),
                        widths: (x, y),
                        build_left,
                    },
                };
                let join = hash(
                    prefix,
                    keyed(t, z, &expr, &[]),
                    fields.clone(),
                    x + y,
                    (i, InputSlot(z)),
                    false,
                    JoinKind::Inner,
                );
                Node::Projection {
                    input: Box::new(join),
                    expressions: Projection::Prefix(x + y + z),
                }
            })
            .collect();
        **input = Node::Append { children };
        let projected = |s| {
            items
                .iter()
                .position(|item| matches!(item,Item::Forward(k) if k.0==s))
                .map(InputSlot)
        };
        let (Some(l), Some(r)) = (projected(i.0), projected(x + j.0)) else {
            return Ok(());
        };
        let same_order = keys.len() == order.len()
            && keys.iter().zip(order.iter()).all(|(a, b)| {
                a.slot == b.slot
                    && a.comparison == Default::default()
                    && b.comparison == a.comparison
                    && !a.nulls_first
                    && !b.nulls_first
                    && !a.descending
                    && !b.descending
            });
        if same_order
            && matches!((keys.iter().position(|s|s.slot==l),keys.iter().position(|s|s.slot==r)),(Some(a),Some(b)) if a<b)
        {
            keys.retain(|k| k.slot != r);
            order.retain(|k| k.slot != r);
            for e in expressions {
                if matches!(e,AggregateExpr::GroupKey(k) if *k==r) {
                    *e = AggregateExpr::GroupKey(l)
                }
            }
        }
        Ok(())
    }
}
