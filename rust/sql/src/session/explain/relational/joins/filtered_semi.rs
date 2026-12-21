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

//! Identify the inner key retained after filtering and before materialization.
use super::*;
use query::Predicate;

pub(in crate::session::explain) struct Labels {
    outer: Range,
    inner: Range,
    output: String,
    probe: String,
    key: String,
    filter: String,
}
impl Labels {
    pub(in super::super) fn capture(r: catalog::Resolver<'_, '_>, q: &Query<'_>) -> Option<Self> {
        let [a] = q.relations.as_slice() else {
            return None;
        };
        let [b] = q.subqueries.as_slice() else {
            return None;
        };
        let [table] = b.relations.as_slice() else {
            return None;
        };
        let [t] = b.projection.as_slice() else {
            return None;
        };
        let [Predicate::Compare {
            left,
            operator,
            right: Expr::Quantified { any: true, .. },
            ..
        }] = q.filter.as_slice()
        else {
            return None;
        };
        if codegen::key_comparison(*operator) != Some(query::Comparison::Eq)
            || b.filter.is_empty()
            || !b
                .filter
                .iter()
                .all(|p| matches!(p, Predicate::NullTest { negated: true, .. }))
        {
            return None;
        }
        let filters = b
            .filter
            .iter()
            .map(|p| {
                r.plan_term(Some(q), b, &Expr::Predicate(Box::new(p.clone())), true)
                    .ok()
            })
            .collect::<Option<Vec<_>>>()?;
        let output = q
            .projection
            .iter()
            .map(|p| r.plan_term(None, q, &p.expression, true).ok())
            .collect::<Option<Vec<_>>>()?
            .join(", ");
        Some(Self {
            outer: Range::new(a)?,
            inner: Range::new(table)?,
            output,
            probe: r.plan_term(None, q, left, true).ok()?,
            key: r.plan_term(Some(q), b, &t.expression, true).ok()?,
            filter: conjunction(&filters),
        })
    }

    pub(in super::super) fn render(self, access: &Access<'_>, node: &Node) -> Option<Vec<String>> {
        let (outer, right, c) = singleton::nested(node)?;
        if c.reuse != InnerReuse::Materialize || c.predicates.len() != 1 {
            return None;
        }
        let (input, unique) = match (c.output, right) {
            (JoinOutput::Semi, right) => {
                let (input, [ProjectionItem::Forward(_)]) = singleton::items(right)? else {
                    return None;
                };
                (input, false)
            }
            (
                JoinOutput::Matches,
                Node::Aggregate {
                    input,
                    hashed: true,
                    keys,
                    ..
                },
            ) if keys.len() == 1 => (input.as_ref(), true),
            _ => return None,
        };
        let Node::Filter { input, .. } = input else {
            return None;
        };
        let mut lines = vec![
            if unique {
                "Nested Loop"
            } else {
                "Nested Loop Semi Join"
            }
            .into(),
            format!("  Output: {}", self.output),
        ];
        if unique {
            lines.push("  Inner Unique: true".into())
        }
        lines.push(format!("  Join Filter: ({} = {})", self.probe, self.key));
        child(&mut lines, parameterized::scan(&self.outer, access, outer)?);
        let output = format!("  Output: {}", self.key);
        let mut scan = if unique {
            parameterized::scan(&self.inner, access, input)?
        } else {
            vec![self.inner.path(access, input, true)?, output.clone()]
        };
        scan.push(format!("  Filter: {}", self.filter));
        if unique {
            let mut group = vec![
                "HashAggregate".into(),
                output.clone(),
                format!("  Group Key: {}", self.key),
            ];
            child(&mut group, scan);
            scan = group;
        }
        let mut buffer = vec!["Materialize".into(), output];
        child(&mut buffer, scan);
        child(&mut lines, buffer);
        Some(lines)
    }
}
