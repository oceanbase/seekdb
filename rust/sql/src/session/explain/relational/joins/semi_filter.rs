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

//! Show the bucket key separately from the comparisons rechecked for
//! each candidate. The underlying hash join may build on either side.
use super::super::joined_membership::column;
use super::*;
use query::{Comparison, Predicate};

pub(in crate::session::explain) struct Labels {
    ranges: [Range; 3],
    filters: Vec<String>,
    residual: Vec<String>,
}

impl Labels {
    pub(in super::super) fn capture(r: catalog::Resolver<'_, '_>, q: &Query<'_>) -> Option<Self> {
        let [a, b] = q.relations.as_slice() else {
            return None;
        };
        let [sub] = q.subqueries.as_slice() else {
            return None;
        };
        let [c] = sub.relations.as_slice() else {
            return None;
        };
        if !q
            .filter
            .iter()
            .any(|p| matches!(p, Predicate::Exists { negated: false, .. }))
        {
            return None;
        }
        let mut residual = vec![];
        let mut equal = 0;
        for p in &sub.filter {
            let Predicate::Compare { operator, .. } = p else {
                return None;
            };
            if codegen::key_comparison(*operator)? == Comparison::Eq {
                equal += 1;
            } else {
                residual.push(
                    r.plan_term(Some(q), sub, &Expr::Predicate(Box::new(p.clone())), true)
                        .ok()?,
                );
            }
        }
        if equal != 1 || residual.is_empty() {
            return None;
        }
        let mut filters = vec![];
        for p in &q.filter {
            if let Predicate::Compare {
                left: Expr::Column(ColumnRef::Column(v)),
                right,
                ..
            } = p
            {
                if v.relation.0 == 0 && !right.depends_on_row() {
                    filters.push(
                        r.local_plan_term(q, 0, &Expr::Predicate(Box::new(p.clone())))
                            .ok()?,
                    );
                }
            }
        }
        Some(Self {
            ranges: [Range::new(a)?, Range::new(b)?, Range::new(c)?],
            filters,
            residual,
        })
    }

    pub(in super::super) fn render(self, access: &Access<'_>, node: &Node) -> Option<Vec<String>> {
        let Node::Join {
            outer,
            inner: Inner::Table(c),
            method:
                JoinMethod::Hash {
                    outer: probe,
                    inner: hash,
                },
            condition,
        } = node
        else {
            return None;
        };
        if condition.output != JoinOutput::Semi
            || condition.predicates.len() != self.residual.len() + 1
        {
            return None;
        }
        let [probe] = probe.as_slice() else {
            return None;
        };
        let Node::Join {
            outer,
            inner: Inner::Table(b),
            method:
                JoinMethod::HashPairs {
                    keys,
                    build_left,
                    widths,
                },
            condition,
        } = outer.as_ref()
        else {
            return None;
        };
        if condition.output != JoinOutput::Matches {
            return None;
        }
        let [(l, r)] = keys.as_slice() else {
            return None;
        };
        let [first, second, witness] = self.ranges;
        let Node::Filter { input, predicates } = outer.as_ref() else {
            return None;
        };
        if predicates.len() != self.filters.len() {
            return None;
        }
        let Node::Scan { table: a, .. } = input.as_ref() else {
            return None;
        };
        let left = vec![
            first.path(access, input, false)?,
            format!("  Filter: {}", conjunction(&self.filters)),
        ];
        let right = vec![second.scan(access, b, false)?];
        let lhs = column(&first, access, a, l.0)?;
        let rhs = column(&second, access, b, r.0)?;
        let (outer, inner, x, y) = if *build_left {
            (right, left, rhs, lhs)
        } else {
            (left, right, lhs, rhs)
        };
        let base = scope::join(
            "Hash Join",
            Some(format!("  Hash Cond: ({x} = {y})")),
            outer,
            scope::wrap("Hash", inner),
        );
        let key = if probe.0 < widths.0 {
            column(&first, access, a, probe.0)?
        } else {
            column(&second, access, b, probe.0 - widths.0)?
        };
        let lookup = column(&witness, access, c, hash.0)?;
        let mut lines = vec![
            "Hash Semi Join".into(),
            format!("  Hash Cond: ({key} = {lookup})"),
            format!("  Join Filter: {}", conjunction(&self.residual)),
        ];
        child(&mut lines, base);
        child(
            &mut lines,
            scope::wrap("Hash", vec![witness.scan(access, c, false)?]),
        );
        Some(lines)
    }
}
