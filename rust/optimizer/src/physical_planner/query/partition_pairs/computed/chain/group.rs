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
use physical_plan::OperatorKind;
use super::*;
use physical_plan::AggregateExpr;

pub(in super::super::super::super) struct Request {
    keys: [Expr; 3],
    equalities: Vec<[u64; 2]>,
    pub(in super::super::super::super) columns: Vec<ColumnDesc>,
}

fn variable(e: &Expr) -> Option<(usize, u64)> {
    let Expr::Column(ColumnRef::Column(v)) = e else {
        return None;
    };
    Some((v.relation.0, v.catalog_id()?.0))
}

fn expression(e: &Expr) -> Option<Expr> {
    if !e.is_immutable() || !matches!(e, Expr::Call { .. }) {
        return None;
    }
    let mut key = e.clone();
    let mut valid = true;
    let mut used = false;
    key.substitute_columns(&mut |mut v, level| {
        valid &= level == 0 && v.relation.0 == 2 && v.catalog_id().is_some();
        used = true;
        v.relation = RelationIndex(0);
        Some(Expr::Column(ColumnRef::Column(v)))
    });
    (valid && used).then_some(key)
}

impl Request {
    pub(in super::super::super::super) fn choose(
        node: &LogicalPlan<'_>,
        spec: &ProjectionSpec<'_>,
    ) -> Option<Self> {
        let LogicalPlan::Join {
            left,
            right,
            kind: JoinKind::Inner,
            conditions,
            on_probes,
            lock: None,
        } = node
        else {
            return None;
        };
        let LogicalPlan::Join {
            left: a,
            right: b,
            kind: JoinKind::Inner,
            conditions: prefix,
            on_probes: probes,
            lock: None,
        } = left.as_ref()
        else {
            return None;
        };
        if !on_probes.is_empty()
            || !probes.is_empty()
            || plain_scan(a) != Some(0)
            || plain_scan(b) != Some(1)
            || plain_scan(right) != Some(2)
        {
            return None;
        }
        let mut equalities = vec![];
        let mut direct = vec![];
        let mut computed = None;
        for p in prefix.iter().chain(conditions).chain(&spec.filter) {
            let Predicate::Compare {
                left,
                right,
                operator,
                ..
            } = p
            else {
                return None;
            };
            if access::key_comparison(*operator) != Some(query::Comparison::Eq) {
                return None;
            }
            // TEXT storage widths can differ between function results
            // and stored columns without changing binary equality.
            let ty = left.sql_type()?;
            let other = right.sql_type()?;
            let text = [&ty, &other].iter().all(|t| {
                t.oid() == sql_types::Oid::TEXT
                    && t.text_collation() == Some(charset::TextCollation::C)
            });
            if !text && !(ty.is_signed_integer() && ty == other) {
                return None;
            }
            let (v, w) = [(left, right), (right, left)]
                .into_iter()
                .find(|(l, _)| matches!(variable(l), Some((0, _))))?;
            let id = variable(v)?.1;
            if let Some((1, other)) = variable(w) {
                equalities.push([id, other]);
                if text {
                    let mut key = w.clone();
                    key.substitute_columns(&mut |mut var, _| {
                        var.relation = RelationIndex(0);
                        Some(Expr::Column(ColumnRef::Column(var)))
                    });
                    direct.push((id, key));
                }
            } else if text && computed.is_none() {
                computed = Some((id, v.clone(), expression(w)?));
            } else {
                return None;
            }
        }
        let (id, l, r) = computed?;
        let (_, m) = direct.into_iter().find(|(i, _)| *i == id)?;
        Some(Self {
            keys: [l, m, r],
            equalities,
            columns: vec![],
        })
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
        let Node { kind: OperatorKind::Aggregate {
            keys,
            sets,
            expressions,
            input,
            hashed: false,
            ..
        }, .. } = root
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
        let Node { kind: OperatorKind::Sort {
            input,
            keys: order,
            presorted: 0,
            ..
        }, .. } = input.as_mut()
        else {
            return Ok(());
        };
        let Node { kind: OperatorKind::Projection {
            input,
            expressions: Projection::Expressions { items, .. },
        }, .. } = input.as_mut()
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
        let [left, middle, right] = &self.keys;
        let pairs = catalog.expression_partitions([l, m], &[[left, middle]])?;
        if pairs.is_empty() {
            return Ok(());
        }
        let extra = catalog.expression_partitions([l, t], &[[left, right]])?;
        if pairs.len() != extra.len() {
            return Ok(());
        }
        let slot = |s: &[u64], v| s.iter().position(|n| *n == v).map(InputSlot);
        let Some(tests) = self
            .equalities
            .iter()
            .map(|[l, r]| Some((slot(a, *l)?, slot(b, *r)?)))
            .collect::<Option<Vec<_>>>()
        else {
            return Ok(());
        };
        let (Some(i), Some(j)) = (
            PhysicalExprBuilder::join(vec![a]).expression(left)?.input_slot(),
            PhysicalExprBuilder::join(vec![b]).expression(middle)?.input_slot(),
        ) else {
            return Ok(());
        };
        let expr = PhysicalExprBuilder::join(vec![c]).expression(right)?;
        let mut fields = self.columns[x + y..].to_vec();
        fields.push(ColumnDesc::new(expr.result_type().clone(), true));
        let children = pairs
            .into_iter()
            .zip(extra)
            .map(|([(l, n), (m, p)], [_, (t, _)])| {
                let prefix = Node::draft(OperatorKind::Join {
                    outer: Box::new(filtered(l, &[])),
                    inner: Inner::Query(Box::new(PhysicalPlan {
                        root: filtered(m, &[]),
                        output: RowLayout::new(self.columns[x..x + y].to_vec()),
                    })),
                    condition: condition(JoinOutput::Matches, None),
                    method: JoinMethod::HashPairs {
                        keys: tests.clone(),
                        widths: (x, y),
                        build_left: n < p,
                    },
                });
                let join = hash(
                    prefix,
                    keyed(t, z, &expr, &[]),
                    fields.clone(),
                    x + y,
                    (i, InputSlot(z)),
                    false,
                    JoinKind::Inner,
                );
                Node::draft(OperatorKind::Projection {
                    input: Box::new(join),
                    expressions: Projection::Prefix(x + y + z),
                })
            })
            .collect();
        **input = Node::draft(OperatorKind::Append { children });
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
