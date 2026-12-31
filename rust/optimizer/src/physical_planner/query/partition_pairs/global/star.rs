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
use physical_plan::OperatorKind;
use super::*;
use std::collections::BTreeMap;

pub(in super::super::super) struct Path {
    edges: [Vec<[u64; 2]>; 2],
    layouts: [Vec<ColumnDesc>; 2],
    filters: Vec<Predicate>,
    inner: bool,
    full: bool,
    post: Vec<Predicate>,
    tests: [Vec<Predicate>; 2],
}

fn keys(tests: &[Predicate], side: usize) -> Option<Vec<[u64; 2]>> {
    if tests.is_empty() {
        return None;
    }
    tests
        .iter()
        .map(|p| {
            let [a, b] = projected::levels::variables(p)?;
            let (l, r) = if a.relation.0 == 0 { (a, b) } else { (b, a) };
            if l.relation.0 != 0 || r.relation.0 != side {
                return None;
            }
            Some([l.catalog_id()?.0, r.catalog_id()?.0])
        })
        .collect()
}

impl Path {
    pub(super) fn choose<C: PlanCatalog>(
        catalog: &C,
        left: &LogicalPlan<'_>,
        right: &LogicalPlan<'_>,
        kind: JoinKind,
        conditions: &[Predicate],
        spec: &ProjectionSpec<'_>,
    ) -> Option<Self> {
        let LogicalPlan::Join {
            left: a,
            right: b,
            conditions: first,
            kind: JoinKind::Left,
            on_probes,
            lock: None,
        } = left
        else {
            return None;
        };
        if !matches!(kind, JoinKind::Left | JoinKind::Inner | JoinKind::Full)
            || plain_scan(a) != Some(0)
            || plain_scan(b) != Some(1)
            || !on_probes.is_empty()
            || spec.filter.is_empty()
            || !spec.filter.iter().all(|p| {
                if kind == JoinKind::Full {
                    p.is_immutable()
                } else {
                    product::local_filter(p) == Some(0)
                }
            })
        {
            return None;
        }
        let edges = [keys(first, 1)?, keys(conditions, 2)?];
        if !edges[0]
            .iter()
            .map(|p| p[0])
            .eq(edges[1].iter().map(|p| p[0]))
        {
            return None;
        }
        Some(Self {
            edges,
            layouts: [columns(catalog, b)?, columns(catalog, right)?],
            filters: if kind == JoinKind::Full {
                vec![]
            } else {
                spec.filter.clone()
            },
            full: kind == JoinKind::Full,
            post: if kind == JoinKind::Full {
                spec.filter.clone()
            } else {
                vec![]
            },
            inner: kind == JoinKind::Inner,
            tests: [first.clone(), conditions.to_vec()],
        })
    }

    pub(super) fn build<C: PlanCatalog>(
        self,
        catalog: &C,
        tables: [&C::Table; 3],
        slots: &[Vec<u64>],
        spec: &mut ProjectionSpec<'_>,
    ) -> Result<Option<Node<C::Table, C::Index>>, C::Error> {
        let [a, b, c] = slots else { return Ok(None) };
        let (x, y, z) = (a.len(), b.len(), c.len());
        if y != self.layouts[0].len() || z != self.layouts[1].len() {
            return Ok(None);
        }
        let mut groups = Vec::new();
        let mut fields = Vec::new();
        for side in 0..2 {
            let routes = &self.edges[side];
            let bounds = query::PartitionJoinBounds {
                preserve: [!self.inner, self.full && side == 1],
                interval: None,
            };
            let pair = [tables[0], tables[1 + side]];
            let mut pairs =
                catalog.join_subtrees(pair, routes, [&self.filters, &[]], Some(bounds))?;
            if pairs.is_empty() {
                for route in routes {
                    let aligned = catalog.aligned_partitions(pair, *route, i64::MIN..=i64::MAX)?;
                    if !aligned.is_empty() {
                        pairs = aligned
                            .into_iter()
                            .map(|[l, r]| [vec![l], vec![r]])
                            .collect();
                        break;
                    }
                }
            }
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
            let mut matched = Vec::new();
            for [mut l, mut r] in pairs {
                if l.len() != 1 || r.len() != 1 {
                    return Ok(None);
                }
                let (driver, n) = l.pop().unwrap();
                let Some(id) = catalog.partition_slot(&driver)? else {
                    return Ok(None);
                };
                matched.push((id, driver, n, r.pop().unwrap()));
            }
            if matched.is_empty() {
                return Ok(None);
            }
            groups.push(matched);
            fields.push(keys);
        }
        let last = groups.pop().unwrap();
        let mut middle = groups
            .pop()
            .unwrap()
            .into_iter()
            .map(|(id, _, _, t)| (id, t))
            .collect::<BTreeMap<_, _>>();
        let mut bindings = PhysicalExprBuilder::join(vec![a]);
        let filters = self
            .filters
            .iter()
            .map(|p| bindings.predicate(p))
            .collect::<Result<Vec<_>, _>>()?;
        let mut bindings = PhysicalExprBuilder::join(vec![a, b, c]);
        let post = self
            .post
            .iter()
            .map(|p| bindings.predicate(p))
            .collect::<Result<Vec<_>, _>>()?;
        let mut children = vec![];
        for (id, driver, n, third) in last {
            let Some(second) = middle.remove(&id) else {
                return Ok(None);
            };
            let rows = super::super::Path::filtered_rows(catalog, &driver, &self.filters, n)?;
            let mut plan = computed::chain::filtered(driver, &filters);
            let order = if self.inner {
                [(1, third), (0, second)]
            } else {
                [(0, second), (1, third)]
            };
            let mut width = x;
            let mut spaces = vec![a.as_slice(), &[][..], &[][..]];
            for (side, (table, count)) in order {
                let inner = self.inner && side == 1;
                let layout = &self.layouts[side];
                let keys = &fields[side];
                spaces[side + 1] = &slots[side + 1];
                let mut bindings = PhysicalExprBuilder::join(spaces.clone());
                let mut predicates = vec![];
                let mut method = JoinMethod::HashPairs {
                    keys: keys.clone(),
                    widths: (width, layout.len()),
                    build_left: rows < count,
                };
                let mut access = ScanAccess::Table(physical_plan::PrimaryScan::Serial(
                    physical_plan::PrimaryKeySelection::Full,
                ));
                let mut lateral = false;
                if !self.full && catalog.join_methods().nested_loop && rows.round() <= 2. {
                    if count <= 1. && !self.inner {
                        predicates = self.tests[side]
                            .iter()
                            .map(|p| bindings.predicate(p))
                            .collect::<Result<Vec<_>, _>>()?;
                        method = JoinMethod::NestedLoop { probe: None };
                    } else if catalog.index_scans_enabled()
                        && keys.len() == 1
                        && layout[keys[0].1 .0].sql_type.is_signed_integer()
                    {
                        if let Some(index) =
                            catalog.bitmap_key(&table, self.edges[side][0][1], false)?
                        {
                            access = ScanAccess::Secondary {
                                index,
                                key: IndexSearch::OuterTuple {
                                    slots: vec![keys[0].0],
                                    covered: false,
                                },
                            };
                            method = JoinMethod::NestedLoop { probe: None };
                            lateral = true;
                        }
                    }
                }
                plan = Node::draft(OperatorKind::Join {
                    outer: Box::new(plan),
                    inner: Inner::Query(Box::new(PhysicalPlan {
                        root: Node::draft(OperatorKind::Scan { table, access }),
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
                        left_nulls: (self.full && side == 1).then_some(width),
                        predicates: physical_expr::ExpressionGroup::predicates(predicates),
                        lateral,
                        parent_width: 0,
                        on_probes: vec![],
                        reuse: InnerReuse::Scan,
                    },
                });
                width += layout.len();
            }
            if self.inner {
                let items = (0..x)
                    .chain(x + z..x + z + y)
                    .chain(x..x + z)
                    .map(|i| ProjectionItem::Forward(InputSlot(i)))
                    .collect();
                plan = Node::draft(OperatorKind::Projection {
                    input: Box::new(plan),
                    expressions: Projection::from_items(items, 0),
                });
            }
            if !post.is_empty() {
                plan = Node::draft(OperatorKind::Filter {
                    input: Box::new(plan),
                    predicates: physical_expr::ExpressionGroup::predicates(post.clone()),
                });
            }
            children.push(plan);
        }
        if self.inner {
            super::super::dedup_join_order(spec, &self.edges[1], 2);
        }
        spec.filter.clear();
        Ok(Some(Node::draft(OperatorKind::Append { children })))
    }
}
