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

//! Label a parameterized hash semi join below a lateral loop.
use super::{
    plan, Access, Expr, Inner, Node, Predicate, Query, Range, RangeTableEntry, SubqueryTest,
};

pub(super) struct Labels {
    left: Range,
    right: Range,
    subject: String,
    computed: Option<(Range, String, String)>,
}

impl Labels {
    pub(super) fn capture(resolver: catalog::Resolver<'_, '_>, q: &Query<'_>) -> Option<Self> {
        let [left, RangeTableEntry::Derived {
            query,
            lateral: true,
            ..
        }] = q.relations.as_slice()
        else {
            return None;
        };
        let [right] = query.relations.as_slice() else {
            return None;
        };
        let [values] = query.subqueries.as_slice() else {
            return None;
        };
        if !values.options.values_list {
            let [probe] = values.relations.as_slice() else {
                return None;
            };
            let [projected] = values.projection.as_slice() else {
                return None;
            };
            let [p, other] = query.filter.as_slice() else {
                return None;
            };
            let membership = |p: &Predicate| {
                matches!(
                    p,
                    Predicate::Compare {
                        right: Expr::Quantified { any: true, .. },
                        ..
                    }
                )
            };
            let (test, restriction) = if membership(p) {
                (p, other)
            } else if membership(other) {
                (other, p)
            } else {
                return None;
            };
            let Predicate::Compare { left: subject, .. } = test else {
                return None;
            };
            let filter = resolver
                .plan_term(
                    Some(q),
                    query,
                    &Expr::Predicate(Box::new(restriction.clone())),
                    false,
                )
                .ok()?;
            let mut key = projected.expression.clone();
            key.substitute_columns(&mut |v, levels| {
                if levels > 1 {
                    Some(Expr::OuterColumn {
                        levels: levels - 1,
                        value: query::ColumnRef::Column(v),
                    })
                } else {
                    None
                }
            });
            let term = resolver.plan_term(Some(q), values, &key, true).ok()?;
            if !matches!(q.sources.single_root()?,query::Source::Join{conditions,..}
                if conditions.is_empty() || matches!(conditions.as_slice(),[Predicate::Truth(Expr::Boolean(true))]))
            {
                return None;
            }
            return Some(Self {
                left: Range::new(left)?,
                right: Range::new(right)?,
                subject: resolver.plan_term(Some(q), query, subject, true).ok()?,
                computed: Some((Range::new(probe)?, term, filter)),
            });
        }
        let [Predicate::Compare {
            left: subject,
            right: Expr::Quantified { any: true, .. },
            ..
        }] = query.filter.as_slice()
        else {
            return None;
        };
        Some(Self {
            left: Range::new(left)?,
            right: Range::new(right)?,
            subject: resolver.plan_term(Some(q), query, subject, true).ok()?,
            computed: None,
        })
    }

    pub(super) fn render(self, access: &Access<'_>, node: &Node) -> Option<Vec<String>> {
        let Node::Join {
            outer,
            inner: Inner::Query(rhs),
            condition,
            method: plan::JoinMethod::NestedLoop { .. },
        } = node
        else {
            return None;
        };
        if !condition.lateral
            || condition.output != plan::JoinOutput::Matches
            || self.computed.is_none() && !condition.predicates.is_empty()
            || !matches!(condition.reuse, plan::InnerReuse::Scan)
        {
            return None;
        }
        let left = super::base(outer)?;
        let mut inner = &rhs.root;
        while let Node::Projection { input, .. } = inner {
            inner = input
        }
        if let Some((probe, expr, filter)) = self.computed {
            let Node::BindOuter { input } = inner else {
                return None;
            };
            let Node::Join {
                outer,
                inner: Inner::Query(build),
                method: plan::JoinMethod::HashRightSemi { .. },
                ..
            } = input.as_ref()
            else {
                return None;
            };
            let Node::Projection { input, .. } = outer.as_ref() else {
                return None;
            };
            let Node::BindOuter { input } = input.as_ref() else {
                return None;
            };
            let Node::Filter { input: scan, .. } = &build.root else {
                return None;
            };
            return Some(vec![
                "Nested Loop".into(),
                format!("  ->  {}", self.left.scan(access, left, false)?),
                "  ->  Hash Right Semi Join".into(),
                format!("        Hash Cond: ({expr} = {})", self.subject),
                format!("        ->  {}", probe.path(access, input, false)?),
                "        ->  Hash".into(),
                format!(
                    "              ->  {}",
                    self.right.path(access, scan, false)?
                ),
                format!("                    Filter: {filter}"),
            ]);
        }
        let Node::SubqueryFilter {
            outer,
            inner: Inner::Query(values),
            predicates,
            test:
                SubqueryTest::Quantified {
                    any: true,
                    membership: Some(_),
                    ..
                },
        } = inner
        else {
            return None;
        };
        if !predicates.is_empty() || !matches!(values.root, Node::ValueRows { .. }) {
            return None;
        }
        let Node::BindOuter { input } = outer.as_ref() else {
            return None;
        };
        let right = super::base(input)?;
        Some(vec![
            "Nested Loop".into(),
            format!("  ->  {}", self.left.scan(access, left, false)?),
            "  ->  Hash Semi Join".into(),
            format!(
                r#"        Hash Cond: ({} = "*VALUES*".column1)"#,
                self.subject
            ),
            format!("        ->  {}", self.right.scan(access, right, false)?),
            "        ->  Hash".into(),
            r#"              ->  Values Scan on "*VALUES*""#.into(),
        ])
    }
}
