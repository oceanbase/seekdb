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

//! Deparse lateral UNION ALL qualifications at their physical evaluation
//! site. A filter above the set may survive on the join or be substituted
//! into each bound result.
use super::*;
use query::Predicate;
use scope::{join, wrap};
use std::collections::{HashSet, VecDeque};

pub(in crate::session::explain) struct Labels {
    scans: VecDeque<Range>,
    arms: Option<Vec<Arm>>,
    join_test: Option<String>,
}

struct Arm {
    scan: Option<Range>,
    filter: String,
}

impl Labels {
    pub(in super::super) fn capture(r: catalog::Resolver<'_, '_>, q: &Query<'_>) -> Option<Self> {
        let (last, tables) = q.relations.split_last()?;
        let RangeTableEntry::Derived {
            query,
            lateral: true,
            ..
        } = last
        else {
            return None;
        };
        if tables.len() < 2
            || !q.order.is_empty()
            || q.options.distinct
            || q.grouping.is_some()
            || q.limit.is_some()
            || query.limit.is_some()
            || !query.order.is_empty()
        {
            return None;
        }
        let set = query.set.as_ref()?;
        if set.operator != sql_types::query::SetOperator::UnionAll {
            return None;
        }
        let query::SetInput::Compound(members) = &set.input else {
            return None;
        };
        let scans = tables
            .iter()
            .map(Range::new)
            .collect::<Option<VecDeque<_>>>()?;
        let mut names = scans
            .iter()
            .map(|s| s.alias.clone())
            .collect::<HashSet<_>>();
        let mut pushed = match q.filter.as_slice() {
            [test] => Some(test),
            [] => None,
            _ => return None,
        };
        let mut retained = None;
        for (_, source) in &q.sources.nodes {
            let Source::Join {
                conditions,
                kind,
                right,
                ..
            } = source
            else {
                continue;
            };
            match conditions.as_slice() {
                [] | [Predicate::Truth(Expr::Boolean(true))] => {}
                [p] if *kind == JoinKind::Inner
                    && matches!(q.sources.get(*right)?,Source::Table(t) if t.0==tables.len())
                    && pushed.is_none() =>
                {
                    pushed = Some(p)
                }
                [p] if retained.is_none() => retained = Some(p),
                _ => return None,
            }
        }
        let mut labels = vec![vec![]; tables.len() + 1];
        let mut arms = Vec::new();
        for member in members {
            let branch = &member.query;
            let [target] = branch.projection.as_slice() else {
                return None;
            };
            let field = r
                .plan_term(Some(q), branch, &target.expression, true)
                .ok()?;
            let (scan, filter) = match (
                pushed,
                branch.relations.as_slice(),
                branch.filter.as_slice(),
            ) {
                (Some(test), [], []) => {
                    labels[tables.len()] = vec![field];
                    (
                        None,
                        r.input_plan_term(q, &labels, &Expr::Predicate(Box::new(test.clone())))
                            .ok()?,
                    )
                }
                (None, [table], [test]) => {
                    let mut range = Range::new(table)?;
                    let base = range.alias.clone();
                    let mut i = 0;
                    while !names.insert(range.alias.clone()) {
                        i += 1;
                        range.alias = format!("{base}_{i}");
                    }
                    if arms.is_empty() {
                        labels[tables.len()] = vec![field];
                    }
                    (
                        Some(range),
                        r.plan_term(
                            Some(q),
                            branch,
                            &Expr::Predicate(Box::new(test.clone())),
                            false,
                        )
                        .ok()?,
                    )
                }
                _ => return None,
            };
            arms.push(Arm { scan, filter });
        }
        let test = Expr::Predicate(Box::new(retained?.clone()));
        let join_test = if pushed.is_none() {
            r.input_plan_term(q, &labels, &test).ok()?
        } else {
            r.plan_term(None, q, &test, true).ok()?
        };
        Some(Self {
            scans,
            arms: Some(arms),
            join_test: Some(join_test),
        })
    }

    pub(in super::super) fn render(
        mut self,
        access: &Access<'_>,
        node: &Node,
    ) -> Option<Vec<String>> {
        let lines = self.tree(access, node)?;
        (self.scans.is_empty() && self.arms.is_none() && self.join_test.is_none()).then_some(lines)
    }

    fn tree(&mut self, access: &Access<'_>, node: &Node) -> Option<Vec<String>> {
        match node {
            Node::Scan { .. } => Some(vec![self.scans.pop_front()?.path(access, node, false)?]),
            Node::Append { children } => {
                let arms = self.arms.take()?;
                if children.len() != arms.len() {
                    return None;
                }
                let mut lines = vec!["Append".to_owned()];
                for (arm, branch) in arms.into_iter().zip(children) {
                    let Node::Filter { input, predicates } = project(branch) else {
                        return None;
                    };
                    let Node::BindOuter { input } = input.as_ref() else {
                        return None;
                    };
                    if predicates.len() != 1 {
                        return None;
                    }
                    let rows = match arm.scan {
                        Some(range) => vec![
                            range.path(access, input, false)?,
                            format!("  Filter: {}", arm.filter),
                        ],
                        None if matches!(**input, Node::OneRow) => vec![
                            "Result".to_owned(),
                            format!("  One-Time Filter: {}", arm.filter),
                        ],
                        _ => return None,
                    };
                    child(&mut lines, rows);
                }
                Some(lines)
            }
            Node::Join {
                outer,
                inner,
                condition: c,
                method,
            } => {
                let left = self.tree(access, outer)?;
                let mut right = match inner {
                    Inner::Table(table) => {
                        vec![self.scans.pop_front()?.scan(access, table, false)?]
                    }
                    Inner::Query(plan) => self.tree(access, &plan.root)?,
                };
                let preserve = matches!(c.output, JoinOutput::PreserveLeft { .. });
                if !preserve && c.output != JoinOutput::Matches
                    || c.left_nulls.is_some()
                    || !c.on_probes.is_empty()
                {
                    return None;
                }
                match method {
                    JoinMethod::HashPairs {
                        build_left: false, ..
                    } if c.predicates.len() == 1 => {
                        let name = if preserve {
                            "Hash Left Join"
                        } else {
                            "Hash Join"
                        };
                        Some(join(
                            name,
                            Some(format!("  Hash Cond: {}", self.join_test.take()?)),
                            left,
                            wrap("Hash", right),
                        ))
                    }
                    JoinMethod::NestedLoop { probe: None } => {
                        if c.reuse == InnerReuse::Materialize {
                            right = wrap("Materialize", right)
                        }
                        let name = if preserve {
                            "Nested Loop Left Join"
                        } else {
                            "Nested Loop"
                        };
                        let detail = match c.predicates.as_slice() {
                            [] => None,
                            [p] if constant_true(p) => None,
                            [_] => Some(format!("  Join Filter: {}", self.join_test.take()?)),
                            _ => return None,
                        };
                        Some(join(name, detail, left, right))
                    }
                    _ => None,
                }
            }
            _ => None,
        }
    }
}

fn constant_true(e: &scalar::PhysicalExpr) -> bool {
    use scalar::PhysicalExprKind as Kind;
    let value = match e.kind() {
        Kind::Truth(v) => v.as_ref(),
        _ => e,
    };
    matches!(value.kind(),Kind::Constant(v) if matches!(v.truth(),Ok(values::Truth::True)))
}
