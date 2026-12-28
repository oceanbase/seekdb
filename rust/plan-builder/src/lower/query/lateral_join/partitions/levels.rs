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

//! Partition correlated probes with multiple strict equalities. The
//! comparison sees the current outer row followed by the local scan,
//! even when the original lateral projection reordered those columns.
use super::*;

fn key(test: &PhysicalExpr, width: usize) -> Option<Keys> {
    if let Some(pair) = sides(test, width) {
        return Some(pair);
    }
    let Kind::Call {
        function,
        arguments,
        volatility: Volatility::Immutable,
        ..
    } = test.kind()
    else {
        return None;
    };
    if !function.is_strict() || function.comparison() != Some(query::Comparison::Eq) {
        return None;
    }
    let [a, b] = arguments.as_ref() else {
        return None;
    };
    let (a, b) = (independent::text_slot(a)?, independent::text_slot(b)?);
    let (l, r) = if a.0 < width { (a, b) } else { (b, a) };
    (l.0 < width && r.0 >= width).then_some((l, r))
}

pub(super) fn probes<C: PlanCatalog>(
    catalog: &C,
    root: &mut Node<C::Table, C::Index>,
    driver: &[u64],
    groups: &[[usize; 2]],
) -> Result<bool, C::Error> {
    let (join, post) = match &*root {
        Node::Filter { input, predicates } if predicates.len() == 1 => {
            (input.as_ref(), predicates.first())
        }
        n => (n, None),
    };
    let Node::Join {
        outer,
        inner: Inner::Query(q),
        method: JoinMethod::NestedLoop { probe: None },
        condition: c,
    } = join
    else {
        return Ok(false);
    };
    if !c.lateral
        || c.reuse != InnerReuse::Scan
        || c.parent_width != 0
        || c.left_nulls.is_some()
        || !c.on_probes.is_empty()
        || c.predicates.len() < 2
        || !matches!(
            c.output,
            JoinOutput::Matches | JoinOutput::PreserveLeft { .. }
        )
    {
        return Ok(false);
    }
    let Some(left) = shape::full_scan(outer) else {
        return Ok(false);
    };
    let Node::Projection { input, expressions } = &q.root else {
        return Ok(false);
    };
    let Some(items) = shape::unmemoized_items(expressions) else {
        return Ok(false);
    };
    if !items.iter().all(|i| matches!(i, Item::Forward(_))) {
        return Ok(false);
    }
    let Node::BindOuter { input } = input.as_ref() else {
        return Ok(false);
    };
    let (right, sample) = match input.as_ref() {
        Node::Sample {
            input,
            block,
            percent,
            seed: Some(seed),
        } if post.is_none() && c.output == JoinOutput::Matches => {
            (shape::full_scan(input), Some((*block, percent, seed)))
        }
        n if post.is_some() => (shape::full_scan(n), None),
        _ => return Ok(false),
    };
    let Some(right) = right else { return Ok(false) };
    let width = driver.len();
    let slots = ProjectionSlots { width, items };
    let Some(mut tests) = slots.on_predicates(&c.predicates) else {
        return Ok(false);
    };
    if !tests.iter().all(|t| key(t, width).is_some()) {
        return Ok(false);
    }
    if let Some(test) = post {
        // The WHERE test must reject a null-extended projection. Moving
        // it into the scan then makes the enclosing join an inner join.
        let Some(test) = slots.post_filter(test) else {
            return Ok(false);
        };
        if sides(&test, width).is_none() {
            return Ok(false);
        }
        // Put a direct scan column first in a pushed-down restriction.
        // Only commute equal-typed integer equality, leaving ON order intact.
        let (mut expr, result_type) = test.into_parts();
        if let Kind::Call { arguments, .. } = &mut expr {
            if arguments[0].input_slot().is_some_and(|s| s.0 < width)
                && arguments[0].result_type() == arguments[1].result_type()
            {
                arguments.swap(0, 1);
            }
        }
        let Ok(test) = PhysicalExpr::try_new(expr, result_type) else {
            return Ok(false);
        };
        tests.insert(0, test);
    }
    let mut children = Vec::new();
    for &[a, b] in groups {
        let mut scan = outer_node(Inner::Table(catalog.bind_leaf(right, b)?));
        if let Some((block, percent, seed)) = sample {
            scan = Node::Sample {
                input: Box::new(scan),
                block,
                percent: percent.clone(),
                seed: Some(seed.clone()),
            }
        }
        children.push(leaf_join(
            catalog.bind_leaf(left, a)?,
            scan,
            tests.clone(),
            expressions,
            &q.output,
        ));
    }
    *root = Node::Append { children };
    Ok(true)
}

use super::super::super::LogicalOperator;
use optimizer::physical_planner::partition::lateral::Groups as Routes;

pub(in super::super::super) struct Groups<'a> {
    left_width: usize,
    right_layout: Vec<sql_types::ColumnDesc>,
    keys: Vec<Keys>,
    routes: &'a Routes,
}

impl<'a> Groups<'a> {
    pub(in super::super::super) fn bind<C: PlanCatalog>(
        right: &LogicalOperator<'_>,
        catalog: &C,
        routes: &'a Routes,
    ) -> Option<Self> {
        use LogicalOperator::*;
        let Inline { input, .. } = right else {
            return None;
        };
        let Project { input, .. } = input.as_ref() else {
            return None;
        };
        let Join { left, right, .. } = input.as_ref() else {
            return None;
        };
        let (Scan { table: l, .. }, Scan { table: r, .. }) = (left.as_ref(), right.as_ref()) else {
            return None;
        };
        let keys = routes
            .keys
            .iter()
            .map(|&[x, y]| {
                Some((
                    InputSlot(catalog.scan_slot(l, x)?),
                    InputSlot(catalog.scan_slot(r, y)?),
                ))
            })
            .collect::<Option<Vec<_>>>()?;
        Some(Self {
            keys,
            left_width: catalog.input_width(l)?,
            right_layout: catalog.scan_layout(r)?,
            routes,
        })
    }

    pub(in super::super::super) fn apply<C: PlanCatalog>(
        self,
        catalog: &C,
        root: &mut Node<C::Table, C::Index>,
        driver: &[u64],
    ) -> Result<(), C::Error> {
        let Node::Join {
            outer,
            inner: Inner::Query(q),
            method: JoinMethod::NestedLoop { probe: None },
            condition: c,
        } = &*root
        else {
            return Ok(());
        };
        if !c.lateral
            || !matches!(c.output, JoinOutput::PreserveLeft { .. })
            || c.reuse != InnerReuse::Scan
            || c.parent_width != 0
            || c.left_nulls.is_some()
            || !c.on_probes.is_empty()
            || c.predicates.is_empty()
        {
            return Ok(());
        }
        let (base, filters) = match outer.as_ref() {
            Node::Filter { input, predicates } => (input.as_ref(), predicates.as_slice()),
            n => (n, &[][..]),
        };
        let Some(base) = shape::full_scan(base) else {
            return Ok(());
        };
        let Node::Projection { input, expressions } = &q.root else {
            return Ok(());
        };
        let Some(items) = shape::unmemoized_items(expressions) else {
            return Ok(());
        };
        let Node::BindOuter { input } = input.as_ref() else {
            return Ok(());
        };
        let Node::Join {
            outer,
            inner: Inner::Table(right),
            condition: local,
            ..
        } = input.as_ref()
        else {
            return Ok(());
        };
        if local.output != JoinOutput::Matches
            || local.lateral
            || local.left_nulls.is_some()
            || !local.on_probes.is_empty()
        {
            return Ok(());
        }
        let Some(left) = shape::full_scan(outer) else {
            return Ok(());
        };
        let w = driver.len();
        let slots = ProjectionSlots { width: w, items };
        let Some(tests) = slots.on_predicates(&c.predicates) else {
            return Ok(());
        };
        if !tests
            .iter()
            .all(|test| key(test, w).is_some_and(|(_, y)| y.0 < w + self.left_width))
        {
            return Ok(());
        }
        let append = |mut children: Vec<_>| {
            if children.len() == 1 {
                children.pop().unwrap()
            } else {
                Node::Append { children }
            }
        };
        let mut children = vec![];
        for [sources, build, probe] in &self.routes.leaves {
            let bind = |parent, indices: &[usize]| {
                indices
                    .iter()
                    .map(|&i| catalog.bind_leaf(parent, i))
                    .collect::<Result<Vec<_>, C::Error>>()
            };
            let sources = bind(base, sources)?;
            let build = bind(left, build)?;
            let probe = bind(right, probe)?;
            let driver = append(
                sources
                    .into_iter()
                    .map(|t| {
                        let scan = outer_node(Inner::Table(t));
                        if filters.is_empty() {
                            scan
                        } else {
                            Node::Filter {
                                input: Box::new(scan),
                                predicates: physical_expr::ExpressionGroup::predicates(
                                    filters.to_vec(),
                                ),
                            }
                        }
                    })
                    .collect(),
            );
            // Rebind only for filtering. The local join and its keys see
            // the original row layout, without the enclosing driver prefix.
            let build = append(
                build
                    .into_iter()
                    .map(|t| Node::Projection {
                        input: Box::new(Node::Filter {
                            input: Box::new(Node::BindOuter {
                                input: Box::new(outer_node(Inner::Table(t))),
                            }),
                            predicates: physical_expr::ExpressionGroup::predicates(tests.clone()),
                        }),
                        expressions: Projection::from_items(
                            (w..w + self.left_width)
                                .map(|s| Item::Forward(InputSlot(s)))
                                .collect(),
                            0,
                        ),
                    })
                    .collect(),
            );
            let probe = append(
                probe
                    .into_iter()
                    .map(|t| outer_node(Inner::Table(t)))
                    .collect(),
            );
            let pair = Node::Join {
                outer: Box::new(build),
                inner: Inner::Query(Box::new(PhysicalPlan {
                    root: probe,
                    output: RowLayout::new(self.right_layout.clone()),
                })),
                method: JoinMethod::HashPairs {
                    keys: self.keys.clone(),
                    widths: (self.left_width, self.right_layout.len()),
                    build_left: true,
                },
                condition: condition(false, JoinOutput::Matches),
            };
            let root = Node::Projection {
                input: Box::new(Node::BindOuter {
                    input: Box::new(pair),
                }),
                expressions: expressions.clone(),
            };
            children.push(Node::Join {
                outer: Box::new(driver),
                inner: Inner::Query(Box::new(PhysicalPlan {
                    root,
                    output: q.output.clone(),
                })),
                method: JoinMethod::NestedLoop { probe: None },
                condition: condition(true, c.output),
            });
        }
        *root = Node::Append { children };
        Ok(())
    }
}
