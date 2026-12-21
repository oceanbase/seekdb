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

//! Identify scans and materialization in a semi join with fixed keys.
use super::*;

struct Scan {
    range: Range,
    conditions: Vec<String>,
}

impl Scan {
    fn capture(
        r: catalog::Resolver<'_, '_>,
        q: &Query<'_>,
        i: usize,
        tests: Vec<query::Predicate>,
    ) -> Option<Self> {
        let range = Range::new(q.relations.get(i)?)?;
        let conditions = tests
            .into_iter()
            .map(|mut p| {
                // Scan restrictions have local numbering. Recover the original
                // range when resolving column names for this side.
                p.substitute_columns(&mut |mut v, _| {
                    v.relation.0 = i;
                    Some(Expr::Column(ColumnRef::Column(v)))
                });
                r.local_plan_term(q, i, &Expr::Predicate(Box::new(p))).ok()
            })
            .collect::<Option<_>>()?;
        Some(Self { range, conditions })
    }
    fn render(self, access: &Access<'_>, node: &Node) -> Option<Vec<String>> {
        let Node::Filter { input, predicates } = node else {
            return None;
        };
        if self.conditions.len() != predicates.len() {
            return None;
        }
        Some(vec![
            self.range.path(access, input, false)?,
            format!("  Filter: {}", conjunction(&self.conditions)),
        ])
    }
}

pub(in crate::session::explain) struct Labels {
    first: Scan,
    second: Option<Scan>,
    witness: Scan,
}

fn split(node: &Node, semi: bool) -> Option<(&Node, &Node)> {
    let (a, b, c) = singleton::nested(node)?;
    if !c.predicates.is_empty()
        || c.reuse != InnerReuse::Materialize
        || !matches!(
            (semi, c.output),
            (true, JoinOutput::Semi) | (false, JoinOutput::Matches)
        )
    {
        return None;
    }
    Some((a, b))
}

impl Labels {
    pub(in super::super) fn capture(r: catalog::Resolver<'_, '_>, q: &Query<'_>) -> Option<Self> {
        if !q.order.is_empty() || q.options.distinct || q.limit.is_some() {
            return None;
        }
        let keys = optimizer::fixed_exists::prove(q)?;
        let mut outer = keys.outer.into_iter();
        let first = Scan::capture(r, q, 0, outer.next()?)?;
        let second = if let Some(conditions) = outer.next() {
            Some(Scan::capture(r, q, 1, conditions)?)
        } else {
            None
        };
        let witness = Scan::capture(r, q.subqueries.first()?, 0, keys.inner)?;
        Some(Self {
            first,
            second,
            witness,
        })
    }
    pub(in super::super) fn render(self, access: &Access<'_>, node: &Node) -> Option<Vec<String>> {
        let (outer, witness) = split(node, true)?;
        let left = if let Some(second) = self.second {
            let (a, b) = split(outer, false)?;
            scope::join(
                "Nested Loop",
                None,
                self.first.render(access, a)?,
                scope::wrap("Materialize", second.render(access, b)?),
            )
        } else {
            self.first.render(access, outer)?
        };
        Some(scope::join(
            "Nested Loop Semi Join",
            None,
            left,
            scope::wrap("Materialize", self.witness.render(access, witness)?),
        ))
    }
}
