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
use super::*;
use physical_expr::PhysicalExprKind as Kind;

pub(super) fn apply<C: PlanCatalog>(
    path: &Continuation,
    pair: Request<'_>,
    catalog: &C,
    root: &mut Node<C::Table, C::Index>,
) -> Result<(), C::Error> {
    let (node, post) = match &mut *root {
        Node::Filter { input, predicates } => (input.as_mut(), predicates.as_slice()),
        n => (n, &[][..]),
    };
    let Node::Join {
        outer,
        inner: Inner::Query(inner),
        condition: c,
        ..
    } = node
    else {
        return Ok(());
    };
    let width = pair
        .path
        .inputs
        .iter()
        .map(|s| s.fields.len())
        .sum::<usize>();
    if c.left_nulls != Some(width)
        || !matches!(c.output,JoinOutput::PreserveLeft{null_width} if null_width==path.width)
        || c.lateral
        || c.parent_width != 0
        || !c.on_probes.is_empty()
        || inner.output.columns().len() != path.width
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
        i.checked_sub(width).filter(|i| *i < path.width)
    }) else {
        return Ok(());
    };
    let Node::Join { outer: first, .. } = outer.as_ref() else {
        return Ok(());
    };
    if Scan::read(first, key.0).is_none() {
        return Ok(());
    }
    let Some(right) = Scan::read(&inner.root, path.field) else {
        return Ok(());
    };
    let leaves = path
        .leaves
        .iter()
        .map(|&i| catalog.bind_leaf(right.table, i))
        .collect::<Result<Vec<_>, C::Error>>()?;
    pair.apply(catalog, outer)?;
    let Node::Append { children } = outer.as_mut() else {
        return Ok(());
    };
    if children.len() != leaves.len() {
        return Ok(());
    }
    let mut columns = inner.output.columns().to_vec();
    columns.push(ColumnDesc::new(expr.result_type().clone(), true));
    let mut items = (0..path.width)
        .map(|i| ProjectionItem::Forward(InputSlot(i)))
        .collect::<Vec<_>>();
    items.push(ProjectionItem::Compute {
        expr: expr.clone(),
        result_type: expr.result_type().clone(),
    });
    let children = children
        .drain(..)
        .zip(leaves)
        .map(|(prefix, t)| {
            let table = Node::Projection {
                input: Box::new(right.branch(t)),
                expressions: Projection::from_items(items.clone(), 0),
            };
            let join = Node::Join {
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
                    keys: vec![(key, InputSlot(path.width))],
                    widths: (width, columns.len()),
                    build_left: false,
                },
            };
            let result = Node::Projection {
                input: Box::new(join),
                expressions: Projection::Prefix(width + path.width),
            };
            if post.is_empty() {
                result
            } else {
                Node::Filter {
                    input: Box::new(result),
                    predicates: physical_expr::ExpressionGroup::predicates(post.to_vec()),
                }
            }
        })
        .collect();
    *root = Node::Append { children };
    Ok(())
}
