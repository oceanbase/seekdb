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

//! Extend a projected FULL join with an expression-partitioned input.
//! Check partition bounds against base columns, but evaluate the key on
//! projected rows so missing inputs also null their constant fields.
use physical_plan::OperatorKind;
use super::*;
use query::{CatalogColumnId, ColumnIdentity};
use physical_expr::PhysicalExprKind as Kind;

pub(super) struct Continuation {
    keys: [Expr; 2],
    field: usize,
    width: usize,
}

pub(super) fn local(expr: &Expr, input: &Input, side: usize) -> Option<(Expr, usize)> {
    let mut key = expr.clone();
    let mut field = None;
    let mut valid = true;
    key.substitute_columns(&mut |mut v, level| {
        let id = match v.identity {
            ColumnIdentity::Output(i) if level == 0 && v.relation.0 == side => {
                field = Some(i.0);
                input.fields.get(i.0).copied().flatten()
            }
            _ => None,
        };
        let Some(id) = id else {
            valid = false;
            return None;
        };
        v.relation = RelationIndex(0);
        v.identity = ColumnIdentity::Catalog(CatalogColumnId(id));
        Some(Expr::Column(ColumnRef::Column(v)))
    });
    (valid && key.is_immutable()).then_some((key, field?))
}

impl Continuation {
    pub(super) fn choose(
        pair: &Request,
        right: &LogicalPlan<'_>,
        a: &Expr,
        b: &Expr,
    ) -> Option<Self> {
        let third = columns(right)?;
        let [x, y] = &pair.inputs;
        for (input, i) in [(x, pair.keys.0), (y, pair.keys.1)] {
            if input.bounds(input.fields.get(i.0).copied().flatten()?) != (i64::MIN..=i64::MAX) {
                return None;
            }
        }
        let (l, r) = [(a, b), (b, a)]
            .into_iter()
            .find(|(l, r)| matches!(l, Expr::Column(_)) && matches!(r, Expr::Call { .. }))?;
        let (l, slot) = local(l, x, 0)?;
        if slot != pair.keys.0 .0 {
            return None;
        }
        let (r, field) = local(r, &third, 2)?;
        Some(Self {
            keys: [l, r],
            field,
            width: third.fields.len(),
        })
    }

    pub(super) fn apply<C: PlanCatalog>(
        self,
        pair: Request,
        catalog: &C,
        root: &mut Node<C::Table, C::Index>,
    ) -> Result<(), C::Error> {
        let (node, post) = match &mut *root {
            Node { kind: OperatorKind::Filter { input, predicates }, .. } => (input.as_mut(), predicates.as_slice()),
            n => (n, &[][..]),
        };
        let Node { kind: OperatorKind::Join {
            outer,
            inner: Inner::Query(inner),
            condition: c,
            ..
        }, .. } = node
        else {
            return Ok(());
        };
        let width = pair.inputs.iter().map(|s| s.fields.len()).sum::<usize>();
        if c.left_nulls != Some(width)
            || !matches!(c.output,JoinOutput::PreserveLeft{null_width} if null_width==self.width)
            || c.lateral
            || c.parent_width != 0
            || !c.on_probes.is_empty()
            || inner.output.columns().len() != self.width
        {
            return Ok(());
        }
        let [test] = c.predicates.as_slice() else {
            return Ok(());
        };
        let Kind::Call {
            function,
            arguments,
            ..
        } = test.kind()
        else {
            return Ok(());
        };
        let [a, b] = arguments.as_ref() else {
            return Ok(());
        };
        let key = pair.keys.0;
        let (x, y) = if a.input_slot() == Some(key) {
            (a, b)
        } else {
            (b, a)
        };
        if x.input_slot() != Some(key)
            || function.comparison() != Some(query::Comparison::Eq)
            || x.result_type() != y.result_type()
        {
            return Ok(());
        }
        let Some(expr) = super::super::super::lateral_join::remap(y, &|i| {
            i.checked_sub(width).filter(|i| *i < self.width)
        }) else {
            return Ok(());
        };
        let Node { kind: OperatorKind::Join { outer: first, .. }, .. } = outer.as_ref() else {
            return Ok(());
        };
        let Some(left) = Scan::read(first, key.0) else {
            return Ok(());
        };
        let Some(right) = Scan::read(&inner.root, self.field) else {
            return Ok(());
        };
        let leaves =
            catalog.expression_partitions([left.table, right.table], &[self.keys.each_ref()])?;
        if leaves.is_empty() {
            return Ok(());
        }
        pair.apply(catalog, outer)?;
        let Node { kind: OperatorKind::Append { children }, .. } = outer.as_mut() else {
            return Ok(());
        };
        if children.len() != leaves.len() {
            return Ok(());
        }
        let mut columns = inner.output.columns().to_vec();
        columns.push(ColumnDesc::new(expr.result_type().clone(), true));
        let mut items = (0..self.width)
            .map(|i| ProjectionItem::Forward(InputSlot(i)))
            .collect::<Vec<_>>();
        items.push(ProjectionItem::Compute {
            expr: expr.clone(),
            result_type: expr.result_type().clone(),
        });
        let children = children
            .drain(..)
            .zip(leaves)
            .map(|(prefix, [_, (t, _)])| {
                let table = Node::draft(OperatorKind::Projection {
                    input: Box::new(right.branch(t)),
                    expressions: Projection::from_items(items.clone(), 0),
                });
                let join = Node::draft(OperatorKind::Join {
                    outer: Box::new(prefix),
                    inner: Inner::Query(Box::new(PhysicalPlan {
                        root: table,
                        output: RowLayout::new(columns.clone()),
                    })),
                    condition: JoinCondition {
                        output: JoinOutput::PreserveLeft {
                            null_width: columns.len(),
                        },
                        left_nulls: Some(width),
                        on_probes: vec![],
                        predicates: Default::default(),
                        parent_width: 0,
                        lateral: false,
                        reuse: InnerReuse::Scan,
                    },
                    method: JoinMethod::HashPairs {
                        keys: vec![(key, InputSlot(self.width))],
                        widths: (width, columns.len()),
                        build_left: false,
                    },
                });
                let result = Node::draft(OperatorKind::Projection {
                    input: Box::new(join),
                    expressions: Projection::Prefix(width + self.width),
                });
                if post.is_empty() {
                    result
                } else {
                    Node::draft(OperatorKind::Filter {
                        input: Box::new(result),
                        predicates: physical_expr::ExpressionGroup::predicates(post.to_vec()),
                    })
                }
            })
            .collect();
        *root = Node::draft(OperatorKind::Append { children });
        Ok(())
    }
}
