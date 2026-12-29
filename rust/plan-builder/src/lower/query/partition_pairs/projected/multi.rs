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
use super::super::super::lateral_join::remap;
use super::*;
use physical_expr::PhysicalExprKind as Kind;

use optimizer::physical_planner::partition::projected::Multi;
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
    Node::Projection {
        input: Box::new(n),
        expressions: Projection::from_items(items, 0),
    }
}

pub(in super::super::super) fn apply<C: PlanCatalog>(
    path: &Multi,
    catalog: &C,
    mut root: &mut Node<C::Table, C::Index>,
) -> Result<(), C::Error> {
    while let Node::Projection { input, .. } | Node::Sort { input, .. } = root {
        root = input
    }
    let Node::Join {
        outer,
        inner: Inner::Query(inner),
        condition: c,
        ..
    } = &*root
    else {
        return Ok(());
    };
    let [l, r] = &path.inputs;
    let (x, y) = (l.fields.len(), r.fields.len());
    if c.left_nulls != Some(x)
        || !matches!(c.output,JoinOutput::PreserveLeft{null_width} if null_width==y)
        || c.lateral
        || c.parent_width != 0
        || !c.on_probes.is_empty()
        || c.predicates.len() != path.key_count()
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
    let leaves = path
        .leaves
        .iter()
        .map(|&(i, build_left)| {
            Ok((
                catalog.bind_leaf(left.table, i)?,
                catalog.bind_leaf(right.table, i)?,
                build_left,
            ))
        })
        .collect::<Result<Vec<_>, C::Error>>()?;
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
        .map(|(a, b, build_left)| {
            let join = Node::Join {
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
                    build_left,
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
            };
            Node::Projection {
                input: Box::new(join),
                expressions: Projection::from_items(items.clone(), 0),
            }
        })
        .collect();
    *root = Node::Append { children };
    Ok(())
}
