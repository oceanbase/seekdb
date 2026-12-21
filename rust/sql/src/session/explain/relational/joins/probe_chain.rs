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

//! Explain range-driven probes, retaining scan and join qualifications
//! at their respective levels of the parameterized loop.
use super::*;
use executor::plan::{IndexSearch, ScanAccess};
use query::Predicate;

pub(in crate::session::explain) struct Labels {
    ranges: Vec<Range>,
    driver: String,
    params: Vec<String>,
    prefix: usize,
    local: Vec<String>,
    residual: Vec<String>,
    fallback: Option<Box<super::Labels>>,
}

fn parameter(p: &Predicate, target: usize, prefix: usize) -> Option<&Expr> {
    let Predicate::Compare {
        left,
        right,
        operator,
        ..
    } = p
    else {
        return None;
    };
    if codegen::key_comparison(*operator) != Some(query::Comparison::Eq) {
        return None;
    }
    [(left, right), (right, left)]
        .into_iter()
        .find_map(|(a, b)| {
            if matches!(a,Expr::Column(ColumnRef::Column(v)) if v.relation.0==target)
                && matches!(b,Expr::Column(ColumnRef::Column(v)) if v.relation.0<prefix)
            {
                Some(b)
            } else {
                None
            }
        })
}

impl Labels {
    pub(in super::super) fn capture(r: catalog::Resolver<'_, '_>, q: &Query<'_>) -> Option<Self> {
        let [bound @ Predicate::Compare {
            right: Expr::SignedInteger { .. },
            ..
        }] = q.filter.as_slice()
        else {
            return None;
        };
        let Source::Join {
            kind: JoinKind::Left,
            left,
            right,
            conditions,
            ..
        } = q.sources.single_root()?
        else {
            return None;
        };
        if conditions.len() < 2 || !q.order.is_empty() || q.grouping.is_some() {
            return None;
        }
        let ranges = q
            .relations
            .iter()
            .map(Range::new)
            .collect::<Option<Vec<_>>>()?;
        let label = |p: &Predicate, scan: Option<usize>| {
            let e = Expr::Predicate(Box::new(p.clone()));
            if let Some(i) = scan {
                r.local_plan_term(q, i, &e).ok()
            } else {
                r.plan_term(None, q, &e, true).ok()
            }
        };
        let driver = label(bound, Some(0))?;
        let mut local = vec![];
        let mut residual = vec![];
        let n = ranges.len();
        let prefix = match q.sources.get(*right)? {
            Source::Table(i) if i.0 + 1 == n => i.0,
            Source::Join {
                kind: JoinKind::Inner,
                conditions,
                ..
            } => {
                for p in conditions {
                    local.push(label(p, None)?)
                }
                n.checked_sub(2)?
            }
            _ => return None,
        };
        if prefix < 2 {
            return None;
        }
        let mut params = vec![String::new(); n];
        let mut cursor = *left;
        for i in (1..prefix).rev() {
            let (before, index, test) = optional::split(q, cursor, JoinKind::Left)?;
            if i != index {
                return None;
            }
            params[i] = r.plan_term(None, q, parameter(test, i, i)?, true).ok()?;
            cursor = before;
        }
        for p in conditions {
            let mut key = false;
            for (i, name) in params.iter_mut().enumerate().skip(prefix) {
                if name.is_empty() {
                    if let Some(e) = parameter(p, i, prefix) {
                        *name = r.plan_term(None, q, e, true).ok()?;
                        key = true;
                        break;
                    }
                }
            }
            if key {
                continue;
            }
            if n > prefix + 1 {
                local.push(label(p, None)?);
                continue;
            }
            let mut near = true;
            let mut uses = false;
            p.clone().substitute_columns(&mut |v, _| {
                near &= v.relation.0 >= prefix - 1;
                uses |= v.relation.0 == prefix;
                None
            });
            if near && uses {
                local.push(label(p, Some(prefix))?)
            } else {
                residual.push(label(p, None)?)
            }
        }
        if params.iter().skip(1).any(String::is_empty) {
            return None;
        }
        Some(Self {
            ranges,
            driver,
            params,
            prefix,
            local,
            residual,
            fallback: super::Labels::capture(r, q).map(Box::new),
        })
    }

    fn chain(&self, access: &Access<'_>, node: &Node, i: usize) -> Option<Vec<String>> {
        if i == 0 {
            let Node::Filter { input, predicates } = node else {
                return None;
            };
            if predicates.len() != 1
                || !matches!(
                    input.as_ref(),
                    Node::Scan {
                        access: ScanAccess::Secondary {
                            key: IndexSearch::SignedRange { .. },
                            ..
                        },
                        ..
                    }
                )
            {
                return None;
            }
            return Some(vec![
                self.ranges[0].path(access, input, false)?,
                format!("  Index Cond: {}", self.driver),
            ]);
        }
        let Node::IndexNestedLoopJoin(j) = node else {
            return None;
        };
        if !matches!(j.condition.output, JoinOutput::PreserveLeft { .. })
            || j.condition.predicates.len() != 1
        {
            return None;
        }
        let (idx, key) = movable::index(access, &j.inner.table, j.inner.index)?;
        let rel = self.ranges[i].relation(access, &j.inner.table, false)?;
        let scan = vec![
            format!("Index Scan using {idx} on {rel}"),
            format!("  Index Cond: ({key} = {})", self.params[i]),
        ];
        Some(scope::join(
            "Nested Loop Left Join",
            None,
            self.chain(access, &j.outer, i - 1)?,
            scan,
        ))
    }

    fn plan(&self, access: &Access<'_>, node: &Node) -> Option<Vec<String>> {
        let (outer, branch, c) = singleton::nested(node)?;
        if !c.lateral
            || !matches!(c.output, JoinOutput::PreserveLeft { .. })
            || c.predicates.len() != self.residual.len()
        {
            return None;
        }
        let i = self.prefix;
        let head = self.chain(access, outer, i - 1)?;
        let lookup = |idx: usize, n: &Node| {
            lookup_order::lookup(access, &self.ranges[idx], n, &self.params[idx])
        };
        let filter = |terms: &[String]| {
            (!terms.is_empty()).then(|| format!("  Join Filter: {}", conjunction(terms)))
        };
        let tail = if self.ranges.len() == i + 1 {
            let Node::Filter { input, predicates } = project(branch) else {
                return None;
            };
            let Node::BindOuter { input } = input.as_ref() else {
                return None;
            };
            if self.local.is_empty() || predicates.len() != self.local.len() {
                return None;
            }
            let mut rows = lookup(i, input)?;
            rows.push(format!("  Filter: {}", conjunction(&self.local)));
            rows
        } else {
            let (Node::BindOuter { input }, second, inner) = singleton::nested(project(branch))?
            else {
                return None;
            };
            if inner.predicates.len() != self.local.len() || inner.output != JoinOutput::Matches {
                return None;
            }
            scope::join(
                "Nested Loop",
                filter(&self.local),
                lookup(i, input)?,
                lookup(i + 1, second)?,
            )
        };
        Some(scope::join(
            "Nested Loop Left Join",
            filter(&self.residual),
            head,
            tail,
        ))
    }

    pub(in super::super) fn render(self, access: &Access<'_>, node: &Node) -> Option<Vec<String>> {
        if let Some(rows) = self.plan(access, node) {
            return Some(rows);
        }
        self.fallback?.render(access, node)
    }
}

/// A unique driver supplies a complete index prefix for each subsequent loop.
pub(in crate::session::explain) struct Composite {
    ranges: Vec<Range>,
    bound: String,
}

impl Composite {
    pub(in super::super) fn capture(r: catalog::Resolver<'_, '_>, q: &Query<'_>) -> Option<Self> {
        let [p @ Predicate::Compare {
            operator,
            right: Expr::SignedInteger { .. },
            ..
        }] = q.filter.as_slice()
        else {
            return None;
        };
        if q.relations.len() < 2
            || !q.order.is_empty()
            || q.grouping.is_some()
            || codegen::key_comparison(*operator) != Some(query::Comparison::Eq)
            || !q.sources.nodes.iter().all(|(_, s)| match s {
                Source::Join {
                    kind, conditions, ..
                } => *kind == JoinKind::Left && conditions.len() > 1,
                _ => true,
            })
        {
            return None;
        }
        Some(Self {
            ranges: q.relations.iter().map(Range::new).collect::<Option<_>>()?,
            bound: r
                .local_plan_term(q, 0, &Expr::Predicate(Box::new(p.clone())))
                .ok()?,
        })
    }

    pub(in super::super) fn render(
        self,
        access: &Access<'_>,
        mut node: &Node,
    ) -> Option<Vec<String>> {
        let mut paths = Vec::new();
        let (first, others) = self.ranges.split_first()?;
        for range in others.iter().rev() {
            let (outer, scan, c) = singleton::nested(node)?;
            if !c.lateral
                || !c.predicates.is_empty()
                || !matches!(c.output, JoinOutput::PreserveLeft { .. })
            {
                return None;
            }
            let Node::Scan {
                access:
                    ScanAccess::Secondary {
                        index,
                        key:
                            IndexSearch::OuterTuple {
                                slots,
                                covered: true,
                            },
                    },
                ..
            } = scan
            else {
                return None;
            };
            paths.push((range, scan, *index, slots));
            node = outer;
        }
        let Node::Filter { input, predicates } = node else {
            return None;
        };
        let Node::Scan {
            table,
            access:
                ScanAccess::Secondary {
                    key: IndexSearch::Point(_),
                    ..
                },
        } = &**input
        else {
            return None;
        };
        if predicates.len() != 1 {
            return None;
        }
        let mut lines = vec![
            first.path(access, input, false)?,
            format!("  Index Cond: {}", self.bound),
        ];
        for (range, scan, index, slots) in paths.into_iter().rev() {
            let mut keys = Vec::with_capacity(slots.len());
            for (i, slot) in slots.iter().enumerate() {
                let col = access
                    .resolver()
                    .ok()?
                    .index_definition(index, i as i64 + 1, true)
                    .ok()??;
                let value = super::super::joined_membership::column(first, access, table, slot.0)?;
                keys.push(format!("({col} = {value})"));
            }
            let right = vec![
                range.path(access, scan, false)?,
                format!("  Index Cond: ({})", keys.join(" AND ")),
            ];
            lines = scope::join("Nested Loop Left Join", None, lines, right);
        }
        Some(lines)
    }
}
