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

//! Partition a FULL join on all components of a range key. Each
//! component is bound twice: to stored attributes for routing and to
//! projected slots for the actual equality comparison.
use physical_plan::OperatorKind;
use super::super::super::lateral_join::remap;
use super::*;
use physical_expr::PhysicalExprKind as Kind;

pub(in super::super::super) struct Request {
    inputs: [Input; 2],
    keys: Vec<[Expr; 2]>,
}

type Test = Arc<PhysicalExpr>;
fn pair(test: &PhysicalExpr, x: usize, y: usize) -> Option<[Test; 2]> {
    let Kind::Call {
        function,
        arguments,
        ..
    } = test.kind()
    else {
        return None;
    };
    let [l, r] = arguments.as_ref() else {
        return None;
    };
    if function.comparison() != Some(query::Comparison::Eq)
        || l.result_type() != r.result_type()
        || !l.result_type().is_signed_integer()
    {
        return None;
    }
    [(l, r), (r, l)].into_iter().find_map(|(a, b)| {
        Some([
            remap(a, &|i| (i < x).then_some(i))?,
            remap(b, &|i| i.checked_sub(x).filter(|k| *k < y))?,
        ])
    })
}

fn keyed<T, I>(n: Node<T, I>, width: usize, tests: &[[Test; 2]], side: usize) -> Node<T, I> {
    let mut items = (0..width)
        .map(|i| ProjectionItem::Forward(InputSlot(i)))
        .collect::<Vec<_>>();
    items.extend(tests.iter().map(|p| ProjectionItem::Compute {
        expr: p[side].clone(),
        result_type: p[side].result_type().clone(),
    }));
    Node::draft(OperatorKind::Projection {
        input: Box::new(n),
        expressions: Projection::from_items(items, 0),
    })
}

impl Request {
    pub(in super::super::super) fn choose(node: &LogicalPlan<'_>) -> Option<Self> {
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
        if conditions.len() < 2 || !on_probes.is_empty() {
            return None;
        }
        let inputs = [columns(left)?, columns(right)?];
        let mut keys = Vec::new();
        for p in conditions {
            let Predicate::Compare {
                left,
                right,
                operator,
                ..
            } = p
            else {
                return None;
            };
            if access::key_comparison(*operator) != Some(query::Comparison::Eq)
                || !left.sql_type()?.is_signed_integer()
                || left.sql_type() != right.sql_type()
            {
                return None;
            }
            keys.push(
                [(left, right), (right, left)]
                    .into_iter()
                    .find_map(|(l, r)| {
                        Some([
                            chain::local(l, &inputs[0], 0)?.0,
                            chain::local(r, &inputs[1], 1)?.0,
                        ])
                    })?,
            );
        }
        Some(Self { inputs, keys })
    }
    pub(in super::super::super) fn apply<C: PlanCatalog>(
        self,
        catalog: &C,
        mut root: &mut Node<C::Table, C::Index>,
    ) -> Result<(), C::Error> {
        while let Node { kind: OperatorKind::Projection { input, .. }, .. } | Node { kind: OperatorKind::Sort { input, .. }, .. } = root {
            root = input
        }
        let Node { kind: OperatorKind::Join {
            outer,
            inner: Inner::Query(inner),
            condition: c,
            ..
        }, .. } = &*root
        else {
            return Ok(());
        };
        let [l, r] = &self.inputs;
        let (x, y) = (l.fields.len(), r.fields.len());
        if c.left_nulls != Some(x)
            || !matches!(c.output,JoinOutput::PreserveLeft{null_width} if null_width==y)
            || c.lateral
            || c.parent_width != 0
            || !c.on_probes.is_empty()
            || c.predicates.len() != self.keys.len()
            || inner.output.columns().len() != y
        {
            return Ok(());
        }
        let (Some(a), Some(b)) = (
            l.fields.iter().position(Option::is_some),
            r.fields.iter().position(Option::is_some),
        ) else {
            return Ok(());
        };
        let (Some(left), Some(right)) = (Scan::read(outer, a), Scan::read(&inner.root, b)) else {
            return Ok(());
        };
        let keys = self.keys.iter().map(|p| p.each_ref()).collect::<Vec<_>>();
        let leaves = catalog.expression_partitions([left.table, right.table], &keys)?;
        if leaves.is_empty() {
            return Ok(());
        }
        let Some(tests) = c
            .predicates
            .iter()
            .map(|p| pair(p, x, y))
            .collect::<Option<Vec<_>>>()
        else {
            return Ok(());
        };
        let k = tests.len();
        let mut fields = inner.output.columns().to_vec();
        fields.extend(
            tests
                .iter()
                .map(|p| ColumnDesc::new(p[1].result_type().clone(), true)),
        );
        let items = (0..x)
            .chain(x + k..x + k + y)
            .map(|i| ProjectionItem::Forward(InputSlot(i)))
            .collect::<Vec<_>>();
        let children = leaves
            .into_iter()
            .map(|[(a, n), (b, m)]| {
                let join = Node::draft(OperatorKind::Join {
                    outer: Box::new(keyed(left.branch(a), x, &tests, 0)),
                    inner: Inner::Query(Box::new(PhysicalPlan {
                        root: keyed(right.branch(b), y, &tests, 1),
                        output: RowLayout::new(fields.clone()),
                    })),
                    method: JoinMethod::HashPairs {
                        keys: (0..k)
                            .map(|i| (InputSlot(x + i), InputSlot(y + i)))
                            .collect(),
                        widths: (x + k, y + k),
                        build_left: n < m,
                    },
                    condition: JoinCondition {
                        output: JoinOutput::PreserveLeft { null_width: y + k },
                        left_nulls: Some(x + k),
                        reuse: InnerReuse::Scan,
                        lateral: false,
                        parent_width: 0,
                        on_probes: vec![],
                        predicates: Default::default(),
                    },
                });
                Node::draft(OperatorKind::Projection {
                    input: Box::new(join),
                    expressions: Projection::from_items(items.clone(), 0),
                })
            })
            .collect();
        *root = Node::draft(OperatorKind::Append { children });
        Ok(())
    }
}
