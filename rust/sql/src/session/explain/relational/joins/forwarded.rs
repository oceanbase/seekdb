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

//! A direct lateral projection may forward the current driving row or
//! return fields of a local scan. Keep the two aliases in separate scopes.
use super::*;

pub(in crate::session::explain) struct Labels {
    driver: Range,
    inner: Option<Range>,
    filter: String,
    value: String,
}
impl Labels {
    pub(in super::super) fn capture(r: catalog::Resolver<'_, '_>, q: &Query<'_>) -> Option<Self> {
        let [a, RangeTableEntry::Derived {
            query: b,
            lateral: true,
            ..
        }] = q.relations.as_slice()
        else {
            return None;
        };
        let [p] = q.projection.as_slice() else {
            return None;
        };
        let [t] = b.projection.as_slice() else {
            return None;
        };
        if !matches!(&p.expression,Expr::Column(ColumnRef::Column(v)) if v.relation.0==1)
            || !b.filter.is_empty()
            || q.filter.is_empty()
            || !q
                .filter
                .iter()
                .all(|p| matches!(p, query::Predicate::NullTest { negated: true, .. }))
        {
            return None;
        }
        let inner = match (b.relations.as_slice(), &t.expression) {
            ([], Expr::OuterColumn { levels: 1, .. }) => None,
            ([table], Expr::Column(ColumnRef::Column(_))) => Some(Range::new(table)?),
            _ => return None,
        };
        let filters = q
            .filter
            .iter()
            .map(|p| {
                r.plan_term(None, q, &Expr::Predicate(Box::new(p.clone())), true)
                    .ok()
            })
            .collect::<Option<Vec<_>>>()?;
        Some(Self {
            driver: Range::new(a)?,
            inner,
            filter: conjunction(&filters),
            value: r.plan_term(Some(q), b, &t.expression, true).ok()?,
        })
    }
    pub(in super::super) fn render(self, access: &Access<'_>, node: &Node) -> Option<Vec<String>> {
        let (Node::Filter { input, .. }, right, c) = singleton::nested(node)? else {
            return None;
        };
        if c.output != JoinOutput::Matches {
            return None;
        }
        let mut left = parameterized::scan(&self.driver, access, input)?;
        left.push(format!("  Filter: {}", self.filter));
        let (scan, [ProjectionItem::Forward(_)]) = singleton::items(right)? else {
            return None;
        };
        let scan = match scan {
            Node::BindOuter { input } => input.as_ref(),
            n => n,
        };
        let (method, value) = match (self.inner, scan) {
            (None, Node::OneRow) => ("Result".into(), format!("({})", self.value)),
            (Some(range), Node::Scan { .. }) => {
                (range.path(access, scan, true)?, self.value.clone())
            }
            _ => return None,
        };
        let mut right = vec![method, format!("  Output: {}", self.value)];
        if c.reuse == InnerReuse::Materialize {
            right = scope::wrap("Materialize", right)
        }
        Some(scope::join(
            "Nested Loop",
            Some(format!("  Output: {value}")),
            left,
            right,
        ))
    }
}
