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

//! Join two dimensions on the same preserved key. The inner edge can
//! run first and discard driver leaves that cannot contribute any row.
use super::*;
use optimizer::physical_planner::partition::global::{Method, Outer};

pub(super) fn build<C: PlanCatalog>(
    path: &Outer,
    layouts: [Vec<ColumnDesc>; 2],
    catalog: &C,
    tables: [&C::Table; 3],
    slots: &[Vec<u64>],
    spec: &mut ProjectionSpec<'_>,
) -> Result<Option<Node<C::Table, C::Index>>, C::Error> {
    let [a, b, c] = slots else { return Ok(None) };
    let (x, y, z) = (a.len(), b.len(), c.len());
    if y != layouts[0].len() || z != layouts[1].len() {
        return Ok(None);
    }
    let mut fields = Vec::new();
    for side in 0..2 {
        let routes = &path.edges[side];
        let Some(keys) = routes
            .iter()
            .map(|[l, r]| {
                Some((
                    InputSlot(a.iter().position(|v| v == l)?),
                    InputSlot(slots[side + 1].iter().position(|v| v == r)?),
                ))
            })
            .collect::<Option<Vec<_>>>()
        else {
            return Ok(None);
        };
        fields.push(keys);
    }
    let mut bindings = PhysicalExprBuilder::join(vec![a]);
    let filters = path
        .filters
        .iter()
        .map(|p| bindings.predicate(p))
        .collect::<Result<Vec<_>, _>>()?;
    let mut bindings = PhysicalExprBuilder::join(vec![a, b, c]);
    let post = path
        .post
        .iter()
        .map(|p| bindings.predicate(p))
        .collect::<Result<Vec<_>, _>>()?;
    let mut children = vec![];
    for group in &path.groups {
        let driver = catalog.bind_leaf(tables[0], group.driver)?;
        let mut plan = computed::chain::filtered(driver, &filters);
        let order = if path.inner { [1, 0] } else { [0, 1] };
        let mut width = x;
        let mut spaces = vec![a.as_slice(), &[][..], &[][..]];
        for side in order {
            let (position, choice) = &group.sides[side];
            let table = catalog.bind_leaf(tables[side + 1], *position)?;
            let inner = path.inner && side == 1;
            let layout = &layouts[side];
            let keys = &fields[side];
            spaces[side + 1] = &slots[side + 1];
            let mut bindings = PhysicalExprBuilder::join(spaces.clone());
            let mut predicates = vec![];
            let mut access = ScanAccess::Table(physical_plan::PrimaryScan::Serial(
                physical_plan::PrimaryKeySelection::Full,
            ));
            let lateral = matches!(choice, Method::Index(_));
            let method = match choice {
                Method::Hash(build_left) => JoinMethod::HashPairs {
                    keys: keys.clone(),
                    widths: (width, layout.len()),
                    build_left: *build_left,
                },
                Method::Loop => {
                    predicates = path.tests[side]
                        .iter()
                        .map(|p| bindings.predicate(p))
                        .collect::<Result<Vec<_>, _>>()?;
                    JoinMethod::NestedLoop { probe: None }
                }
                Method::Index(index) => {
                    access = ScanAccess::Secondary {
                        index: catalog.bind_index(&table, *index)?,
                        key: IndexSearch::OuterTuple {
                            slots: vec![keys[0].0],
                            covered: false,
                        },
                    };
                    JoinMethod::NestedLoop { probe: None }
                }
            };
            plan = Node::Join {
                outer: Box::new(plan),
                inner: Inner::Query(Box::new(PhysicalPlan {
                    root: Node::Scan { table, access },
                    output: RowLayout::new(layout.clone()),
                })),
                method,
                condition: JoinCondition {
                    output: if inner {
                        JoinOutput::Matches
                    } else {
                        JoinOutput::PreserveLeft {
                            null_width: layout.len(),
                        }
                    },
                    left_nulls: (path.full && side == 1).then_some(width),
                    predicates: physical_expr::ExpressionGroup::predicates(predicates),
                    lateral,
                    parent_width: 0,
                    on_probes: vec![],
                    reuse: InnerReuse::Scan,
                },
            };
            width += layout.len();
        }
        if path.inner {
            let items = (0..x)
                .chain(x + z..x + z + y)
                .chain(x..x + z)
                .map(|i| ProjectionItem::Forward(InputSlot(i)))
                .collect();
            plan = Node::Projection {
                input: Box::new(plan),
                expressions: Projection::from_items(items, 0),
            };
        }
        if !post.is_empty() {
            plan = Node::Filter {
                input: Box::new(plan),
                predicates: physical_expr::ExpressionGroup::predicates(post.clone()),
            };
        }
        children.push(plan);
    }
    if path.inner {
        super::super::dedup_join_order(spec, &path.edges[1], 2);
    }
    spec.filter.clear();
    Ok(Some(Node::Append { children }))
}
