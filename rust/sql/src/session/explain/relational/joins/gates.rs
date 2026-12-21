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

//! Report parameter-only join qualifications on the driving scan once
//! their lateral products have been flattened.
use super::*;
use query::Predicate;
use std::collections::VecDeque;

pub(in crate::session::explain) struct Labels {
    scans: VecDeque<Range>,
    filters: Vec<String>,
}

impl Labels {
    pub(in super::super) fn capture(r: catalog::Resolver<'_, '_>, q: &Query<'_>) -> Option<Self> {
        let [driver, RangeTableEntry::Derived {
            query: product,
            lateral: true,
            ..
        }] = q.relations.as_slice()
        else {
            return None;
        };
        if !q.filter.is_empty()
            || !q.order.is_empty()
            || q.grouping.is_some()
            || q.options.distinct
            || !product.filter.is_empty()
        {
            return None;
        }
        let mut scans = VecDeque::from([Range::new(driver)?]);
        scans.extend(
            product
                .relations
                .iter()
                .map(Range::new)
                .collect::<Option<Vec<_>>>()?,
        );
        let mut filters = Vec::new();
        for (_, node) in &product.sources.nodes {
            let Source::Join { conditions, .. } = node else {
                continue;
            };
            for test in conditions {
                if matches!(test, Predicate::Truth(Expr::Boolean(true))) {
                    continue;
                }
                let mut test = test.clone();
                let mut parent = false;
                let mut valid = true;
                test.for_each_child_mut(|e| match e {
                    Expr::OuterColumn { levels: 1, value } => {
                        *e = Expr::Column(value.clone());
                        parent = true;
                    }
                    Expr::SignedInteger { .. } => {}
                    _ => valid = false,
                });
                if !valid || !parent {
                    return None;
                }
                filters.push(
                    r.plan_term(None, q, &Expr::Predicate(Box::new(test)), false)
                        .ok()?,
                );
            }
        }
        (!filters.is_empty()).then_some(Self { scans, filters })
    }

    pub(in super::super) fn render(
        mut self,
        access: &Access<'_>,
        node: &Node,
    ) -> Option<Vec<String>> {
        let lines = self.tree(access, node)?;
        self.scans.is_empty().then_some(lines)
    }
    fn tree(&mut self, access: &Access<'_>, node: &Node) -> Option<Vec<String>> {
        match node {
            Node::Filter { input, predicates } if predicates.len() == self.filters.len() => {
                Some(vec![
                    self.scans.pop_front()?.path(access, input, false)?,
                    format!("  Filter: {}", conjunction(&self.filters)),
                ])
            }
            Node::Join {
                outer,
                inner: Inner::Table(table),
                method: JoinMethod::NestedLoop { probe: None },
                condition: c,
            } if c.predicates.is_empty()
                && !c.lateral
                && c.left_nulls.is_none()
                && c.on_probes.is_empty() =>
            {
                let name = match c.output {
                    JoinOutput::Matches => "Nested Loop",
                    JoinOutput::PreserveLeft { .. } => "Nested Loop Left Join",
                    _ => return None,
                };
                let left = self.tree(access, outer)?;
                let mut right = vec![self.scans.pop_front()?.scan(access, table, false)?];
                if c.reuse == InnerReuse::Materialize {
                    right = scope::wrap("Materialize", right);
                }
                Some(scope::join(name, None, left, right))
            }
            _ => None,
        }
    }
}
